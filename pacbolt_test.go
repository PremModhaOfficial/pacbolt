package main

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"pacbolt/internal/aur"
	"pacbolt/internal/config"
	"pacbolt/internal/diagnose"
	"pacbolt/internal/downloader"
	"pacbolt/internal/mirrors"
	"pacbolt/internal/tune"
	"pacbolt/internal/update"
)

func TestParsePacmanLog(t *testing.T) {
	sample := strings.Join([]string{
		// No-op -Syu (should be skipped, not pollute stats)
		"[2026-12-22T09:00:00+0530] [PACMAN] Running 'pacman -Syu'",
		"[2026-12-22T09:00:00+0530] [PACMAN] synchronizing package lists",
		"[2026-12-22T09:00:02+0530] [PACMAN] starting full system upgrade",
		// Real upgrade with pre-hook not named "pre", plus trailing post-hook with scriptlet timestamps
		"[2026-12-22T10:08:43+0530] [PACMAN] Running 'pacman -Syu'",
		"[2026-12-22T10:08:43+0530] [PACMAN] synchronizing package lists",
		"[2026-12-22T10:09:13+0530] [PACMAN] starting full system upgrade",
		"[2026-12-22T10:10:13+0530] [ALPM] running '00-timeshift-autosnap.hook'...",
		"[2026-12-22T10:10:15+0530] [ALPM] transaction started",
		"[2026-12-22T10:10:25+0530] [ALPM] transaction completed",
		"[2026-12-22T10:10:25+0530] [ALPM] running '90-mkinitcpio-install.hook'...",
		"[2026-12-22T10:10:37+0530] [ALPM] running 'zz-snap-pac-post.hook'...",
		"[2026-12-22T10:10:40+0530] [ALPM-SCRIPTLET] ==> post snapshot 42 created",
		"[2026-12-22T10:30:00+0530] [PACMAN] Running 'pacman -Q'",
	}, "\n")

	sum, err := diagnose.ParsePacmanLog(strings.NewReader(sample))
	if err != nil {
		t.Fatalf("ParsePacmanLog error: %v", err)
	}
	if sum.TotalUpgrades != 1 {
		t.Fatalf("expected 1 real upgrade (no-op filtered), got %d", sum.TotalUpgrades)
	}
	ev := sum.RecentUpgrades[0]
	if ev.SyncDuration != 30*time.Second {
		t.Errorf("SyncDuration = %v, want 30s", ev.SyncDuration)
	}
	if ev.WaitDuration != 60*time.Second {
		t.Errorf("WaitDuration = %v, want 60s", ev.WaitDuration)
	}
	if ev.TxnDuration != 10*time.Second {
		t.Errorf("TxnDuration = %v, want 10s", ev.TxnDuration)
	}
	// 12s (mkinitcpio) + 3s (trailing zz-snap-pac-post scriptlet, NOT 19m23s idle time!)
	if ev.HooksDuration != 15*time.Second {
		t.Errorf("HooksDuration = %v, want 15s", ev.HooksDuration)
	}
	if !ev.Completed {
		t.Errorf("expected Completed=true")
	}
	if len(sum.SlowestHooks) == 0 || sum.SlowestHooks[0].Name != "90-mkinitcpio-install.hook" {
		t.Fatalf("expected slowest hook 90-mkinitcpio-install.hook, got %+v", sum.SlowestHooks)
	}
}

