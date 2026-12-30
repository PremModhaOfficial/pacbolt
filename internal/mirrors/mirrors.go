package mirrors

import (
	"context"
	"encoding/json"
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
	"syscall"
	"time"
)

const (
	StatusURL       = "https://archlinux.org/mirrors/status/json/"
	maxStatusBytes  = 16 << 20 // 16 MiB safety cap on Arch mirror status JSON
	maxPerCountry   = 4        // geographic diversity cap when --country is unset
	stage1MaxProbe  = 120      // max geographically diverse mirrors to TTFB-screen
	stage2DefaultN  = 20       // top lowest-TTFB mirrors to throughput-test
	stage2Parallel  = 3        // low concurrency during throughput phase avoids downlink contention
	minTransferByte = 64 << 10
)

// ArchStatusResponse mirrors https://archlinux.org/mirrors/status/json/.
type ArchStatusResponse struct {
	URLs []Candidate `json:"urls"`
}

// Candidate represents one Arch Linux mirror endpoint.
type Candidate struct {
	URL           string  `json:"url"`
	Protocol      string  `json:"protocol"`
	Active        bool    `json:"active"`
	Country       string  `json:"country"`
	CountryCode   string  `json:"country_code"`
	CompletionPct float64 `json:"completion_pct"`
	Delay         *int    `json:"delay"`
	Score         float64 `json:"score"`
	IPv4          bool    `json:"ipv4"`
	IPv6          bool    `json:"ipv6"`
	LastSync      string  `json:"last_sync"`
}

// Result holds the live benchmark measurement for one mirror.
type Result struct {
	Candidate      Candidate
	ServerTemplate string // e.g. https://mirror.example.org/archlinux/$repo/os/$arch
	TTFB           time.Duration
	Total          time.Duration
	Bytes          int64
	SpeedMBs       float64
	RankScore      float64
	Err            error
}

// Options configures mirror filtering and 2-stage benchmarking.
type Options struct {
	Countries      []string
	Protocol       string // "https", "http", or "any"
	MaxAgeHours    float64
	MaxCandidates  int
	Concurrency    int
	ProbeTimeout   time.Duration
	ProbeMaxBytes  int64
	ProbePath      string // relative to mirror root, e.g. extra/os/x86_64/extra.db
	Top            int
	StatusEndpoint string
}

// DefaultOptions returns sensible 2-stage benchmarking defaults.
func DefaultOptions() Options {
	return Options{
		Protocol:       "https",
		MaxAgeHours:    12,
		MaxCandidates:  stage1MaxProbe,
		Concurrency:    30,
		ProbeTimeout:   4 * time.Second,
		ProbeMaxBytes:  1 << 20, // 1 MiB per Stage-2 throughput test
		ProbePath:      "extra/os/x86_64/extra.db",
		Top:            15,
		StatusEndpoint: StatusURL,
	}
}

// FetchCandidates downloads the official Arch Linux mirror status list safely.
func FetchCandidates(ctx context.Context, endpoint string) ([]Candidate, error) {
	if endpoint == "" {
		endpoint = StatusURL
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", "pacbolt/0.3")
	client := &http.Client{
		Timeout:       15 * time.Second,
		CheckRedirect: noHTTPSDowngradeRedirect,
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("mirror status returned HTTP %s", resp.Status)
	}
	var parsed ArchStatusResponse
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxStatusBytes)).Decode(&parsed); err != nil {
		return nil, fmt.Errorf("decode mirror status JSON: %w", err)
	}
	return parsed.URLs, nil
}

// ValidateMirrorURL ensures a mirror URL is safe to write into /etc/pacman.d/mirrorlist
// (valid scheme, host, no whitespace/control characters that could inject pacman.conf directives).
func ValidateMirrorURL(raw, allowedProto string) (string, error) {
	if strings.ContainsAny(raw, "\r\n\t\x00 ") {
		return "", fmt.Errorf("mirror URL contains forbidden whitespace/control chars")
	}
	u, err := url.Parse(raw)
	if err != nil {
		return "", err
	}
	scheme := strings.ToLower(u.Scheme)
	if scheme != "https" && scheme != "http" {
		return "", fmt.Errorf("unsupported scheme %q", u.Scheme)
	}
	want := strings.ToLower(strings.TrimSpace(allowedProto))
	if want != "" && want != "any" && scheme != want {
		return "", fmt.Errorf("scheme %q does not match required protocol %q", scheme, want)
	}
	if u.Host == "" {
		return "", fmt.Errorf("mirror URL missing host")
	}
	return strings.TrimRight(raw, "/") + "/", nil
}

