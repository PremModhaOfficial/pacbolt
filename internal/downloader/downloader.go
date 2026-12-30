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
	BytesDone     int64   // total progress bytes (cached + downloaded)
	NetBytesDone  int64   // actual bytes transferred over network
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
// Caller MUST pair every successful pick with recordSuccess or recordFailure to release inflight.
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
			// Optimistic untried score with gentle mirrorlist-order tiebreaker.
			baseScore = 10_000_000 - float64(idx)*150_000
			if baseScore < 1_000_000 {
				baseScore = 1_000_000
			}
		}
		// Divide by (1 + inflight) to spread initial wave across top mirrors and proportionally
		// allocate more concurrent streams to faster mirrors without hammering one host.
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

func (p *mirrorPool) recordSuccess(mirrorKey string, bytes int64, dur time.Duration) {
	p.mu.Lock()
	defer p.mu.Unlock()
	e := p.entries[mirrorKey]
	if e == nil {
		return
	}
	if e.inflight > 0 {
		e.inflight--
	}
	e.downloads++
	e.totalBytes += bytes
	e.consecFails = 0
	e.cooldownAt = time.Time{}
	if dur > 0 && bytes > 0 {
		sample := float64(bytes) / dur.Seconds()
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

// ValidateFileName ensures a package filename cannot traverse outside CacheDir.
func ValidateFileName(name string) error {
	if name == "" || name == "." || name == ".." {
		return fmt.Errorf("invalid package filename %q", name)
	}
	if strings.ContainsAny(name, "/\\\x00") {
		return fmt.Errorf("package filename %q contains path separator", name)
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
	if os.Geteuid() == 0 {
		if err := verifyRootCacheDirSafety(opts.CacheDir); err != nil {
			return res, err
		}
	}
	if opts.Concurrency <= 0 {
		opts.Concurrency = 12
	}
	if opts.StallTimeout <= 0 {
		opts.StallTimeout = 8 * time.Second
	}
	if opts.UserAgent == "" {
		opts.UserAgent = "pacbolt/0.3"
	}

	// Largest packages first keeps tail latency low.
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

	maxPerHost := opts.Concurrency / 2
	if maxPerHost < 4 {
		maxPerHost = 4
	}
	transport := &http.Transport{
		Proxy: http.ProxyFromEnvironment,
		DialContext: (&net.Dialer{
			Timeout:   opts.StallTimeout,
			KeepAlive: 30 * time.Second,
		}).DialContext,
		MaxIdleConns:          opts.Concurrency * 4,
		MaxIdleConnsPerHost:   maxPerHost,
		MaxConnsPerHost:       maxPerHost,
		IdleConnTimeout:       30 * time.Second,
		TLSHandshakeTimeout:   opts.StallTimeout,
		ResponseHeaderTimeout: opts.StallTimeout,
		DisableCompression:    true,
		// Use HTTP/1.1 multi-TCP for bulk binary package transfers to avoid HTTP/2 single-flow HoL caps.
		TLSNextProto: make(map[string]func(authority string, c *tls.Conn) http.RoundTripper),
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

	// Dedicated small worker pool for pipelined .sig downloads so main package workers don't stall on RTT.
	sigJobs := make(chan sigJob, len(ordered)+4)
	var sigWG sync.WaitGroup
	sigWorkers := 4
	if len(ordered) < sigWorkers {
		sigWorkers = len(ordered)
	}
	for i := 0; i < sigWorkers; i++ {
		sigWG.Add(1)
		go func() {
			defer sigWG.Done()
			for sj := range sigJobs {
				if ctx.Err() != nil {
					return
				}
				_ = downloadOptionalSigWithFailover(ctx, client, sj.candidates, sj.dst, opts.StallTimeout, opts.UserAgent)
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
					// If package is cached in our writable CacheDir and missing .sig, queue .sig prefetch.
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
						// Re-order candidates so the mirror that succeeded on the package is tried first.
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
	<-progressDone // synchronize before final OnProgress callback (eliminates data race!)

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
	for _, dir := range dirs {
		if dir == "" {
			continue
		}
		p := filepath.Join(dir, fileName)
		if info, err := os.Stat(p); err == nil && !info.IsDir() {
			if expectedSize <= 0 || info.Size() == expectedSize {
				return p, info.Size(), true
			}
		}
	}
	return "", 0, false
}

func fileExistsNonEmpty(path string) bool {
	info, err := os.Stat(path)
	return err == nil && !info.IsDir() && info.Size() > 0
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
	// Account any valid pre-existing partial bytes once into progressBytes (not netBytes).
	var trackedProgBytes int64
	if info, err := os.Lstat(partPath); err == nil && info.Mode().IsRegular() {
		sz := info.Size()
		if t.ExpectedSize > 0 && sz > t.ExpectedSize {
			_ = os.Remove(partPath)
		} else if sz > 0 {
			trackedProgBytes = sz
			if onBytes != nil {
				onBytes(0, sz)
			}
		}
	} else if err == nil && !info.Mode().IsRegular() {
		return candidatePair{}, fmt.Errorf("refusing non-regular partial file %s", partPath)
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
	var lastErr error
	for attempt := 0; attempt < maxAttempts; attempt++ {
		if ctx.Err() != nil {
			_ = os.Remove(partPath)
			return candidatePair{}, ctx.Err()
		}
		cp, ok := pool.pick(candidates, tried)
		if !ok {
			// Single-mirror or exhausted pool with retries remaining: reset tried and back off briefly.
			tried = map[string]bool{}
			select {
			case <-time.After(400 * time.Millisecond):
			case <-ctx.Done():
				_ = os.Remove(partPath)
				return candidatePair{}, ctx.Err()
			}
			cp, ok = pool.pick(candidates, tried)
			if !ok {
				break
			}
		}
		tried[cp.fullURL] = true

		attemptStart := time.Now()
		delta, err := downloadFileWithResume(ctx, client, cp.fullURL, partPath, t.ExpectedSize, opts.StallTimeout, opts.UserAgent, buf, func(netDelta, progDelta int64) {
			trackedProgBytes += progDelta
			if onBytes != nil {
				onBytes(netDelta, progDelta)
			}
		}, &trackedProgBytes)
		if err == nil {
			// Remove any stale .sig before moving the freshly fetched package into place.
			if t.DownloadSig {
				_ = os.Remove(dst + ".sig")
			}
			if renameErr := os.Rename(partPath, dst); renameErr != nil {
				pool.recordFailure(cp.mirrorKey)
				_ = os.Remove(partPath)
				return candidatePair{}, fmt.Errorf("rename %s: %w", t.FileName, renameErr)
			}
			pool.recordSuccess(cp.mirrorKey, delta, time.Since(attemptStart))
			return cp, nil
		}
		pool.recordFailure(cp.mirrorKey)
		lastErr = fmt.Errorf("%s: %w", cp.fullURL, err)
	}
	// Clean up partial file on terminal failure so stale garbage is never left behind.
	_ = os.Remove(partPath)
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
	trackedProg *int64,
) (deltaWritten int64, err error) {
	var existing int64
	if info, statErr := os.Lstat(partPath); statErr == nil {
		if !info.Mode().IsRegular() {
			return 0, fmt.Errorf("refusing non-regular file %s", partPath)
		}
		existing = info.Size()
		if expectedSize > 0 && existing == expectedSize {
			return 0, nil
		}
		if expectedSize > 0 && existing > expectedSize {
			_ = os.Remove(partPath)
			if *trackedProg > 0 && onBytes != nil {
				onBytes(0, -*trackedProg)
			}
			existing = 0
		}
	}

	reqCtx, cancel := context.WithCancel(parent)
	defer cancel()

	// Start stall watchdog BEFORE client.Do so connect/TLS/header hangs also obey stallTimeout.
	var stalled atomic.Bool
	timer := time.AfterFunc(stallTimeout, func() {
		stalled.Store(true)
		cancel()
	})
	defer timer.Stop()

	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, rawURL, nil)
	if err != nil {
		return 0, err
	}
	req.Header.Set("User-Agent", userAgent)
	if existing > 0 {
		req.Header.Set("Range", fmt.Sprintf("bytes=%d-", existing))
	}

	resp, err := client.Do(req)
	if err != nil {
		if stalled.Load() {
			return 0, fmt.Errorf("timeout waiting for headers (%s)", stallTimeout)
		}
		return 0, err
	}
	defer resp.Body.Close()

	resetPartial := func() {
		_ = os.Remove(partPath)
		if *trackedProg > 0 && onBytes != nil {
			onBytes(0, -*trackedProg)
		}
		existing = 0
	}

	var f *os.File
	switch resp.StatusCode {
	case http.StatusPartialContent:
		if existing > 0 {
			cr := resp.Header.Get("Content-Range")
			wantPrefix := fmt.Sprintf("bytes %d-", existing)
			if !strings.HasPrefix(cr, wantPrefix) {
				resetPartial()
				return 0, fmt.Errorf("invalid 206 Content-Range %q (expected %q)", cr, wantPrefix)
			}
			f, err = openSafePartFile(partPath, os.O_WRONLY|os.O_APPEND)
		} else {
			f, err = openSafePartFile(partPath, os.O_WRONLY|os.O_CREATE|os.O_TRUNC)
		}
	case http.StatusOK:
		if existing > 0 {
			resetPartial()
		}
		f, err = openSafePartFile(partPath, os.O_WRONLY|os.O_CREATE|os.O_TRUNC)
	case http.StatusRequestedRangeNotSatisfiable:
		if expectedSize > 0 && existing == expectedSize {
			return 0, nil
		}
		resetPartial()
		return 0, fmt.Errorf("HTTP %d (reset partial)", resp.StatusCode)
	default:
		return 0, fmt.Errorf("HTTP %d", resp.StatusCode)
	}
	if err != nil {
		return 0, err
	}
	closed := false
	defer func() {
		if !closed {
			_ = f.Close()
		}
	}()

	// Cap streamed bytes to prevent unbounded disk exhaustion.
	readCap := int64(maxUnboundedPkgBytes)
	if expectedSize > 0 {
		readCap = (expectedSize - existing) + 1
	}
	body := io.LimitReader(resp.Body, readCap)

	timer.Reset(stallTimeout)
	resetInterval := stallTimeout / 4
	if resetInterval < 250*time.Millisecond {
		resetInterval = 250 * time.Millisecond
	}
	lastReset := time.Now()
	windowStart := lastReset
	var windowBytes int64
	var written int64

	for {
		n, readErr := body.Read(buf)
		if n > 0 {
			if _, wErr := f.Write(buf[:n]); wErr != nil {
				return written, wErr
			}
			written += int64(n)
			windowBytes += int64(n)
			if onBytes != nil {
				onBytes(int64(n), int64(n))
			}

			now := time.Now()
			if now.Sub(lastReset) >= resetInterval {
				if stalled.Load() || reqCtx.Err() != nil {
					return written, fmt.Errorf("transfer stalled")
				}
				// Slow-drip check over a full stallTimeout window.
				if wDur := now.Sub(windowStart); wDur >= stallTimeout {
					rate := float64(windowBytes) / wDur.Seconds()
					if rate < minDripBytesPerSec {
						cancel()
						return written, fmt.Errorf("slow mirror (%.1f KiB/s)", rate/1024)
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
				return written, fmt.Errorf("read stalled for %s", stallTimeout)
			}
			return written, readErr
		}
	}

	if err := f.Close(); err != nil {
		return written, err
	}
	closed = true

	total := existing + written
	if expectedSize > 0 && total != expectedSize {
		// Clean EOF with wrong byte count indicates corrupt/truncated/HTML response;
		// delete partial so the next mirror starts cleanly instead of appending onto garbage!
		resetPartial()
		return written, fmt.Errorf("size mismatch: got %d, expected %d", total, expectedSize)
	}
	return written, nil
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

func verifyRootCacheDirSafety(dir string) error {
	info, err := os.Lstat(dir)
	if err != nil {
		return err
	}
	if !info.IsDir() {
		return fmt.Errorf("cache dir %s is not a directory", dir)
	}
	if info.Mode().Perm()&0o002 != 0 {
		return fmt.Errorf("refusing world-writable cache directory %s when running as root", dir)
	}
	if st, ok := info.Sys().(*syscall.Stat_t); ok && st.Uid != 0 {
		return fmt.Errorf("refusing non-root-owned cache directory %s when running as root", dir)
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
	if len(via) > 0 && strings.EqualFold(via[0].URL.Scheme, "https") && !strings.EqualFold(req.URL.Scheme, "https") {
		return fmt.Errorf("refused HTTPS->%s redirect to %s", req.URL.Scheme, req.URL.Host)
	}
	return nil
}