func TestConfigParsersEdgeCases(t *testing.T) {
	dir := t.TempDir()

	// Multiline makepkg.conf + drop-in override
	mkPath := filepath.Join(dir, "makepkg.conf")
	mkDropDir := mkPath + ".d"
	if err := os.MkdirAll(mkDropDir, 0o755); err != nil {
		t.Fatal(err)
	}
	mkBody := strings.Join([]string{
		`#MAKEFLAGS="-j2"`,
		`PKGEXT='.pkg.tar.zst' # default zstd`,
		`BUILDENV=(!distcc color`,
		`  !ccache check !sign) # inline comment`,
		`OPTIONS=(strip docs`,
		`  debug lto)`,
	}, "\n")
	if err := os.WriteFile(mkPath, []byte(mkBody), 0o644); err != nil {
		t.Fatal(err)
	}
	dropBody := "MAKEFLAGS=\"-j16\"\nOPTIONS+=(!debug)\nBUILDENV+=(ccache)\nPKGEXT='.pkg.tar'\n"
	if err := os.WriteFile(filepath.Join(mkDropDir, "99-pacbolt.conf"), []byte(dropBody), 0o644); err != nil {
		t.Fatal(err)
	}
	mk, err := config.ParseMakepkgConf(mkPath)
	if err != nil {
		t.Fatal(err)
	}
	if !mk.HasMakeflags || mk.Makeflags != "-j16" || mk.PkgExt != ".pkg.tar" || mk.DebugEnabled || !mk.LtoEnabled || !mk.CcacheEnabled {
		t.Fatalf("unexpected makepkg config: %+v", mk)
	}

	// pacman.conf with multiple CacheDirs, inline comment, and duplicate [core] section
	pcPath := filepath.Join(dir, "pacman.conf")
	pcBody := strings.Join([]string{
		"[options]",
		"ParallelDownloads = 8 # tuned",
		"CacheDir = /var/cache/pacman/pkg /mnt/lan-cache",
		"[core]",
		"Server = https://m1.example/$repo/os/$arch",
		"[core]",
		"Server = https://m2.example/$repo/os/$arch",
	}, "\n")
	if err := os.WriteFile(pcPath, []byte(pcBody), 0o644); err != nil {
		t.Fatal(err)
	}
	pc, err := config.ParsePacmanConf(pcPath)
	if err != nil {
		t.Fatal(err)
	}
	if pc.ParallelDownloads != 8 || len(pc.CacheDirs) != 2 || len(pc.Repos) != 1 || len(pc.Repos[0].Servers) != 2 {
		t.Fatalf("unexpected parsed pacman config: %+v", pc)
	}

	// reflector.conf with quotes, short flags, = syntax, and inline comment
	rfPath := filepath.Join(dir, "reflector.conf")
	rfBody := "-c 'United States,Germany' # comment\n--sort=rate\n-p https\n"
	if err := os.WriteFile(rfPath, []byte(rfBody), 0o644); err != nil {
		t.Fatal(err)
	}
	rf, err := config.ParseReflectorConf(rfPath)
	if err != nil {
		t.Fatal(err)
	}
	if rf.Country != "United States,Germany" || rf.Sort != "rate" || rf.Proto != "https" {
		t.Fatalf("unexpected reflector config: %+v", rf)
	}

	// mkinitcpio.conf multiline HOOKS
	mkiPath := filepath.Join(dir, "mkinitcpio.conf")
	mkiBody := "COMPRESSION=\"zstd\"\nHOOKS=(base systemd\n  autodetect filesystems)\n"
	if err := os.WriteFile(mkiPath, []byte(mkiBody), 0o644); err != nil {
		t.Fatal(err)
	}
	mki, err := config.ParseMkinitcpioConf(mkiPath, dir)
	if err != nil {
		t.Fatal(err)
	}
	if mki.Compression != "zstd" || len(mki.Hooks) != 4 {
		t.Fatalf("unexpected mkinitcpio config: %+v", mki)
	}
}