// Filter selects healthy, recently synced, URL-validated mirrors matching opts.
// When Countries is empty, it selects geographically diverse mirrors across all countries
// instead of letting Europe-biased Arch Score drop Asian/Americas/Oceania mirrors.
func Filter(all []Candidate, opts Options) []Candidate {
	countrySet := map[string]bool{}
	for _, c := range opts.Countries {
		cc := strings.ToUpper(strings.TrimSpace(c))
		if cc != "" {
			countrySet[cc] = true
		}
	}
	wantProto := strings.ToLower(strings.TrimSpace(opts.Protocol))
	cutoff := time.Now().Add(-time.Duration(opts.MaxAgeHours * float64(time.Hour)))

	var valid []Candidate
	seen := map[string]bool{}
	for _, c := range all {
		if !c.Active || c.CompletionPct < 0.99 {
			continue
		}
		if wantProto != "" && wantProto != "any" && strings.ToLower(c.Protocol) != wantProto {
			continue
		}
		cleanURL, err := ValidateMirrorURL(c.URL, wantProto)
		if err != nil {
			continue
		}
		c.URL = cleanURL
		if len(countrySet) > 0 {
			if !countrySet[strings.ToUpper(c.CountryCode)] && !countrySet[strings.ToUpper(c.Country)] {
				continue
			}
		}
		if opts.MaxAgeHours > 0 {
			if c.LastSync == "" {
				continue
			}
			t, err := time.Parse(time.RFC3339, c.LastSync)
			if err != nil || t.Before(cutoff) {
				continue
			}
		}
		if seen[c.URL] {
			continue
		}
		seen[c.URL] = true
		valid = append(valid, c)
	}

	// Sort valid mirrors by Arch Score within each country.
	sort.Slice(valid, func(i, j int) bool {
		si, sj := valid[i].Score, valid[j].Score
		if si <= 0 {
			si = 9999
		}
		if sj <= 0 {
			sj = 9999
		}
		return si < sj
	})

	// If no country filter is set, ALWAYS apply the per-country diversity cap round-robin
	// so every region is represented in Stage 1 TTFB screening.
	var out []Candidate
	if len(countrySet) == 0 {
		byCountry := map[string][]Candidate{}
		var countryKeys []string
		for _, c := range valid {
			cc := strings.ToUpper(c.CountryCode)
			if cc == "" {
				cc = "ZZ"
			}
			if _, ok := byCountry[cc]; !ok {
				countryKeys = append(countryKeys, cc)
			}
			if len(byCountry[cc]) < maxPerCountry {
				byCountry[cc] = append(byCountry[cc], c)
			}
		}
		sort.Strings(countryKeys)
		for round := 0; round < maxPerCountry; round++ {
			for _, cc := range countryKeys {
				if round < len(byCountry[cc]) {
					out = append(out, byCountry[cc][round])
					if opts.MaxCandidates > 0 && len(out) >= opts.MaxCandidates {
						return out
					}
				}
			}
		}
	} else {
		out = valid
		if opts.MaxCandidates > 0 && len(out) > opts.MaxCandidates {
			out = out[:opts.MaxCandidates]
		}
	}
	return out
}

// CandidatesFromServerURLs converts pacman Server lines into Candidate entries for benchmarking current mirrors.
func CandidatesFromServerURLs(servers []string) []Candidate {
	var out []Candidate
	seen := map[string]bool{}
	for _, s := range servers {
		trimmed := strings.TrimRight(strings.TrimSpace(s), "/")
		base := strings.TrimSuffix(trimmed, "/$repo/os/$arch")
		clean, err := ValidateMirrorURL(base, "any")
		if err != nil {
			continue
		}
		if seen[clean] {
			continue
		}
		seen[clean] = true
		proto := "https"
		if strings.HasPrefix(clean, "http://") {
			proto = "http"
		}
		out = append(out, Candidate{
			URL:           clean,
			Protocol:      proto,
			Active:        true,
			CompletionPct: 1.0,
		})
	}
	return out
}

