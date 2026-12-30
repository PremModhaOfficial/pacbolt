package downloader

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"pacbolt/internal/config"
)

const (
	maxUnboundedPkgBytes = 8 << 30 // 8 GiB safety cap when expectedSize is unknown
	maxSigBytes          = 64 << 10
	workerBufSize        = 128 << 10
	minDripBytesPerSec   = 32 * 1024 // 32 KiB/s minimum sustained speed over a stall window
)

// Task describes a single package file to fetch.
type Task struct {
	Repo         string
	Arch         string
	PkgName      string
	FileName     string
	ExpectedSize int64
	PrimaryURL   string   // exact URL reported by pacman -Sup
	Mirrors      []string // Server template URLs (e.g. https://mirror/$repo/os/$arch) or direct repo URLs
	DownloadSig  bool
}

// Progress reports aggregate live transfer stats.
type Progress struct {
	DonePackages  int
	TotalPackages int
	SkippedCached int
	Failed        int
	BytesDone     int64 // total progress bytes (cached + downloaded)
	NetBytesDone  int64 // actual bytes transferred over network
	BytesTotal    int64
	SpeedMBs      float64 // network transfer speed only
	Elapsed       time.Duration
}

// MirrorStat summarizes how each mirror host performed during a batch.
type MirrorStat struct {
	URL       string // mirror origin (scheme://host)
	Downloads int
	Failures  int
	Bytes     int64
	EWMASpeed float64 // bytes/sec
	Cooldown  bool
}

// BatchResult holds the outcome of downloading all tasks.
type BatchResult struct {
	Downloaded int
	Skipped    int
	Failed     []TaskError
	Bytes      int64 // network bytes downloaded
	Elapsed    time.Duration
	Mirrors    []MirrorStat
}

// TaskError pairs a failed task with its last error.
type TaskError struct {
	Task Task
	Err  error
}

// Options configures the downloader pool.
type Options struct {
	CacheDir       string
	ExtraCacheDirs []string // read-only cache directories checked before downloading (e.g. /var/cache/pacman/pkg)
	Concurrency    int
	MaxRetries     int
	StallTimeout   time.Duration
	UserAgent      string
	OnProgress     func(Progress)
}

type candidatePair struct {
	mirrorKey string // scheme://host
	fullURL   string
}

type mirrorEntry struct {
	key          string
	ewmaBytesSec float64
	downloads    int
	failures     int
	consecFails  int
	inflight     int
	totalBytes   int64
	cooldownAt   time.Time
}

type mirrorPool struct {
	mu      sync.Mutex
	entries map[string]*mirrorEntry
	order   []string
}

func newMirrorPool() *mirrorPool {
	return &mirrorPool{
		entries: map[string]*mirrorEntry{},
	}
}

func mirrorOrigin(rawURL string) string {
	u, err := url.Parse(rawURL)
	if err != nil || u.Host == "" {
		return rawURL
	}
	return strings.ToLower(u.Scheme) + "://" + strings.ToLower(u.Host)
}

func (p *mirrorPool) ensure(candidates []candidatePair) {
	p.mu.Lock()
	defer p.mu.Unlock()
	for _, c := range candidates {
		if _, ok := p.entries[c.mirrorKey]; !ok {
			p.entries[c.mirrorKey] = &mirrorEntry{key: c.mirrorKey}
			p.order = append(p.order, c.mirrorKey)
		}
	}
}