func TestTunePatchersSafetyAndUnifiedDiff(t *testing.T) {
	// Prose comment starting with # ParallelDownloads must NOT be clobbered,
	// and active ParallelDownloads = 5 below a commented line must be edited (no duplicate).
	raw := strings.Join([]string{
		"[options]",
		"# ParallelDownloads controls how many streams pacman opens",
		"#ParallelDownloads = 3",
		"ParallelDownloads = 5",
		"",
		"[core]",
		"Include = /etc/pacman.d/mirrorlist",
	}, "\n") + "\n"

	patched, summary, err := tune.PatchPacmanConf(raw, 12)
	if err != nil {
		t.Fatalf("PatchPacmanConf failed: %v", err)
	}
	if len(summary) != 1 || !strings.Contains(patched, "# ParallelDownloads controls") || !strings.Contains(patched, "\nParallelDownloads = 12\n") {
		t.Fatalf("unexpected pacman patch:\n%s", patched)
	}
	if strings.Count(patched, "\nParallelDownloads =") != 1 {
		t.Fatalf("expected single active ParallelDownloads directive:\n%s", patched)
	}
	if _, _, err := tune.PatchPacmanConf("[core]\nServer = https://x\n", 10); err == nil {
		t.Fatalf("expected error when [options] is missing")
	}

	// Reflector conf preserves comments and extra flags like --ipv4, quotes multi-word countries.
	rfRaw := "# Custom header\n--ipv4\n--age 12\n--latest 5\n--sort age\n"
	rfNext, _ := tune.PatchReflectorConf(rfRaw, "United States,Germany")
	for _, want := range []string{"# Custom header", "--ipv4", "--age 12", "--sort rate", "--country 'United States,Germany'"} {
		if !strings.Contains(rfNext, want) {
			t.Errorf("missing %q in patched reflector.conf:\n%s", want, rfNext)
		}
	}

	// Makepkg drop-in uses safe per-user BUILDDIR and bash-valid syntax.
	dropIn, mSum := tune.RenderMakepkgDropIn(16, true, true, true, true)
	for _, want := range []string{`MAKEFLAGS="-j16"`, `PKGEXT='.pkg.tar'`, `OPTIONS+=(!debug)`, `OPTIONS+=(!lto)`, `BUILDENV+=(ccache)`, `XDG_RUNTIME_DIR`} {
		if !strings.Contains(dropIn, want) {
			t.Errorf("missing %q in makepkg drop-in:\n%s", want, dropIn)
		}
	}
	if len(mSum) != 6 {
		t.Errorf("expected 6 drop-in summary items, got %d", len(mSum))
	}

	// UnifiedDiff detects reordered lines (unlike old multiset diff!).
	diff := tune.UnifiedDiff("a\nb\n", "b\na\n", 1)
	if diff == "" || !strings.Contains(diff, "@@") {
		t.Fatalf("expected real unified diff for reordered lines, got %q", diff)
	}

	// Apply preserves mode, creates backup, and refuses symlinks.
	dir := t.TempDir()
	target := filepath.Join(dir, "reflector.conf")
	if err := os.WriteFile(target, []byte(rfRaw), 0o640); err != nil {
		t.Fatal(err)
	}
	backups, err := tune.Apply([]tune.Change{{
		Path:    target,
		OldBody: rfRaw,
		NewBody: rfNext,
		Changed: true,
	}})
	if err != nil || len(backups) != 1 {
		t.Fatalf("tune.Apply failed: err=%v backups=%v", err, backups)
	}
	if info, err := os.Stat(target); err != nil || info.Mode().Perm() != 0o640 {
		t.Fatalf("expected preserved mode 0640, got err=%v mode=%v", err, info.Mode().Perm())
	}
	linkPath := filepath.Join(dir, "symlink.conf")
	if err := os.Symlink(target, linkPath); err != nil {
		t.Fatal(err)
	}
	if _, err := tune.Apply([]tune.Change{{Path: linkPath, OldBody: "a", NewBody: "b", Changed: true}}); err == nil {
		t.Fatalf("expected tune.Apply to refuse overwriting symlink")
	}
}

