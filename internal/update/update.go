package update

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"pacbolt/internal/aur"
	"pacbolt/internal/config"
	"pacbolt/internal/downloader"
)

// Options controls unified pacman + AUR `pacbolt update`.
type Options struct {
	Sync         bool
	DryRun       bool
	NoInstall    bool
	PacmanOnly   bool
	AUROnly      bool
	AURHelper    bool // delegate AUR to paru/yay instead of pacbolt's native builder
	NoConfirmAUR bool // explicit opt-in to skip interactive PKGBUILD/diff review
	CheckVCS     bool // include -git/-vcs packages in AUR updates
	DownloadSig  bool
	Concurrency  int
	AURJobs      int
	MaxMirrors   int
	CacheDir     string
	StallSec     int
}

// Plan holds parsed results of `pacman -Sup`.
type Plan struct {
	Tasks       []downloader.Task
	CachedCount int // packages already satisfied via file:// URLs in pacman cache
	Dropped     int // non-header package lines that failed safe parsing
}

// ParseUpgradePlan parses `pacman -Sup --print-format '%r|%n|%v|%s|%l'` output,
// tracking remote downloads, already-cached `file://` packages, and any dropped/malformed lines.
func ParseUpgradePlan(output string, pc config.PacmanConfig, defaultMirrors []string, arch string, maxMirrors int, downloadSig bool) Plan {
	parsedInc := map[string][]string{}
	loadInclude := func(pattern string) []string {
		matches, err := filepath.Glob(pattern)
		if err != nil || len(matches) == 0 {
			matches = []string{pattern}
		}
		sort.Strings(matches)
		var out []string
		for _, m := range matches {
			clean := filepath.Clean(m)
			if clean == "/etc/pacman.d/mirrorlist" {
				out = append(out, defaultMirrors...)
				continue
			}
			if cached, ok := parsedInc[clean]; ok {
				out = append(out, cached...)
				continue
			}
			if ml, err := config.ParseMirrorlist(clean); err == nil {
				parsedInc[clean] = ml.Servers
				out = append(out, ml.Servers...)
			} else {
				parsedInc[clean] = nil
			}
		}
		return out
	}

	repoMirrors := map[string][]string{}
	for _, r := range pc.Repos {
		list := append([]string{}, r.Servers...)
		for _, inc := range r.Includes {
			list = append(list, loadInclude(inc)...)
		}
		if maxMirrors > 0 && len(list) > maxMirrors {
			list = list[:maxMirrors]
		}
		repoMirrors[r.Name] = list
	}

	var plan Plan
	scanner := bufio.NewScanner(strings.NewReader(output))
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" || strings.HasPrefix(line, "::") || strings.HasPrefix(line, "warning:") {
			continue
		}
		parts := strings.SplitN(line, "|", 5)
		if len(parts) == 5 {
			repo := strings.TrimSpace(parts[0])
			name := strings.TrimSpace(parts[1])
			size, sErr := strconv.ParseInt(strings.TrimSpace(parts[3]), 10, 64)
			primary := strings.TrimSpace(parts[4])
			if strings.HasPrefix(primary, "file://") {
				plan.CachedCount++
				continue
			}
			if sErr != nil || size < 0 {
				plan.Dropped++
				continue
			}
			fname, ok := extractSafeURLFileName(primary)
			if !ok {
				plan.Dropped++
				continue
			}
			plan.Tasks = append(plan.Tasks, downloader.Task{
				Repo:         repo,
				Arch:         arch,
				PkgName:      name,
				FileName:     fname,
				ExpectedSize: size,
				PrimaryURL:   primary,
				Mirrors:      repoMirrors[repo],
				DownloadSig:  downloadSig,
			})
			continue
		}
		if strings.HasPrefix(line, "file://") {
			plan.CachedCount++
			continue
		}
		if fname, ok := extractSafeURLFileName(line); ok {
			plan.Tasks = append(plan.Tasks, downloader.Task{
				Arch:        arch,
				FileName:    fname,
				PrimaryURL:  line,
				DownloadSig: downloadSig,
			})
			continue
		}
		plan.Dropped++
	}
	return plan
}

// ParseUpgradeList is a convenience wrapper returning only remote download tasks.
func ParseUpgradeList(output string, pc config.PacmanConfig, defaultMirrors []string, arch string, maxMirrors int, downloadSig bool) []downloader.Task {
	return ParseUpgradePlan(output, pc, defaultMirrors, arch, maxMirrors, downloadSig).Tasks
}