// pick selects the best mirror considering live EWMA speed, in-flight load balancing, and cooldown state.
// Caller MUST pair every successful pick with recordSuccess, releaseOnly, or recordFailure.
func (p *mirrorPool) pick(candidates []candidatePair, tried map[string]bool) (candidatePair, bool) {
	p.mu.Lock()
	defer p.mu.Unlock()
	now := time.Now()
	var (
		best      candidatePair
		hasBest   bool
		bestScore = -1.0
		fallback  candidatePair
		hasFall   bool
	)

	for idx, c := range candidates {
		if tried[c.fullURL] {
			continue
		}
		if !hasFall {
			fallback = c
			hasFall = true
		}
		e := p.entries[c.mirrorKey]
		if e == nil {
			e = &mirrorEntry{key: c.mirrorKey}
			p.entries[c.mirrorKey] = e
			p.order = append(p.order, c.mirrorKey)
		}
		if !e.cooldownAt.IsZero() && now.Before(e.cooldownAt) {
			continue
		}
		var baseScore float64
		if e.ewmaBytesSec > 0 {
			baseScore = e.ewmaBytesSec
		} else {
			baseScore = 10_000_000 - float64(idx)*150_000
			if baseScore < 1_000_000 {
				baseScore = 1_000_000
			}
		}
		effectiveScore := baseScore / float64(1+e.inflight)
		if !hasBest || effectiveScore > bestScore {
			bestScore = effectiveScore
			best = c
			hasBest = true
		}
	}
	if hasBest {
		p.entries[best.mirrorKey].inflight++
		return best, true
	}
	if hasFall {
		e := p.entries[fallback.mirrorKey]
		if e != nil {
			e.inflight++
		}
		return fallback, true
	}
	return candidatePair{}, false
}

func (p *mirrorPool) releaseOnly(mirrorKey string) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if e := p.entries[mirrorKey]; e != nil && e.inflight > 0 {
		e.inflight--
	}
}

func (p *mirrorPool) recordSuccess(mirrorKey string, bytes int64, xferDur time.Duration) {
	p.mu.Lock()
	defer p.mu.Unlock()
	e := p.entries[mirrorKey]
	if e == nil {
		return
	}
	if e.inflight > 0 {
		e.inflight--
	}
	if bytes <= 0 {
		// No network bytes were transferred (e.g. already-complete partial); do not alter EWMA/cooldown.
		return
	}
	e.downloads++
	e.totalBytes += bytes
	e.consecFails = 0
	e.cooldownAt = time.Time{}
	if xferDur > 0 {
		sample := float64(bytes) / xferDur.Seconds()
		if e.ewmaBytesSec == 0 {
			e.ewmaBytesSec = sample
		} else {
			e.ewmaBytesSec = e.ewmaBytesSec*0.6 + sample*0.4
		}
	}
}

func (p *mirrorPool) recordFailure(mirrorKey string) {
	p.mu.Lock()
	defer p.mu.Unlock()
	e := p.entries[mirrorKey]
	if e == nil {
		return
	}
	if e.inflight > 0 {
		e.inflight--
	}
	e.failures++
	e.consecFails++
	e.ewmaBytesSec *= 0.35
	if e.consecFails >= 2 {
		cooldown := time.Duration(e.consecFails*15) * time.Second
		if cooldown > 2*time.Minute {
			cooldown = 2 * time.Minute
		}
		e.cooldownAt = time.Now().Add(cooldown)
	}
}

func (p *mirrorPool) stats() []MirrorStat {
	p.mu.Lock()
	defer p.mu.Unlock()
	now := time.Now()
	out := make([]MirrorStat, 0, len(p.entries))
	for _, k := range p.order {
		e := p.entries[k]
		if e.downloads == 0 && e.failures == 0 {
			continue
		}
		out = append(out, MirrorStat{
			URL:       e.key,
			Downloads: e.downloads,
			Failures:  e.failures,
			Bytes:     e.totalBytes,
			EWMASpeed: e.ewmaBytesSec,
			Cooldown:  !e.cooldownAt.IsZero() && now.Before(e.cooldownAt),
		})
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].Bytes != out[j].Bytes {
			return out[i].Bytes > out[j].Bytes
		}
		return out[i].Downloads > out[j].Downloads
	})
	return out
}

type preparedTask struct {
	task       Task
	candidates []candidatePair
}

type sigJob struct {
	dst        string
	candidates []candidatePair
}

// ValidateFileName ensures a package filename cannot traverse outside CacheDir,
// inject flags, or embed control characters.
func ValidateFileName(name string) error {
	if name == "" || name == "." || name == ".." {
		return fmt.Errorf("invalid package filename %q", name)
	}
	if name[0] == '-' {
		return fmt.Errorf("package filename %q cannot start with '-'", name)
	}
	if strings.ContainsAny(name, "/\\\x00") {
		return fmt.Errorf("package filename %q contains path separator", name)
	}
	for i := 0; i < len(name); i++ {
		if name[i] < 0x20 || name[i] == 0x7f {
			return fmt.Errorf("package filename %q contains control character", name)
		}
	}
	return nil
}