func TestMirrorsSecurityFilterAndTwoStageBenchmark(t *testing.T) {
	payload := make([]byte, 128<<10)
	for i := range payload {
		payload[i] = byte(i % 251)
	}

	fastSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/octet-stream")
		_, _ = w.Write(payload)
	}))
	defer fastSrv.Close()

	slowSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		time.Sleep(150 * time.Millisecond)
		w.Header().Set("Content-Type", "application/octet-stream")
		_, _ = w.Write(payload)
	}))
	defer slowSrv.Close()

	portalSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		_, _ = w.Write([]byte("<html>Captive Portal Login</html>"))
	}))
	defer portalSrv.Close()

	nowStr := time.Now().UTC().Format(time.RFC3339)
	all := []mirrors.Candidate{
		{URL: fastSrv.URL + "/", Protocol: "http", Active: true, CompletionPct: 1.0, CountryCode: "IN", LastSync: nowStr, Score: 5},
		{URL: slowSrv.URL + "/", Protocol: "http", Active: true, CompletionPct: 1.0, CountryCode: "DE", LastSync: nowStr, Score: 1},
		{URL: portalSrv.URL + "/", Protocol: "http", Active: true, CompletionPct: 1.0, CountryCode: "IN", LastSync: nowStr, Score: 2},
		// Injection attempt via newline in URL (must be dropped by Filter)
		{URL: "http://evil.example/\nSigLevel = Never", Protocol: "http", Active: true, CompletionPct: 1.0, CountryCode: "IN", LastSync: nowStr},
		// Scheme mismatch: claims https in JSON but URL is http
		{URL: "http://lie.example/", Protocol: "https", Active: true, CompletionPct: 1.0, CountryCode: "IN", LastSync: nowStr},
		// Empty LastSync must be dropped when MaxAgeHours > 0
		{URL: "http://never-synced.example/", Protocol: "http", Active: true, CompletionPct: 1.0, CountryCode: "IN", LastSync: ""},
	}

	opts := mirrors.DefaultOptions()
	opts.Protocol = "http"
	opts.Countries = []string{"IN", "DE"}
	opts.ProbeTimeout = 2 * time.Second
	filtered := mirrors.Filter(all, opts)
	if len(filtered) != 3 {
		t.Fatalf("expected 3 valid filtered mirrors, got %d: %+v", len(filtered), filtered)
	}

	// Stateful onProgress callback tested under `go test -race`!
	seenProgress := 0
	results := mirrors.Benchmark(context.Background(), filtered, opts, func(done, total int, r mirrors.Result) {
		seenProgress++
		if done != seenProgress {
			t.Errorf("out-of-order progress: done=%d seen=%d", done, seenProgress)
		}
	})
	if results[0].Err != nil || !strings.HasPrefix(results[0].ServerTemplate, fastSrv.URL) {
		t.Fatalf("expected fastSrv ranked #1, got %+v", results[0])
	}
	if results[len(results)-1].Err == nil {
		t.Fatalf("expected HTML captive portal mirror to be rejected")
	}

	// RenderMirrorlist sanitizes CountryCode newlines.
	results[0].Candidate.CountryCode = "IN\nSigLevel = Never"
	rendered := mirrors.RenderMirrorlist(results, 2)
	if strings.Contains(rendered, "SigLevel") {
		t.Fatalf("directive injection leaked into mirrorlist:\n%s", rendered)
	}

	// CandidatesFromServerURLs handles trailing slash after $arch.
	cands := mirrors.CandidatesFromServerURLs([]string{"https://m.example/arch/$repo/os/$arch/"})
	if len(cands) != 1 || cands[0].URL != "https://m.example/arch/" {
		t.Fatalf("trailing slash handling broken: %+v", cands)
	}
}