func extractSafeURLFileName(raw string) (string, bool) {
	u, err := url.Parse(raw)
	if err != nil {
		return "", false
	}
	scheme := strings.ToLower(u.Scheme)
	if scheme != "http" && scheme != "https" {
		return "", false
	}
	if u.Host == "" {
		return "", false
	}
	fname := path.Base(u.Path)
	if err := downloader.ValidateFileName(fname); err != nil {
		return "", false
	}
	return fname, true
}

type aurPrefetch struct {
	outdated []aur.OutdatedPkg
	foreign  int
	synced   *aur.SyncResult
	err      error
}

// Run executes a unified fast upgrade across official pacman repos AND AUR.
// To prevent Arch Linux partial-upgrade hazards, planning & prefetching use an isolated
// temporary DB (checkupdates pattern with preserved .db/.db.sig mtimes) without mutating
// live /var/lib/pacman/sync; installation ALWAYS runs atomic `sudo pacman -Syu --needed`.
func Run(ctx context.Context, opts Options) error {
	if opts.PacmanOnly && opts.AUROnly {
		return errors.New("--pacman-only and --aur-only are mutually exclusive")
	}
	if opts.AURHelper && (opts.DryRun || opts.NoInstall) {
		return errors.New("--aur-helper cannot be combined with --dry-run or --no-install")
	}
	if opts.Concurrency <= 0 {
		opts.Concurrency = 12
	}
	if opts.AURJobs <= 0 {
		opts.AURJobs = 4
	}
	if opts.MaxMirrors <= 0 {
		opts.MaxMirrors = 10
	}
	if opts.StallSec <= 0 {
		opts.StallSec = 8
	}

	runAUR := !opts.PacmanOnly
	if (opts.AUROnly || runAUR) && os.Geteuid() == 0 && !opts.DryRun {
		return errors.New("do not run pacbolt update (with AUR) as root; use a normal user (pacbolt invokes sudo only for pacman) or pass --pacman-only")
	}

	if opts.AUROnly {
		return runAURPhase(ctx, opts, nil)
	}

	pc, err := config.ParsePacmanConf("/etc/pacman.conf")
	if err != nil {
		return fmt.Errorf("read /etc/pacman.conf: %w", err)
	}
	ml, _ := config.ParseMirrorlist("/etc/pacman.d/mirrorlist")

	// Start AUR RPC check + parallel shallow PKGBUILD clone immediately in background
	// with a bounded timeout so it never hangs indefinitely after pacman finishes.
	aurCtx, cancelAUR := context.WithTimeout(ctx, 3*time.Minute)
	var (
		aurWG sync.WaitGroup
		ap    aurPrefetch
	)
	defer func() {
		cancelAUR()
		aurWG.Wait()
	}()

	if runAUR && !opts.AURHelper {
		aurCacheDir, _, cacheErr := aur.DefaultCacheDirs()
		if cacheErr != nil {
			ap.err = fmt.Errorf("resolve AUR cache dir: %w", cacheErr)
		} else {
			aurWG.Add(1)
			go func() {
				defer aurWG.Done()
				foreign, fErr := aur.ListForeign(aurCtx)
				if fErr != nil {
					ap.err = fErr
					return
				}
				ap.foreign = len(foreign)
				if len(foreign) == 0 {
					return
				}
				outdated, _, cErr := aur.CheckOutdatedWithVCS(aurCtx, foreign, "", opts.CheckVCS)
				if cErr != nil {
					ap.err = cErr
					return
				}
				ap.outdated = outdated
				if len(outdated) > 0 && !opts.DryRun {
					sr := aur.SyncRepos(aurCtx, outdated, aurCacheDir, "", opts.AURJobs)
					ap.synced = &sr
				}
			}()
		}
	}

	// Safe isolated DB planning (never mutates /var/lib/pacman/sync!).
	dbPath := ""
	isolatedSynced := false
	if opts.Sync {
		tmpDB, cleanup, dbErr := createIsolatedSyncDB(ctx)
		if dbErr == nil {
			defer cleanup()
			dbPath = tmpDB
			isolatedSynced = true
		} else {
			if opts.DryRun || opts.NoInstall {
				return fmt.Errorf("isolated DB sync failed (refusing stale plan): %w", dbErr)
			}
			fmt.Printf("==> [pacman] Isolated DB sync unavailable (%v); will run atomic pacman -Syu directly\n", dbErr)
		}
	}

	if opts.Sync && !isolatedSynced {
		// Isolated planning failed during an install run: execute atomic `sudo pacman -Syu` directly
		// rather than planning from a stale DB and risking skipping upgrades.
		if err := runPacmanInstall(ctx, pc, "", false); err != nil {
			return err
		}
	} else {
		fmt.Println("==> [pacman] Computing upgrade plan...")
		planArgs := []string{"-Sup", "--print-format", "%r|%n|%v|%s|%l"}
		if dbPath != "" {
			planArgs = append(planArgs, "--dbpath", dbPath)
		}
		planCmd := exec.CommandContext(ctx, "pacman", planArgs...)
		var stdout, stderr bytes.Buffer
		planCmd.Stdout = &stdout
		planCmd.Stderr = &stderr
		if err := planCmd.Run(); err != nil {
			msg := strings.TrimSpace(stderr.String())
			if msg != "" {
				return fmt.Errorf("pacman -Sup failed: %s", msg)
			}
			return fmt.Errorf("pacman -Sup failed: %w", err)
		}

		arch := detectArch()
		plan := ParseUpgradePlan(stdout.String(), pc, ml.Servers, arch, opts.MaxMirrors, opts.DownloadSig)
		if plan.Dropped > 0 {
			return fmt.Errorf("pacman -Sup produced %d unparseable/unsafe upgrade line(s); refusing incomplete plan", plan.Dropped)
		}
		hasOfficialUpgrades := len(plan.Tasks) > 0 || plan.CachedCount > 0

		if !hasOfficialUpgrades {
			if !opts.Sync && !opts.DryRun && !opts.NoInstall {
				fmt.Println("==> [pacman] Local DB shows no pending upgrades; running atomic pacman -Syu to verify live repos...")
				if err := runPacmanInstall(ctx, pc, "", false); err != nil {
					return err
				}
			} else {
				fmt.Println("==> [pacman] Official repo packages are up to date.")
			}
		} else if len(plan.Tasks) == 0 && plan.CachedCount > 0 {
			fmt.Printf("==> [pacman] %d official package(s) already cached; skipping download.\n", plan.CachedCount)
			if !opts.DryRun && !opts.NoInstall {
				if err := runPacmanInstall(ctx, pc, "", false); err != nil {
					return err
				}
			}
		} else {
			var totalSize int64
			for _, t := range plan.Tasks {
				totalSize += t.ExpectedSize
			}
			fmt.Printf("==> [pacman] %d package(s) to fetch (%.1f MiB total, %d already cached) across up to %d mirrors (concurrency=%d)\n",
				len(plan.Tasks), float64(totalSize)/(1024*1024), plan.CachedCount, opts.MaxMirrors, opts.Concurrency)

			if opts.DryRun {
				for _, t := range plan.Tasks {
					fmt.Printf("  [%s] %s (%.2f MiB, %d mirrors)\n", t.Repo, t.FileName, float64(t.ExpectedSize)/(1024*1024), len(t.Mirrors))
				}
			} else {
				cacheDir, usingCustomCache, err := resolvePkgCacheDir(opts.CacheDir, pc)
				if err != nil {
					return err
				}

				var extraCaches []string
				if usingCustomCache {
					extraCaches = pc.CacheDirs
				}

				fmt.Printf("==> [pacman] Downloading into %s\n", cacheDir)
				var printMu sync.Mutex
				lastPrint := time.Time{}
				dlRes, err := downloader.Run(ctx, plan.Tasks, downloader.Options{
					CacheDir:       cacheDir,
					ExtraCacheDirs: extraCaches,
					Concurrency:    opts.Concurrency,
					StallTimeout:   time.Duration(opts.StallSec) * time.Second,
					OnProgress: func(p downloader.Progress) {
						printMu.Lock()
						defer printMu.Unlock()
						now := time.Now()
						if p.DonePackages < p.TotalPackages && now.Sub(lastPrint) < 250*time.Millisecond {
							return
						}
						lastPrint = now
						pct := 0.0
						if p.BytesTotal > 0 {
							pct = float64(p.BytesDone) / float64(p.BytesTotal) * 100
							if pct > 100 {
								pct = 100
							}
						}
						fmt.Printf("\r    [%d/%d pkgs] %5.1f%% | %.1f/%.1f MiB | %.2f MiB/s | cached=%d fail=%d   ",
							p.DonePackages, p.TotalPackages, pct,
							float64(p.BytesDone)/(1024*1024), float64(p.BytesTotal)/(1024*1024),
							p.SpeedMBs, p.SkippedCached, p.Failed)
					},
				})
				fmt.Println()
				if err != nil {
					return err
				}

				fmt.Printf("==> [pacman] Done in %s: %d downloaded, %d cached, %d failed (%.1f MiB)\n",
					dlRes.Elapsed.Round(100*time.Millisecond), dlRes.Downloaded, dlRes.Skipped, len(dlRes.Failed),
					float64(dlRes.Bytes)/(1024*1024))

				if len(dlRes.Mirrors) > 0 {
					fmt.Println("==> [pacman] Mirror performance:")
					limit := len(dlRes.Mirrors)
					if limit > 5 {
						limit = 5
					}
					for _, m := range dlRes.Mirrors[:limit] {
						state := ""
						if m.Cooldown {
							state = " [cooldown]"
						}
						fmt.Printf("    %-42s %d ok / %d fail | %.2f MiB/s%s\n",
							shortHost(m.URL), m.Downloads, m.Failures, m.EWMASpeed/(1024*1024), state)
					}
				}

				if len(dlRes.Failed) > 0 {
					fmt.Printf("==> [pacman] %d package(s) failed via pacbolt; pacman will fetch remaining files directly:\n", len(dlRes.Failed))
					for _, fe := range dlRes.Failed {
						fmt.Printf("    - %s: %v\n", fe.Task.FileName, fe.Err)
					}
				}

				if !opts.NoInstall {
					if err := runPacmanInstall(ctx, pc, cacheDir, usingCustomCache); err != nil {
						return err
					}
				} else {
					fmt.Printf("==> [pacman] Prefetch complete (--no-install). Live sync DB untouched; packages ready in %s\n", cacheDir)
				}
			}
		}
	}

	if !runAUR {
		return nil
	}
	if opts.AURHelper {
		return runAURHelper(ctx)
	}

	aurWG.Wait()
	if ap.err != nil {
		return fmt.Errorf("AUR check failed: %w", ap.err)
	}
	if opts.DryRun {
		fmt.Printf("==> [AUR] Checked %d foreign packages: %d outdated\n", ap.foreign, len(ap.outdated))
		for _, p := range ap.outdated {
			tag := "src"
			if p.IsBin {
				tag = "bin"
			} else if p.IsVCS {
				tag = "vcs"
			}
			fmt.Printf("  %-28s %-18s -> %-18s [%s]\n", p.Name, p.InstalledVersion, p.AURVersion, tag)
		}
		return nil
	}
	if len(ap.outdated) == 0 {
		fmt.Printf("==> [AUR] All %d foreign packages are up to date.\n", ap.foreign)
		return nil
	}
	return runAURPhase(ctx, opts, &ap)
}