// Run downloads all tasks concurrently across their mirror pools with resume, stall protection,
// mirror-level EWMA load balancing & circuit breaking, pipelined .sig prefetch, and size verification.
func Run(ctx context.Context, tasks []Task, opts Options) (BatchResult, error) {
	var res BatchResult
	if opts.CacheDir == "" {
		return res, errors.New("cache directory is required")
	}
	cacheMode := os.FileMode(0o700)
	if filepath.Clean(opts.CacheDir) == "/var/cache/pacman/pkg" {
		cacheMode = 0o755
	}
	if err := os.MkdirAll(opts.CacheDir, cacheMode); err != nil {
		return res, fmt.Errorf("create cache dir %s: %w", opts.CacheDir, err)
	}
	if err := verifyCacheDirSafety(opts.CacheDir, os.Geteuid() == 0); err != nil {
		return res, err
	}
	if os.Geteuid() == 0 {
		for _, extra := range opts.ExtraCacheDirs {
			if extra != "" {
				if err := verifyCacheDirSafety(extra, true); err != nil && !os.IsNotExist(err) {
					return res, err
				}
			}
		}
	}

	if opts.Concurrency <= 0 {
		opts.Concurrency = 12
	}
	if opts.StallTimeout <= 0 {
		opts.StallTimeout = 8 * time.Second
	}
	if opts.UserAgent == "" {
		opts.UserAgent = "pacbolt/0.4"
	}

	ordered := make([]preparedTask, len(tasks))
	for i, t := range tasks {
		ordered[i] = preparedTask{
			task:       t,
			candidates: buildCandidatePairs(t),
		}
	}
	sort.SliceStable(ordered, func(i, j int) bool {
		return ordered[i].task.ExpectedSize > ordered[j].task.ExpectedSize
	})

	var totalBytes int64
	pool := newMirrorPool()
	for _, pt := range ordered {
		totalBytes += pt.task.ExpectedSize
		pool.ensure(pt.candidates)
	}

	sigWorkers := opts.Concurrency / 2
	if sigWorkers < 4 {
		sigWorkers = 4
	}
	if sigWorkers > 8 {
		sigWorkers = 8
	}
	if len(ordered) < sigWorkers {
		sigWorkers = len(ordered)
	}

	// Ensure MaxConnsPerHost never queues active workers behind a smaller slot cap,
	// which would otherwise trip the stall watchdog on a healthy fast mirror.
	maxConns := opts.Concurrency + sigWorkers + 2
	transport := &http.Transport{
		Proxy: http.ProxyFromEnvironment,
		DialContext: (&net.Dialer{
			Timeout:   opts.StallTimeout,
			KeepAlive: 30 * time.Second,
		}).DialContext,
		MaxIdleConns:          maxConns * 4,
		MaxIdleConnsPerHost:   opts.Concurrency,
		MaxConnsPerHost:       maxConns,
		IdleConnTimeout:       30 * time.Second,
		TLSHandshakeTimeout:   opts.StallTimeout,
		ResponseHeaderTimeout: opts.StallTimeout,
		DisableCompression:    true,
		TLSNextProto:          make(map[string]func(authority string, c *tls.Conn) http.RoundTripper),
	}
	client := &http.Client{
		Transport:     transport,
		CheckRedirect: noHTTPSDowngradeRedirect,
	}
	defer transport.CloseIdleConnections()

	start := time.Now()
	var (
		progressBytes atomic.Int64
		netBytes      atomic.Int64
		donePkgs      atomic.Int64
		skipped       atomic.Int64
		downloaded    atomic.Int64
		failedCnt     atomic.Int64
		mu            sync.Mutex
		failed        []TaskError
	)

	stopProgress := make(chan struct{})
	progressDone := make(chan struct{})
	if opts.OnProgress != nil {
		go func() {
			defer close(progressDone)
			ticker := time.NewTicker(200 * time.Millisecond)
			defer ticker.Stop()
			for {
				select {
				case <-ticker.C:
					elapsed := time.Since(start)
					nb := netBytes.Load()
					spd := 0.0
					if elapsed > 0 {
						spd = (float64(nb) / (1024 * 1024)) / elapsed.Seconds()
					}
					opts.OnProgress(Progress{
						DonePackages:  int(donePkgs.Load()),
						TotalPackages: len(ordered),
						SkippedCached: int(skipped.Load()),
						Failed:        int(failedCnt.Load()),
						BytesDone:     progressBytes.Load(),
						NetBytesDone:  nb,
						BytesTotal:    totalBytes,
						SpeedMBs:      spd,
						Elapsed:       elapsed,
					})
				case <-stopProgress:
					return
				}
			}
		}()
	} else {
		close(progressDone)
	}

	sigTimeout := opts.StallTimeout
	if sigTimeout > 3*time.Second {
		sigTimeout = 3 * time.Second
	}
	sigJobs := make(chan sigJob, len(ordered)+4)
	var sigWG sync.WaitGroup
	for i := 0; i < sigWorkers; i++ {
		sigWG.Add(1)
		go func() {
			defer sigWG.Done()
			for sj := range sigJobs {
				if ctx.Err() != nil {
					return
				}
				_ = downloadOptionalSigWithFailover(ctx, client, sj.candidates, sj.dst, sigTimeout, opts.UserAgent)
			}
		}()
	}

	jobs := make(chan preparedTask, len(ordered))
	for _, pt := range ordered {
		jobs <- pt
	}
	close(jobs)

	workers := opts.Concurrency
	if workers > len(ordered) {
		workers = len(ordered)
	}
	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			buf := make([]byte, workerBufSize)
			for pt := range jobs {
				if ctx.Err() != nil {
					return
				}
				t := pt.task
				if err := ValidateFileName(t.FileName); err != nil {
					failedCnt.Add(1)
					mu.Lock()
					failed = append(failed, TaskError{Task: t, Err: err})
					mu.Unlock()
					donePkgs.Add(1)
					continue
				}

				if cachedPath, sz, ok := findCachedFile(opts.CacheDir, opts.ExtraCacheDirs, t.FileName, t.ExpectedSize); ok {
					skipped.Add(1)
					progressBytes.Add(sz)
					if t.DownloadSig && filepath.Dir(cachedPath) == filepath.Clean(opts.CacheDir) {
						if !fileExistsNonEmpty(cachedPath + ".sig") {
							sigJobs <- sigJob{dst: cachedPath + ".sig", candidates: pt.candidates}
						}
					}
					donePkgs.Add(1)
					continue
				}

				dst := filepath.Join(opts.CacheDir, t.FileName)
				chosenPair, err := fetchTask(ctx, client, pool, pt, dst, opts, buf, func(netDelta, progDelta int64) {
					if netDelta != 0 {
						netBytes.Add(netDelta)
					}
					if progDelta != 0 {
						progressBytes.Add(progDelta)
					}
				})
				if err != nil {
					failedCnt.Add(1)
					mu.Lock()
					failed = append(failed, TaskError{Task: t, Err: err})
					mu.Unlock()
				} else {
					downloaded.Add(1)
					if t.DownloadSig {
						orderedCands := prioritizeCandidate(pt.candidates, chosenPair)
						sigJobs <- sigJob{dst: dst + ".sig", candidates: orderedCands}
					}
				}
				donePkgs.Add(1)
			}
		}()
	}
	wg.Wait()
	close(sigJobs)
	sigWG.Wait()

	close(stopProgress)
	<-progressDone

	res.Downloaded = int(downloaded.Load())
	res.Skipped = int(skipped.Load())
	res.Failed = failed
	res.Bytes = netBytes.Load()
	res.Elapsed = time.Since(start)
	res.Mirrors = pool.stats()

	if opts.OnProgress != nil {
		spd := 0.0
		if res.Elapsed > 0 {
			spd = (float64(res.Bytes) / (1024 * 1024)) / res.Elapsed.Seconds()
		}
		opts.OnProgress(Progress{
			DonePackages:  int(donePkgs.Load()),
			TotalPackages: len(ordered),
			SkippedCached: res.Skipped,
			Failed:        len(res.Failed),
			BytesDone:     progressBytes.Load(),
			NetBytesDone:  res.Bytes,
			BytesTotal:    totalBytes,
			SpeedMBs:      spd,
			Elapsed:       res.Elapsed,
		})
	}
	if ctx.Err() != nil {
		return res, ctx.Err()
	}
	return res, nil
}