func TestDownloaderMirrorPoolCircuitBreakerResumeAndRace(t *testing.T) {
	pkgData := []byte(strings.Repeat("ARCHPKGDATA", 4096))
	sigData := []byte("MOCKSIG")
	var badHits, goodHits atomic.Int32

	// Mirror 1 always returns 503; after 2 failures across tasks it MUST enter cooldown!
	badMirror := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		badHits.Add(1)
		http.Error(w, "mirror busy", http.StatusServiceUnavailable)
	}))
	defer badMirror.Close()

	// Mirror 2 returns corrupt short body (HTML error page with 200 OK!) -> must be deleted, not resumed onto!
	corruptMirror := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte("<html>oops</html>"))
	}))
	defer corruptMirror.Close()

	goodMirror := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		goodHits.Add(1)
		if strings.HasSuffix(r.URL.Path, ".sig") {
			_, _ = w.Write(sigData)
			return
		}
		_, _ = w.Write(pkgData)
	}))
	defer goodMirror.Close()

	cacheDir := t.TempDir()
	extraCache := t.TempDir()
	// Put cached package in ExtraCacheDirs (simulating /var/cache/pacman/pkg).
	if err := os.WriteFile(filepath.Join(extraCache, "extra-cached-1.0-1-x86_64.pkg.tar.zst"), pkgData, 0o644); err != nil {
		t.Fatal(err)
	}
	// Pre-plant a partial file from an earlier interrupted run to verify BytesDone never goes negative on 200 OK.
	if err := os.WriteFile(filepath.Join(cacheDir, "pkg-0-1.0-1-x86_64.pkg.tar.zst.pacbolt.part"), pkgData[:1000], 0o644); err != nil {
		t.Fatal(err)
	}

	var tasks []downloader.Task
	for i := 0; i < 6; i++ {
		tasks = append(tasks, downloader.Task{
			Repo:         "extra",
			Arch:         "x86_64",
			PkgName:      fmt.Sprintf("pkg-%d", i),
			FileName:     fmt.Sprintf("pkg-%d-1.0-1-x86_64.pkg.tar.zst", i),
			ExpectedSize: int64(len(pkgData)),
			Mirrors: []string{
				badMirror.URL + "/$repo/os/$arch",
				corruptMirror.URL + "/$repo/os/$arch",
				goodMirror.URL + "/$repo/os/$arch",
			},
			DownloadSig: true,
		})
	}
	tasks = append(tasks, downloader.Task{
		Repo:         "extra",
		Arch:         "x86_64",
		PkgName:      "extra-cached",
		FileName:     "extra-cached-1.0-1-x86_64.pkg.tar.zst",
		ExpectedSize: int64(len(pkgData)),
		Mirrors:      []string{goodMirror.URL + "/$repo/os/$arch"},
	})
	// Traversal filename must be rejected cleanly.
	tasks = append(tasks, downloader.Task{
		Repo:     "extra",
		Arch:     "x86_64",
		PkgName:  "evil",
		FileName: "../escape.pkg.tar.zst",
		Mirrors:  []string{goodMirror.URL + "/$repo/os/$arch"},
	})

	// Stateful OnProgress closure to catch any data race under `go test -race`!
	var lastSeen time.Time
	res, err := downloader.Run(context.Background(), tasks, downloader.Options{
		CacheDir:       cacheDir,
		ExtraCacheDirs: []string{extraCache},
		Concurrency:    1, // serial workers make circuit-breaker trip deterministic
		StallTimeout:   2 * time.Second,
		OnProgress: func(p downloader.Progress) {
			if p.BytesDone < 0 {
				t.Errorf("BytesDone went negative: %d", p.BytesDone)
			}
			lastSeen = time.Now()
		},
	})
	_ = lastSeen
	if err != nil {
		t.Fatalf("downloader.Run failed: %v", err)
	}
	if res.Downloaded != 6 || res.Skipped != 1 || len(res.Failed) != 1 {
		t.Fatalf("unexpected batch result: downloaded=%d skipped=%d failed=%d", res.Downloaded, res.Skipped, len(res.Failed))
	}
	// Because mirrorPool is now keyed by host, badMirror trips cooldown after 2 failures
	// instead of failing on all 6 packages!
	if badHits.Load() > 2 {
		t.Errorf("expected badMirror circuit-breaker after 2 fails, got %d hits", badHits.Load())
	}
	// Verify every downloaded package has exact bytes (not corrupted by corruptMirror's HTML) and .sig!
	for i := 0; i < 6; i++ {
		p := filepath.Join(cacheDir, fmt.Sprintf("pkg-%d-1.0-1-x86_64.pkg.tar.zst", i))
		got, err := os.ReadFile(p)
		if err != nil || string(got) != string(pkgData) {
			t.Fatalf("pkg-%d content mismatch (err=%v, len=%d)", i, err, len(got))
		}
		gotSig, err := os.ReadFile(p + ".sig")
		if err != nil || string(gotSig) != string(sigData) {
			t.Fatalf("pkg-%d sig mismatch (err=%v, got=%q)", i, err, string(gotSig))
		}
	}
	// Mirror stats must be aggregated per mirror host (<= 3 hosts), NOT 6 rows!
	if len(res.Mirrors) > 3 {
		t.Fatalf("expected mirror stats aggregated per host (<=3), got %d: %+v", len(res.Mirrors), res.Mirrors)
	}
}