// createIsolatedSyncDB mirrors Arch's `checkupdates` mechanism: creates a private 0700 temp DBPath
// with `/var/lib/pacman/local` symlinked and copies `/var/lib/pacman/sync/*.db` + `*.db.sig`
// preserving exact source mtimes (so `If-Modified-Since` works accurately and mirrors never return
// false 304 Not Modified on stale copies!).
func createIsolatedSyncDB(ctx context.Context) (string, func(), error) {
	if _, err := exec.LookPath("fakeroot"); err != nil {
		return "", nil, errors.New("fakeroot not found")
	}
	tmpDir, err := os.MkdirTemp("", "pacbolt-db-*")
	if err != nil {
		return "", nil, err
	}
	cleanup := func() { _ = os.RemoveAll(tmpDir) }
	if err := os.Chmod(tmpDir, 0o700); err != nil {
		cleanup()
		return "", nil, err
	}
	if err := os.Symlink("/var/lib/pacman/local", filepath.Join(tmpDir, "local")); err != nil {
		cleanup()
		return "", nil, err
	}
	syncDir := filepath.Join(tmpDir, "sync")
	if err := os.MkdirAll(syncDir, 0o700); err != nil {
		cleanup()
		return "", nil, err
	}

	entries, err := os.ReadDir("/var/lib/pacman/sync")
	if err != nil {
		cleanup()
		return "", nil, fmt.Errorf("read /var/lib/pacman/sync: %w", err)
	}
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		name := e.Name()
		if strings.HasSuffix(name, ".db") || strings.HasSuffix(name, ".db.sig") {
			if cErr := CopyFilePreserveMtime(filepath.Join("/var/lib/pacman/sync", name), filepath.Join(syncDir, name)); cErr != nil {
				cleanup()
				return "", nil, fmt.Errorf("seed %s: %w", name, cErr)
			}
		}
	}

	fmt.Println("==> [pacman] Syncing isolated database (safe checkupdates mode)...")
	// pacman 7+ enables Landlock + DownloadUser=alpm sandboxing under fakeroot (euid==0),
	// which fails with EPERM for non-root users; pass --disable-sandbox (fallback for pacman < 7).
	runSync := func(disableSandbox bool) (string, error) {
		args := []string{"--", "pacman", "-Sy"}
		if disableSandbox {
			args = append(args, "--disable-sandbox")
		}
		args = append(args, "--dbpath", tmpDir, "--logfile", "/dev/null")
		cmd := exec.CommandContext(ctx, "fakeroot", args...)
		var stderr bytes.Buffer
		cmd.Stderr = &stderr
		err := cmd.Run()
		return stderr.String(), err
	}
	errOut, err := runSync(true)
	if err != nil && strings.Contains(errOut, "unrecognized option '--disable-sandbox'") {
		errOut, err = runSync(false)
	}
	if err != nil {
		cleanup()
		msg := strings.TrimSpace(errOut)
		if msg != "" {
			return "", nil, fmt.Errorf("isolated sync failed: %s", msg)
		}
		return "", nil, err
	}
	// pacman emits transient per-mirror `error: failed retrieving file '...' from <host>`
	// lines during normal failover even when a subsequent mirror succeeds and exits 0,
	// whereas fatal DB/GPG errors (e.g. `missing required signature`, `failed to synchronize`)
	// must fail closed.
	if fatalErr := fatalSyncStderr(errOut); fatalErr != "" {
		cleanup()
		return "", nil, fmt.Errorf("isolated sync reported errors: %s", fatalErr)
	}
	return tmpDir, cleanup, nil
}