func buildCandidatePairs(t Task) []candidatePair {
	seen := map[string]bool{}
	var out []candidatePair
	add := func(u string) {
		u = strings.TrimSpace(u)
		if u == "" || seen[u] {
			return
		}
		seen[u] = true
		out = append(out, candidatePair{
			mirrorKey: mirrorOrigin(u),
			fullURL:   u,
		})
	}
	for _, m := range t.Mirrors {
		base := config.ExpandRepoURL(m, t.Repo, t.Arch)
		add(base + "/" + t.FileName)
	}
	add(t.PrimaryURL)
	return out
}

func findCachedFile(primaryDir string, extraDirs []string, fileName string, expectedSize int64) (string, int64, bool) {
	dirs := make([]string, 0, 1+len(extraDirs))
	dirs = append(dirs, primaryDir)
	dirs = append(dirs, extraDirs...)
	euid := os.Geteuid()
	for _, dir := range dirs {
		if dir == "" {
			continue
		}
		p := filepath.Join(dir, fileName)
		// Use Lstat to reject symlinks and non-regular files.
		info, err := os.Lstat(p)
		if err != nil || !info.Mode().IsRegular() {
			continue
		}
		if st, ok := info.Sys().(*syscall.Stat_t); ok {
			uid := int(st.Uid)
			// Accept files owned by root (system pacman cache) or current user.
			if uid != 0 && uid != euid {
				continue
			}
		}
		if expectedSize <= 0 || info.Size() == expectedSize {
			return p, info.Size(), true
		}
	}
	return "", 0, false
}