// Benchmark runs a 2-stage benchmark:
//   - Stage 1 (when len(candidates) > stage2Limit): high-concurrency lightweight TTFB screen
//     (`Range: bytes=0-0`) to eliminate slow/dead mirrors without wasting bandwidth.
//   - Stage 2: low-concurrency (3 workers) payload throughput test on the top lowest-TTFB
//     mirrors, reusing keep-alive connections and avoiding downlink self-contention.
//
// onProgress is always invoked serialized (safe for stateful callers).
func Benchmark(ctx context.Context, candidates []Candidate, opts Options, onProgress func(done, total int, r Result)) []Result {
	if len(candidates) == 0 {
		return nil
	}
	timeout := opts.ProbeTimeout
	if timeout <= 0 {
		timeout = 4 * time.Second
	}
	maxBytes := opts.ProbeMaxBytes
	if maxBytes <= 0 {
		maxBytes = 1 << 20
	}
	probePath := strings.TrimLeft(opts.ProbePath, "/")
	if probePath == "" {
		probePath = "extra/os/x86_64/extra.db"
	}

	stage1Conc := opts.Concurrency
	if stage1Conc <= 0 {
		stage1Conc = 30
	}
	if stage1Conc > len(candidates) {
		stage1Conc = len(candidates)
	}

	stage2Limit := opts.Top + 5
	if stage2Limit < stage2DefaultN {
		stage2Limit = stage2DefaultN
	}

	transport := &http.Transport{
		Proxy: http.ProxyFromEnvironment,
		DialContext: (&net.Dialer{
			Timeout:   timeout,
			KeepAlive: 15 * time.Second,
		}).DialContext,
		DisableKeepAlives:     false,
		DisableCompression:    true,
		TLSHandshakeTimeout:   timeout,
		ResponseHeaderTimeout: timeout,
		MaxIdleConns:          stage1Conc * 2,
		MaxIdleConnsPerHost:   2,
	}
	defer transport.CloseIdleConnections()

	client := &http.Client{
		Transport:     transport,
		CheckRedirect: noHTTPSDowngradeRedirect,
	}

	var failedResults []Result
	throughputTargets := candidates

	// Stage 1: fast TTFB screen if candidate pool exceeds Stage 2 target size.
	if len(candidates) > stage2Limit {
		ttfbTimeout := timeout
		if ttfbTimeout > 2500*time.Millisecond {
			ttfbTimeout = 2500 * time.Millisecond
		}
		screened := runProbePool(ctx, candidates, stage1Conc, func(c Candidate) Result {
			return probeTTFB(ctx, client, c, probePath, ttfbTimeout)
		}, nil)

		var live []Result
		for _, r := range screened {
			if r.Err != nil {
				failedResults = append(failedResults, r)
			} else {
				live = append(live, r)
			}
		}
		sort.Slice(live, func(i, j int) bool {
			return live[i].TTFB < live[j].TTFB
		})
		if len(live) > stage2Limit {
			live = live[:stage2Limit]
		}
		throughputTargets = make([]Candidate, len(live))
		for i, r := range live {
			throughputTargets[i] = r.Candidate
		}
	}

	// Stage 2: low-concurrency throughput test (avoids 15-way downlink contention).
	stage2Conc := stage2Parallel
	if len(throughputTargets) < stage2Conc {
		stage2Conc = len(throughputTargets)
	}
	results := runProbePool(ctx, throughputTargets, stage2Conc, func(c Candidate) Result {
		return probeThroughput(ctx, client, c, probePath, maxBytes, timeout)
	}, onProgress)

	results = append(results, failedResults...)

	sort.Slice(results, func(i, j int) bool {
		if (results[i].Err == nil) != (results[j].Err == nil) {
			return results[i].Err == nil
		}
		if results[i].Err != nil {
			return results[i].Total < results[j].Total
		}
		return results[i].RankScore > results[j].RankScore
	})
	return results
}

func runProbePool(ctx context.Context, candidates []Candidate, workers int, fn func(Candidate) Result, onProgress func(done, total int, r Result)) []Result {
	if len(candidates) == 0 || workers <= 0 {
		return nil
	}
	jobs := make(chan Candidate, len(candidates))
	for _, c := range candidates {
		jobs <- c
	}
	close(jobs)

	results := make([]Result, 0, len(candidates))
	var mu sync.Mutex
	var cbMu sync.Mutex
	var wg sync.WaitGroup
	doneCount := 0

	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for c := range jobs {
				if ctx.Err() != nil {
					return
				}
				r := fn(c)
				mu.Lock()
				results = append(results, r)
				doneCount++
				d := doneCount
				mu.Unlock()
				if onProgress != nil {
					cbMu.Lock()
					onProgress(d, len(candidates), r)
					cbMu.Unlock()
				}
			}
		}()
	}
	wg.Wait()
	return results
}