// fatalSyncStderr returns the first non-failover `error:` line from `pacman -Sy` stderr,
// ignoring transient per-mirror retrieval errors that recovered on a later mirror.
func fatalSyncStderr(stderr string) string {
	for _, raw := range strings.Split(stderr, "\n") {
		line := strings.TrimSpace(raw)
		lower := strings.ToLower(line)
		if !strings.Contains(lower, "error:") {
			continue
		}
		if strings.Contains(lower, "error: failed retrieving file ") {
			continue
		}
		return line
	}
	return ""
}

// CopyFilePreserveMtime copies src to dst with mode 0600 and preserves the exact ModTime
// so pacman's HTTP `If-Modified-Since` check stays accurate.
func CopyFilePreserveMtime(src, dst string) error {
	in, err := os.Open(src)
	if err != nil {
		return err
	}
	defer in.Close()
	info, err := in.Stat()
	if err != nil {
		return err
	}
	out, err := os.OpenFile(dst, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o600)
	if err != nil {
		return err
	}
	if _, err := io.Copy(out, in); err != nil {
		out.Close()
		return err
	}
	if err := out.Close(); err != nil {
		return err
	}
	mtime := info.ModTime()
	return os.Chtimes(dst, mtime, mtime)
}

func resolvePkgCacheDir(override string, pc config.PacmanConfig) (cacheDir string, usingCustomCache bool, err error) {
	if override != "" {
		clean := filepath.Clean(override)
		return clean, clean != filepath.Clean(pc.CacheDir), nil
	}
	if os.Geteuid() == 0 && isDirWritable(pc.CacheDir) {
		return pc.CacheDir, false, nil
	}
	base, err := os.UserCacheDir()
	if err != nil {
		return "", false, fmt.Errorf("resolve user cache dir: %w", err)
	}
	if strings.TrimSpace(base) == "" {
		return "", false, errors.New("resolved empty user cache dir")
	}
	return filepath.Join(base, "pacbolt", "pkg"), true, nil
}