func fileExistsNonEmpty(path string) bool {
	info, err := os.Lstat(path)
	return err == nil && info.Mode().IsRegular() && info.Size() > 0
}

func prioritizeCandidate(cands []candidatePair, first candidatePair) []candidatePair {
	out := make([]candidatePair, 0, len(cands))
	if first.fullURL != "" {
		out = append(out, first)
	}
	for _, c := range cands {
		if c.fullURL != first.fullURL {
			out = append(out, c)
		}
	}
	return out
}

func fetchTask(ctx context.Context, client *http.Client, pool *mirrorPool, pt preparedTask, dst string, opts Options, buf []byte, onBytes func(netDelta, progDelta int64)) (candidatePair, error) {
	t := pt.task
	candidates := pt.candidates
	if len(candidates) == 0 {
		return candidatePair{}, fmt.Errorf("no download URLs for %s", t.FileName)
	}

	partPath := dst + ".pacbolt.part"
	var trackedProgBytes int64
	if info, err := os.Lstat(partPath); err == nil {
		if !info.Mode().IsRegular() {
			return candidatePair{}, fmt.Errorf("refusing non-regular partial file %s", partPath)
		}
		if st, ok := info.Sys().(*syscall.Stat_t); ok && int(st.Uid) != os.Geteuid() {
			return candidatePair{}, fmt.Errorf("refusing partial file %s not owned by current user", partPath)
		}
		sz := info.Size()
		if t.ExpectedSize > 0 && sz > t.ExpectedSize {
			_ = os.Remove(partPath)
		} else if sz > 0 {
			trackedProgBytes = sz
			if onBytes != nil {
				onBytes(0, sz)
			}
		}
	}

	resetTracked := func() {
		_ = os.Remove(partPath)
		if trackedProgBytes > 0 {
			prev := trackedProgBytes
			trackedProgBytes = 0
			if onBytes != nil {
				onBytes(0, -prev)
			}
		}
	}

	maxAttempts := opts.MaxRetries
	if maxAttempts <= 0 {
		maxAttempts = len(candidates)
		if maxAttempts < 3 {
			maxAttempts = 3
		}
		if maxAttempts > 8 {
			maxAttempts = 8
		}
	}

	tried := map[string]bool{}
	lastMirrorKey := ""
	var lastErr error
	for attempt := 0; attempt < maxAttempts; attempt++ {
		if ctx.Err() != nil {
			resetTracked()
			return candidatePair{}, ctx.Err()
		}
		cp, ok := pool.pick(candidates, tried)
		if !ok {
			tried = map[string]bool{}
			select {
			case <-time.After(400 * time.Millisecond):
			case <-ctx.Done():
				resetTracked()
				return candidatePair{}, ctx.Err()
			}
			cp, ok = pool.pick(candidates, tried)
			if !ok {
				break
			}
		}
		tried[cp.fullURL] = true

		// Never splice bytes across different mirrors: if switching mirrors after a partial
		// failure, discard the partial file so the new mirror fetches cleanly from byte 0.
		if lastMirrorKey != "" && lastMirrorKey != cp.mirrorKey {
			resetTracked()
		}
		lastMirrorKey = cp.mirrorKey

		delta, xferDur, err := downloadFileWithResume(ctx, client, cp.fullURL, partPath, t.ExpectedSize, opts.StallTimeout, opts.UserAgent, buf, func(netDelta, progDelta int64) {
			trackedProgBytes += progDelta
			if onBytes != nil {
				onBytes(netDelta, progDelta)
			}
		}, resetTracked)
		if err == nil {
			if t.DownloadSig {
				_ = os.Remove(dst + ".sig")
			}
			if renameErr := os.Rename(partPath, dst); renameErr != nil {
				pool.recordFailure(cp.mirrorKey)
				resetTracked()
				return candidatePair{}, fmt.Errorf("rename %s: %w", t.FileName, renameErr)
			}
			if delta > 0 {
				pool.recordSuccess(cp.mirrorKey, delta, xferDur)
			} else {
				pool.releaseOnly(cp.mirrorKey)
			}
			return cp, nil
		}
		pool.recordFailure(cp.mirrorKey)
		lastErr = fmt.Errorf("%s: %w", cp.fullURL, err)
	}
	resetTracked()
	return candidatePair{}, lastErr
}