func probeTTFB(parent context.Context, client *http.Client, c Candidate, probePath string, timeout time.Duration) Result {
	root := strings.TrimRight(c.URL, "/")
	res := Result{
		Candidate:      c,
		ServerTemplate: root + "/$repo/os/$arch",
	}
	ctx, cancel := context.WithTimeout(parent, timeout)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, root+"/"+probePath, nil)
	if err != nil {
		res.Err = err
		return res
	}
	req.Header.Set("User-Agent", "pacbolt/0.3")
	req.Header.Set("Range", "bytes=0-0")

	start := time.Now()
	resp, err := client.Do(req)
	if err != nil {
		res.Total = time.Since(start)
		res.Err = err
		return res
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK && resp.StatusCode != http.StatusPartialContent {
		res.Total = time.Since(start)
		res.Err = fmt.Errorf("HTTP %d", resp.StatusCode)
		return res
	}
	if isHTMLContentType(resp.Header.Get("Content-Type")) {
		res.Total = time.Since(start)
		res.Err = errors.New("unexpected text/html response (captive portal or error page)")
		return res
	}
	res.TTFB = time.Since(start)
	// Drain tiny range response so keep-alive connection returns cleanly to pool.
	if resp.StatusCode == http.StatusPartialContent {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
	}
	res.Total = time.Since(start)
	return res
}

func probeThroughput(parent context.Context, client *http.Client, c Candidate, probePath string, maxBytes int64, timeout time.Duration) Result {
	root := strings.TrimRight(c.URL, "/")
	res := Result{
		Candidate:      c,
		ServerTemplate: root + "/$repo/os/$arch",
	}
	ctx, cancel := context.WithTimeout(parent, timeout)
	defer cancel()

	target := root + "/" + probePath
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, target, nil)
	if err != nil {
		res.Err = err
		return res
	}
	req.Header.Set("User-Agent", "pacbolt/0.3")
	req.Header.Set("Range", fmt.Sprintf("bytes=0-%d", maxBytes-1))

	start := time.Now()
	resp, err := client.Do(req)
	if err != nil {
		res.Total = time.Since(start)
		res.Err = err
		return res
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK && resp.StatusCode != http.StatusPartialContent {
		res.Total = time.Since(start)
		res.Err = fmt.Errorf("HTTP %d", resp.StatusCode)
		return res
	}
	if isHTMLContentType(resp.Header.Get("Content-Type")) {
		res.Total = time.Since(start)
		res.Err = errors.New("unexpected text/html response (captive portal or error page)")
		return res
	}

	res.TTFB = time.Since(start)
	dlStart := time.Now()
	n, err := io.Copy(io.Discard, io.LimitReader(resp.Body, maxBytes))
	res.Total = time.Since(start)
	dlElapsed := time.Since(dlStart)
	res.Bytes = n

	if parent.Err() != nil {
		res.Err = parent.Err()
		return res
	}
	if n == 0 {
		if err != nil {
			res.Err = err
		} else {
			res.Err = fmt.Errorf("empty response")
		}
		return res
	}
	// Accept per-probe DeadlineExceeded after receiving substantial bytes so slower mirrors still rank fairly.
	if err != nil && n < minTransferByte {
		res.Err = err
		return res
	}

	eff := dlElapsed
	if eff < 5*time.Millisecond {
		eff = res.Total
	}
	if eff > 0 {
		res.SpeedMBs = (float64(n) / (1024 * 1024)) / eff.Seconds()
	}
	latencyPenalty := 1.0 + res.TTFB.Seconds()*0.8
	res.RankScore = res.SpeedMBs / latencyPenalty
	return res
}

// RenderMirrorlist formats the top successful benchmark results as a pacman mirrorlist,
// sanitizing all fields to prevent pacman.conf directive injection.
func RenderMirrorlist(results []Result, top int) string {
	var b strings.Builder
	b.WriteString("################################################################################\n")
	b.WriteString("################## Arch Linux mirrorlist generated by pacbolt ##################\n")
	b.WriteString("################################################################################\n")
	fmt.Fprintf(&b, "# When: %s\n", time.Now().UTC().Format("2006-01-02 15:04:05 UTC"))
	b.WriteString("# Ranked by live 2-stage TTFB + throughput from this machine.\n\n")

	count := 0
	for _, r := range results {
		if r.Err != nil {
			continue
		}
		base := strings.TrimSuffix(r.ServerTemplate, "/$repo/os/$arch")
		if _, err := ValidateMirrorURL(base, "any"); err != nil {
			continue
		}
		cc := sanitizeCommentToken(r.Candidate.CountryCode)
		if cc != "" {
			fmt.Fprintf(&b, "# %s | %.2f MiB/s | TTFB %dms\n", cc, r.SpeedMBs, r.TTFB.Milliseconds())
		} else {
			fmt.Fprintf(&b, "# %.2f MiB/s | TTFB %dms\n", r.SpeedMBs, r.TTFB.Milliseconds())
		}
		fmt.Fprintf(&b, "Server = %s\n", r.ServerTemplate)
		count++
		if top > 0 && count >= top {
			break
		}
	}
	return b.String()
}