// runPacmanInstall ALWAYS invokes atomic `-Syu --needed` (never `-Su`) to uphold Invariant 1.
func runPacmanInstall(ctx context.Context, pc config.PacmanConfig, stagingCache string, usingCustomCache bool) error {
	if ctx.Err() != nil {
		return ctx.Err()
	}
	fmt.Println("==> [pacman] Handing off to pacman for atomic GPG verification and installation...")
	args := []string{"-Syu", "--needed"}
	if usingCustomCache && stagingCache != "" {
		for _, d := range pc.CacheDirs {
			args = append(args, "--cachedir", d)
		}
		args = append(args, "--cachedir", stagingCache)
	}
	var cmd *exec.Cmd
	if os.Geteuid() == 0 {
		cmd = exec.CommandContext(ctx, "pacman", args...)
	} else {
		cmd = exec.CommandContext(ctx, "sudo", append([]string{"pacman"}, args...)...)
	}
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	// Forward SIGINT cleanly so pacman releases db.lck instead of SIGKILLing sudo.
	cmd.Cancel = func() error {
		if cmd.Process != nil {
			return cmd.Process.Signal(os.Interrupt)
		}
		return nil
	}
	cmd.WaitDelay = 10 * time.Second
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("pacman install failed: %w", err)
	}
	return nil
}