func downloadFileWithResume(
	parent context.Context,
	client *http.Client,
	rawURL, partPath string,
	expectedSize int64,
	stallTimeout time.Duration,
	userAgent string,
	buf []byte,
	onBytes func(netDelta, progDelta int64),
	resetPartial func(),
) (deltaWritten int64, xferDur time.Duration, err error) {
	var existing int64
	if info, statErr := os.Lstat(partPath); statErr == nil {
		if !info.Mode().IsRegular() {
			return 0, 0, fmt.Errorf("refusing non-regular file %s", partPath)
		}
		existing = info.Size()
		if expectedSize > 0 && existing == expectedSize {
			// Enforce O_NOFOLLOW + regular file + UID check even on complete partial shortcut.
			f, oErr := openSafePartFile(partPath, os.O_RDONLY)
			if oErr != nil {
				return 0, 0, oErr
			}
			_ = f.Close()
			return 0, 0, nil
		}
		if expectedSize > 0 && existing > expectedSize {
			resetPartial()
			existing = 0
		}
	}

	reqCtx, cancel := context.WithCancel(parent)
	defer cancel()

	var stalled atomic.Bool
	timer := time.AfterFunc(stallTimeout, func() {
		stalled.Store(true)
		cancel()
	})
	defer timer.Stop()

	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, rawURL, nil)
	if err != nil {
		return 0, 0, err
	}
	req.Header.Set("User-Agent", userAgent)
	if existing > 0 {
		req.Header.Set("Range", fmt.Sprintf("bytes=%d-", existing))
	}

	resp, err := client.Do(req)
	if err != nil {
		if stalled.Load() {
			return 0, 0, fmt.Errorf("timeout waiting for headers (%s)", stallTimeout)
		}
		return 0, 0, err
	}
	defer resp.Body.Close()

	if strings.Contains(strings.ToLower(resp.Header.Get("Content-Type")), "text/html") {
		resetPartial()
		return 0, 0, errors.New("unexpected text/html response (captive portal or error page)")
	}

	var f *os.File
	switch resp.StatusCode {
	case http.StatusPartialContent:
		if existing > 0 {
			if err := validateContentRange(resp.Header.Get("Content-Range"), existing, expectedSize); err != nil {
				resetPartial()
				return 0, 0, err
			}
			f, err = openSafePartFile(partPath, os.O_WRONLY|os.O_APPEND)
		} else {
			f, err = openSafePartFile(partPath, os.O_WRONLY|os.O_CREATE|os.O_TRUNC)
		}
	case http.StatusOK:
		if existing > 0 {
			resetPartial()
			existing = 0
		}
		f, err = openSafePartFile(partPath, os.O_WRONLY|os.O_CREATE|os.O_TRUNC)
	case http.StatusRequestedRangeNotSatisfiable:
		if expectedSize > 0 && existing == expectedSize {
			sf, oErr := openSafePartFile(partPath, os.O_RDONLY)
			if oErr != nil {
				return 0, 0, oErr
			}
			_ = sf.Close()
			return 0, 0, nil
		}
		resetPartial()
		return 0, 0, fmt.Errorf("HTTP %d (reset partial)", resp.StatusCode)
	default:
		return 0, 0, fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	if err != nil {
		return 0, 0, err
	}
	closed := false
	defer func() {
		if !closed {
			_ = f.Close()
		}
	}()

	readCap := int64(maxUnboundedPkgBytes)
	if expectedSize > 0 {
		readCap = (expectedSize - existing) + 1
	}
	body := io.LimitReader(resp.Body, readCap)

	// Measure pure payload transfer duration after headers arrive (accurate EWMA!).
	xferStart := time.Now()
	timer.Reset(stallTimeout)
	resetInterval := stallTimeout / 4
	if resetInterval < 250*time.Millisecond {
		resetInterval = 250 * time.Millisecond
	}
	lastReset := xferStart
	windowStart := xferStart
	var windowBytes int64
	var written int64

	for {
		n, readErr := body.Read(buf)
		if n > 0 {
			if _, wErr := f.Write(buf[:n]); wErr != nil {
				return written, time.Since(xferStart), wErr
			}
			written += int64(n)
			windowBytes += int64(n)
			if onBytes != nil {
				onBytes(int64(n), int64(n))
			}

			now := time.Now()
			if now.Sub(lastReset) >= resetInterval {
				if stalled.Load() || reqCtx.Err() != nil {
					return written, time.Since(xferStart), fmt.Errorf("transfer stalled")
				}
				if wDur := now.Sub(windowStart); wDur >= stallTimeout {
					rate := float64(windowBytes) / wDur.Seconds()
					if rate < minDripBytesPerSec {
						cancel()
						return written, time.Since(xferStart), fmt.Errorf("slow mirror (%.1f KiB/s)", rate/1024)
					}
					windowStart = now
					windowBytes = 0
				}
				timer.Reset(stallTimeout)
				lastReset = now
			}
		}
		if readErr == io.EOF {
			break
		}
		if readErr != nil {
			if stalled.Load() {
				return written, time.Since(xferStart), fmt.Errorf("read stalled for %s", stallTimeout)
			}
			return written, time.Since(xferStart), readErr
		}
	}

	if err := f.Close(); err != nil {
		return written, time.Since(xferStart), err
	}
	closed = true

	total := existing + written
	if expectedSize > 0 && total != expectedSize {
		resetPartial()
		return written, time.Since(xferStart), fmt.Errorf("size mismatch: got %d, expected %d", total, expectedSize)
	}
	return written, time.Since(xferStart), nil
}