// WriteMirrorlistAtomically backs up an existing mirrorlist safely (O_EXCL|O_NOFOLLOW, preserving mode)
// and atomically writes + fsyncs the replacement.
func WriteMirrorlistAtomically(path, content string, backup bool) (backupPath string, err error) {
	mode := os.FileMode(0o644)
	origUID, origGID := -1, -1
	if info, statErr := os.Lstat(path); statErr == nil {
		if info.Mode()&os.ModeSymlink != 0 {
			return "", fmt.Errorf("refusing to replace symlink %s", path)
		}
		mode = info.Mode().Perm()
		if st, ok := info.Sys().(*syscall.Stat_t); ok {
			origUID = int(st.Uid)
			origGID = int(st.Gid)
			if os.Geteuid() != 0 && origUID != os.Geteuid() {
				return "", fmt.Errorf("cannot preserve ownership (uid %d) on %s as non-root", origUID, path)
			}
		}
		if backup {
			orig, readErr := os.ReadFile(path)
			if readErr != nil {
				return "", fmt.Errorf("backup read %s: %w", path, readErr)
			}
			backupPath = fmt.Sprintf("%s.pacbolt-%s.bak", path, time.Now().Format("20060102-150405"))
			bf, bErr := os.OpenFile(backupPath, os.O_WRONLY|os.O_CREATE|os.O_EXCL|syscall.O_NOFOLLOW, mode)
			if bErr != nil {
				return "", fmt.Errorf("backup create %s: %w", backupPath, bErr)
			}
			if _, wErr := bf.Write(orig); wErr != nil {
				bf.Close()
				return "", fmt.Errorf("backup write %s: %w", backupPath, wErr)
			}
			if origUID >= 0 && os.Geteuid() == 0 {
				if cErr := bf.Chown(origUID, origGID); cErr != nil {
					bf.Close()
					return "", fmt.Errorf("backup chown %s: %w", backupPath, cErr)
				}
			}
			if sErr := bf.Sync(); sErr != nil {
				bf.Close()
				return "", fmt.Errorf("backup sync %s: %w", backupPath, sErr)
			}
			if cErr := bf.Close(); cErr != nil {
				return "", fmt.Errorf("backup close %s: %w", backupPath, cErr)
			}
		}
	} else if !os.IsNotExist(statErr) {
		return "", statErr
	}

	dir := filepath.Dir(path)
	tmp, err := os.CreateTemp(dir, ".mirrorlist.pacbolt-*")
	if err != nil {
		return backupPath, err
	}
	tmpName := tmp.Name()
	if _, err := tmp.WriteString(content); err != nil {
		tmp.Close()
		_ = os.Remove(tmpName)
		return backupPath, err
	}
	if err := tmp.Chmod(mode); err != nil {
		tmp.Close()
		_ = os.Remove(tmpName)
		return backupPath, err
	}
	if origUID >= 0 && os.Geteuid() == 0 {
		if err := tmp.Chown(origUID, origGID); err != nil {
			tmp.Close()
			_ = os.Remove(tmpName)
			return backupPath, fmt.Errorf("chown %s: %w", path, err)
		}
	}
	if err := tmp.Sync(); err != nil {
		tmp.Close()
		_ = os.Remove(tmpName)
		return backupPath, err
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpName)
		return backupPath, err
	}
	if err := os.Rename(tmpName, path); err != nil {
		_ = os.Remove(tmpName)
		return backupPath, err
	}
	if df, dErr := os.Open(dir); dErr == nil {
		sErr := df.Sync()
		_ = df.Close()
		if sErr != nil {
			return backupPath, fmt.Errorf("sync dir %s: %w", dir, sErr)
		}
	}
	return backupPath, nil
}

func noHTTPSDowngradeRedirect(req *http.Request, via []*http.Request) error {
	if len(via) >= 5 {
		return errors.New("stopped after 5 redirects")
	}
	if len(via) > 0 && strings.EqualFold(via[len(via)-1].URL.Scheme, "https") && !strings.EqualFold(req.URL.Scheme, "https") {
		return fmt.Errorf("refused HTTPS->%s redirect to %s", req.URL.Scheme, req.URL.Host)
	}
	return nil
}

func isHTMLContentType(ct string) bool {
	return strings.Contains(strings.ToLower(ct), "text/html")
}

func sanitizeCommentToken(s string) string {
	if s == "" || len(s) > 16 {
		return ""
	}
	for _, r := range s {
		if !((r >= 'A' && r <= 'Z') || (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '_' || r == '-') {
			return ""
		}
	}
	return s
}