func runAURPhase(ctx context.Context, opts Options, prefetched *aurPrefetch) error {
	if opts.AURHelper {
		return runAURHelper(ctx)
	}
	buildOpts := aur.BuildOptions{
		Concurrency:  opts.AURJobs,
		DryRun:       opts.DryRun,
		NoInstall:    opts.NoInstall,
		NoConfirmAUR: opts.NoConfirmAUR,
		CheckVCS:     opts.CheckVCS,
	}
	if prefetched != nil {
		buildOpts.HasPrechecked = true
		buildOpts.PrecheckedOutdated = prefetched.outdated
		buildOpts.PreSynced = prefetched.synced
	}

	res, err := aur.Run(ctx, buildOpts)
	if err != nil {
		return err
	}
	if len(res.Failed) > 0 {
		fmt.Printf("==> [AUR] %d failure(s):\n", len(res.Failed))
		for _, f := range res.Failed {
			fmt.Printf("    - %s: %v\n", f.Name, f.Err)
		}
		return fmt.Errorf("%d AUR package(s) failed", len(res.Failed))
	}
	if len(res.Outdated) > 0 && !opts.DryRun {
		fmt.Printf("==> [AUR] Finished in %s (%d built)\n",
			res.Elapsed.Round(100*time.Millisecond), len(res.BuiltPkgs))
	}
	return nil
}

func runAURHelper(ctx context.Context) error {
	if _, err := exec.LookPath("sudo"); err == nil {
		_ = exec.CommandContext(ctx, "sudo", "-k").Run()
	}
	for _, helper := range []string{"paru", "yay"} {
		if p, err := exec.LookPath(helper); err == nil {
			fmt.Printf("==> [AUR] Running upgrade with %s...\n", helper)
			cmd := exec.CommandContext(ctx, p, "-Sua")
			cmd.Stdin = os.Stdin
			cmd.Stdout = os.Stdout
			cmd.Stderr = os.Stderr
			cmd.Cancel = func() error {
				if cmd.Process != nil {
					return cmd.Process.Signal(os.Interrupt)
				}
				return nil
			}
			cmd.WaitDelay = 10 * time.Second
			return cmd.Run()
		}
	}
	return errors.New("no AUR helper (paru/yay) found in PATH")
}

func detectArch() string {
	var uts syscall.Utsname
	if err := syscall.Uname(&uts); err == nil {
		var buf [65]byte
		n := 0
		for _, b := range uts.Machine {
			if b == 0 {
				break
			}
			buf[n] = byte(b)
			n++
		}
		if n > 0 {
			return string(buf[:n])
		}
	}
	if runtime.GOARCH == "arm64" {
		return "aarch64"
	}
	return "x86_64"
}

func isDirWritable(dir string) bool {
	tmp, err := os.CreateTemp(dir, ".pacbolt-writecheck-*")
	if err != nil {
		return false
	}
	name := tmp.Name()
	tmp.Close()
	_ = os.Remove(name)
	return true
}

func shortHost(raw string) string {
	s := strings.TrimPrefix(raw, "https://")
	s = strings.TrimPrefix(s, "http://")
	if idx := strings.IndexByte(s, '/'); idx >= 0 {
		s = s[:idx]
	}
	return s
}