// validateContentRange strictly parses `bytes <start>-<end>/<total>` for HTTP 206 resume.
func validateContentRange(header string, wantStart, expectedSize int64) error {
	rest, ok := strings.CutPrefix(strings.TrimSpace(header), "bytes ")
	if !ok {
		return fmt.Errorf("invalid 206 Content-Range %q", header)
	}
	rangePart, totalPart, ok := strings.Cut(rest, "/")
	if !ok {
		return fmt.Errorf("invalid 206 Content-Range %q", header)
	}
	startStr, endStr, ok := strings.Cut(rangePart, "-")
	if !ok {
		return fmt.Errorf("invalid 206 Content-Range %q", header)
	}
	start, err1 := strconv.ParseInt(startStr, 10, 64)
	end, err2 := strconv.ParseInt(endStr, 10, 64)
	if err1 != nil || err2 != nil || start != wantStart || end < start {
		return fmt.Errorf("mismatched 206 Content-Range %q (expected start %d)", header, wantStart)
	}
	if totalPart != "*" {
		total, err3 := strconv.ParseInt(totalPart, 10, 64)
		if err3 != nil || (expectedSize > 0 && total != expectedSize) {
			return fmt.Errorf("mismatched 206 Content-Range total %q (expected %d)", header, expectedSize)
		}
	}
	return nil
}