func TestParseUpgradePlanFileURLsAndSanitization(t *testing.T) {
	pc := config.PacmanConfig{
		Repos: []config.Repo{
			{Name: "core", Includes: []string{"/etc/pacman.d/mirrorlist"}},
			{Name: "whiteboard", Servers: []string{"https://install.dev.fast/repos/arch/$arch"}},
		},
	}
	defaultMirrors := []string{"https://m1.example/$repo/os/$arch"}
	out := strings.Join([]string{
		":: Some header",
		"core|linux|6.12.1-1|0|file:///var/cache/pacman/pkg/linux-6.12.1-1-x86_64.pkg.tar.zst",
		"whiteboard|wb-app|1.2.3-1|5000000|https://install.dev.fast/repos/arch/x86_64/wb-app-1.2.3-1-x86_64.pkg.tar.zst?sig=abc",
		"core|evil|1.0-1|10|https://m1.example/..",
	}, "\n")

	plan := update.ParseUpgradePlan(out, pc, defaultMirrors, "x86_64", 10, true)
	if plan.CachedCount != 1 {
		t.Fatalf("expected CachedCount=1 for file:// URL, got %d", plan.CachedCount)
	}
	if len(plan.Tasks) != 1 || plan.Tasks[0].FileName != "wb-app-1.2.3-1-x86_64.pkg.tar.zst" {
		t.Fatalf("unexpected tasks (query stripped, traversal dropped): %+v", plan.Tasks)
	}
}