func openSafePartFile(path string, flags int) (*os.File, error) {
	f, err := os.OpenFile(path, flags|syscall.O_NOFOLLOW, 0o644)
	if err != nil {
		return nil, err
	}
	info, err := f.Stat()
	if err != nil {
		f.Close()
		return nil, err
	}
	if !info.Mode().IsRegular() {
		f.Close()
		return nil, fmt.Errorf("refusing non-regular file %s", path)
	}
	if st, ok := info.Sys().(*syscall.Stat_t); ok && int(st.Uid) != os.Geteuid() {
		f.Close()
		return nil, fmt.Errorf("refusing partial file %s not owned by current user", path)
	}
	return f, nil
}

func verifyCacheDirSafety(dir string, asRoot bool) error {
	info, err := os.Lstat(dir)
	if err != nil {
		return err
	}
	if !info.IsDir() {
		return fmt.Errorf("cache dir %s is not a directory", dir)
	}
	if asRoot {
		if info.Mode().Perm()&0o022 != 0 {
			return fmt.Errorf("refusing group/world-writable cache directory %s when running as root", dir)
		}
		if st, ok := info.Sys().(*syscall.Stat_t); ok && st.Uid != 0 {
			return fmt.Errorf("refusing non-root-owned cache directory %s when running as root", dir)
		}
	} else if info.Mode().Perm()&0o002 != 0 {
		return fmt.Errorf("refusing world-writable cache directory %s", dir)
	}
	return nil
}

func downloadOptionalSigWithFailover(parent context.Context, client *http.Client, candidates []candidatePair, dst string, timeout time.Duration, userAgent string) error {
	if fileExistsNonEmpty(dst) {
		return nil
	}
	limit := len(candidates)
	if limit > 3 {
		limit = 3
	}
	var lastErr error
	for i := 0; i < limit; i++ {
		if parent.Err() != nil {
			return parent.Err()
		}
		if err := downloadOptionalSig(parent, client, candidates[i].fullURL+".sig", dst, timeout, userAgent); err == nil {
			return nil
		} else {
			lastErr = err
		}
	}
	return lastErr
}

func downloadOptionalSig(parent context.Context, client *http.Client, sigURL, dst string, timeout time.Duration, userAgent string) error {
	ctx, cancel := context.WithTimeout(parent, timeout)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, sigURL, nil)
	if err != nil {
		return err
	}
	req.Header.Set("User-Agent", userAgent)
	resp, err := client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("sig HTTP %d", resp.StatusCode)
	}
	tmp, err := os.CreateTemp(filepath.Dir(dst), ".pacbolt-sig-*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	n, err := io.Copy(tmp, io.LimitReader(resp.Body, maxSigBytes+1))
	if err != nil || n == 0 || n > maxSigBytes {
		tmp.Close()
		_ = os.Remove(tmpName)
		if err != nil {
			return err
		}
		return fmt.Errorf("invalid sig size %d", n)
	}
	if err := tmp.Chmod(0o644); err != nil {
		tmp.Close()
		_ = os.Remove(tmpName)
		return err
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	return os.Rename(tmpName, dst)
}

func noHTTPSDowngradeRedirect(req *http.Request, via []*http.Request) error {
	if len(via) >= 5 {
		return errors.New("stopped after 5 redirects")
	}
	// Check the immediately preceding hop so http -> https -> http downgrades are also blocked.
	if len(via) > 0 && strings.EqualFold(via[len(via)-1].URL.Scheme, "https") && !strings.EqualFold(req.URL.Scheme, "https") {
		return fmt.Errorf("refused HTTPS->%s redirect to %s", req.URL.Scheme, req.URL.Host)
	}
	return nil
}