func TestAURSecurityVercmpSyncAndSplitFilter(t *testing.T) {
	// 1. ValidatePkgName rejects traversal & flag injection
	for _, bad := range []string{"", "../.ssh", "-rf", ".hidden", "foo/bar", "a..b", "foo bar"} {
		if err := aur.ValidatePkgName(bad); err == nil {
			t.Errorf("ValidatePkgName(%q) should have failed", bad)
		}
	}
	for _, good := range []string{"paru-bin", "lib32-gcc-libs", "foo+bar_1.0@2"} {
		if err := aur.ValidatePkgName(good); err != nil {
			t.Errorf("ValidatePkgName(%q) unexpected err: %v", good, err)
		}
	}

	// 2. Pure-Go ALPM vercmp edge cases
	cases := []struct {
		a, b string
		want int
	}{
		{"1:1.0-1", "2.0-1", 1},
		{"1.10-1", "1.2-1", 1},
		{"1.0-10", "1.0-2", 1},
		{"1.0a-1", "1.0-1", -1},
		{"1.0.1-1", "1.0-1", 1},
		{"2.2.1-1", "2.2.1-1", 0},
	}
	for _, tc := range cases {
		if got := aur.CompareVersions(tc.a, tc.b); got != tc.want {
			t.Errorf("CompareVersions(%q, %q) = %d, want %d", tc.a, tc.b, got, tc.want)
		}
	}

	// 3. FindBinAlternatives must NOT suggest foo-bin when both foo and foo-bin are installed!
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"version":5,"type":"multiinfo","resultcount":1,"results":[{"Name":"paru-bin","PackageBase":"paru-bin","Version":"2.2.1-1","NumVotes":900}]}`))
	}))
	defer srv.Close()

	foreign := aur.ParseForeignList("foo 1.0-1\nfoo-bin 1.0-1\nparu 2.2.0-1\nparu-git 2.2.0-1\n")
	alts, err := aur.FindBinAlternatives(context.Background(), foreign, srv.URL)
	if err != nil {
		t.Fatal(err)
	}
	if len(alts) != 1 || alts[0].BinName != "paru-bin" {
		t.Fatalf("unexpected bin alts (should skip foo-bin and dedup paru/paru-git): %+v", alts)
	}

	// 4. GroupByLayers respects CheckDeps as well as Depends/MakeDepends
	layers := aur.GroupByLayers([]aur.OutdatedPkg{
		{Name: "app", PackageBase: "app", CheckDeps: []string{"testlib>=1.0"}},
		{Name: "testlib", PackageBase: "testlib"},
	})
	if len(layers) != 2 || layers[0][0].Name != "testlib" || layers[1][0].Name != "app" {
		t.Fatalf("expected CheckDeps layering [testlib] -> [app], got %+v", layers)
	}

	// 5. Split-package & -debug-tools filtering
	pkgDest := t.TempDir()
	for _, name := range []string{
		"foo-1.0-1-x86_64.pkg.tar",
		"foo-extra-1.0-1-x86_64.pkg.tar",
		"foo-debug-1.0-1-x86_64.pkg.tar",
		"foo-debug-tools-1.0-1-x86_64.pkg.tar",
	} {
		if err := os.WriteFile(filepath.Join(pkgDest, name), []byte("pkg"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	listOut := strings.Join([]string{
		filepath.Join(pkgDest, "foo-1.0-1-x86_64.pkg.tar"),
		filepath.Join(pkgDest, "foo-extra-1.0-1-x86_64.pkg.tar"),
		filepath.Join(pkgDest, "foo-debug-1.0-1-x86_64.pkg.tar"),
		filepath.Join(pkgDest, "foo-debug-tools-1.0-1-x86_64.pkg.tar"),
		"/tmp/outside-1.0-1-x86_64.pkg.tar",
	}, "\n")
	wanted := map[string]bool{"foo": true, "foo-debug-tools": true}
	kept := aur.FilterBuiltPackageFiles(listOut, pkgDest, wanted)
	if len(kept) != 2 {
		t.Fatalf("expected 2 wanted pkgs (foo + foo-debug-tools, excluding foo-extra, foo-debug, outside), got %v", kept)
	}

	// 6. SyncRepos handles dirty local PKGBUILD + upstream update via fetch+reset
	if _, err := exec.LookPath("git"); err == nil {
		remoteRoot := t.TempDir()
		bare := filepath.Join(remoteRoot, "demo.git")
		work := filepath.Join(remoteRoot, "work")
		cache := t.TempDir()
		runGit := func(dir string, args ...string) {
			t.Helper()
			full := append([]string{"-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"}, args...)
			cmd := exec.Command("git", full...)
			cmd.Dir = dir
			cmd.Env = append(os.Environ(),
				"GIT_AUTHOR_NAME=test", "GIT_AUTHOR_EMAIL=t@t",
				"GIT_COMMITTER_NAME=test", "GIT_COMMITTER_EMAIL=t@t",
			)
			if out, err := cmd.CombinedOutput(); err != nil {
				t.Fatalf("git %v failed: %v (%s)", args, err, string(out))
			}
		}
		runGit(remoteRoot, "init", "--bare", bare)
		runGit(remoteRoot, "clone", bare, work)
		_ = os.WriteFile(filepath.Join(work, "PKGBUILD"), []byte("pkgver=1.0\n"), 0o644)
		runGit(work, "add", "PKGBUILD")
		runGit(work, "commit", "-m", "v1")
		runGit(work, "push", "origin", "HEAD")

		pkgs := []aur.OutdatedPkg{{Name: "demo", PackageBase: "demo"}}
		sr1 := aur.SyncRepos(context.Background(), pkgs, cache, remoteRoot, 2)
		if len(sr1.Errors) != 0 || sr1.Paths["demo"] == "" {
			t.Fatalf("first SyncRepos failed: %+v", sr1)
		}
		// Dirty local PKGBUILD (simulating VCS pkgver() mutation) + push v2 upstream
		_ = os.WriteFile(filepath.Join(sr1.Paths["demo"], "PKGBUILD"), []byte("dirty\n"), 0o644)
		_ = os.WriteFile(filepath.Join(work, "PKGBUILD"), []byte("pkgver=2.0\n"), 0o644)
		runGit(work, "commit", "-am", "v2")
		runGit(work, "push", "origin", "HEAD")

		sr2 := aur.SyncRepos(context.Background(), pkgs, cache, remoteRoot, 2)
		if len(sr2.Errors) != 0 || sr2.PrevCommits["demo"] == "" {
			t.Fatalf("second SyncRepos on dirty repo failed: %+v", sr2)
		}
		gotPB, _ := os.ReadFile(filepath.Join(sr2.Paths["demo"], "PKGBUILD"))
		if strings.TrimSpace(string(gotPB)) != "pkgver=2.0" {
			t.Fatalf("expected hard-reset PKGBUILD to v2, got %q", string(gotPB))
		}
	}
}
