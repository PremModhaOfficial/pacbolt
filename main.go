package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io/fs"
	"os"
	"os/signal"
	"runtime"
	"strings"
	"syscall"
	"time"

	"pacbolt/internal/aur"
	"pacbolt/internal/config"
	"pacbolt/internal/diagnose"
	"pacbolt/internal/mirrors"
	"pacbolt/internal/tune"
	"pacbolt/internal/update"
)

const version = "0.4.0"

func main() {
	if len(os.Args) < 2 {
		printUsage()
		os.Exit(1)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	// Restore default signal termination immediately on first signal so a second Ctrl-C exits promptly.
	go func() {
		<-ctx.Done()
		stop()
	}()
	defer stop()

	var err error
	switch os.Args[1] {
	case "diagnose", "diag":
		err = cmdDiagnose(ctx)
	case "mirrors", "mirror":
		err = cmdMirrors(ctx, os.Args[2:])
	case "update", "up":
		err = cmdUpdate(ctx, os.Args[2:])
	case "aur":
		err = cmdAUR(ctx, os.Args[2:])
	case "tune":
		err = cmdTune(os.Args[2:])
	case "version", "-v", "--version":
		fmt.Printf("pacbolt %s\n", version)
	case "help", "-h", "--help":
		printUsage()
	default:
		fmt.Fprintf(os.Stderr, "unknown command: %s\n\n", os.Args[1])
		printUsage()
		os.Exit(1)
	}

	if err != nil {
		if errors.Is(err, flag.ErrHelp) {
			os.Exit(0)
		}
		fmt.Fprintf(os.Stderr, "error: %v\n", err)
		os.Exit(1)
	}
}

func printUsage() {
	fmt.Println(`pacbolt - Fast Arch Linux unified pacman + AUR updater, mirror benchmarker & tuner

Usage:
  pacbolt diagnose             Analyze pacman.log, mirrors, AUR, makepkg.conf & hooks
  pacbolt mirrors [flags]      2-stage TTFB + throughput mirror benchmarker
  pacbolt update  [flags]      Safe isolated-DB multi-mirror pacman + parallel AUR upgrade
  pacbolt aur     [flags]      Standalone fast AUR updater & -bin alternative finder
  pacbolt tune    [flags]      Preview or apply safe speed optimizations (pacman/makepkg.conf.d/reflector)
  pacbolt version              Show version`)
}

func cmdDiagnose(ctx context.Context) error {
	rep, err := diagnose.Run(ctx)
	if err != nil {
		return err
	}
	fmt.Print(diagnose.Format(rep))
	return nil
}

func cmdMirrors(ctx context.Context, args []string) error {
	fsFlag := flag.NewFlagSet("mirrors", flag.ContinueOnError)
	countries := fsFlag.String("country", "", "Comma-separated country codes/names (e.g. IN,SG,JP)")
	protocol := fsFlag.String("protocol", "https", "Protocol filter: https, http, or any")
	maxAge := fsFlag.Float64("max-age", 12, "Max mirror sync age in hours")
	maxCand := fsFlag.Int("candidates", 120, "Max geographically diverse candidates for Stage-1 TTFB screen")
	concurrency := fsFlag.Int("j", 30, "Stage-1 TTFB probe concurrency (Stage-2 throughput uses 3 workers to avoid contention)")
	timeoutSec := fsFlag.Int("timeout", 4, "Per-mirror probe timeout in seconds")
	top := fsFlag.Int("top", 15, "Number of fastest mirrors to keep (must be >= 1)")
	currentOnly := fsFlag.Bool("current-only", false, "Benchmark only mirrors currently in /etc/pacman.d/mirrorlist")
	output := fsFlag.String("output", "", "Write generated mirrorlist to this path")
	apply := fsFlag.Bool("apply", false, "Atomically write to /etc/pacman.d/mirrorlist with backup")
	if err := fsFlag.Parse(args); err != nil {
		return err
	}
	if *top < 1 {
		return fmt.Errorf("--top must be >= 1 (got %d)", *top)
	}

	opts := mirrors.DefaultOptions()
	if *countries != "" {
		opts.Countries = strings.Split(*countries, ",")
	}
	opts.Protocol = *protocol
	opts.MaxAgeHours = *maxAge
	opts.MaxCandidates = *maxCand
	opts.Concurrency = *concurrency
	opts.ProbeTimeout = time.Duration(*timeoutSec) * time.Second
	opts.Top = *top

	var candidates []mirrors.Candidate
	if *currentOnly {
		ml, err := config.ParseMirrorlist("/etc/pacman.d/mirrorlist")
		if err != nil {
			return err
		}
		candidates = mirrors.CandidatesFromServerURLs(ml.Servers)
		fmt.Printf("==> Benchmarking %d mirrors from /etc/pacman.d/mirrorlist...\n", len(candidates))
	} else {
		fmt.Println("==> Fetching official Arch Linux mirror status...")
		all, err := mirrors.FetchCandidates(ctx, opts.StatusEndpoint)
		if err != nil {
			return err
		}
		candidates = mirrors.Filter(all, opts)
		fmt.Printf("==> 2-stage benchmark across %d synced mirrors (protocol=%s)...\n",
			len(candidates), opts.Protocol)
	}
	if len(candidates) == 0 {
		return fmt.Errorf("no matching mirrors found (try loosening --country or --max-age)")
	}

	results := mirrors.Benchmark(ctx, candidates, opts, func(done, total int, r mirrors.Result) {
		fmt.Printf("\r    Throughput tested %d/%d finalists...", done, total)
	})
	fmt.Println()
	if ctx.Err() != nil {
		return fmt.Errorf("mirror benchmark cancelled; mirrorlist not modified: %w", ctx.Err())
	}

	fmt.Println("\nRank  Speed       TTFB     CC   URL")
	fmt.Println("----  ----------  -------  ---  ------------------------------------------------")
	okCount := 0
	for _, r := range results {
		if r.Err != nil {
			continue
		}
		okCount++
		cc := r.Candidate.CountryCode
		if cc == "" {
			cc = "--"
		}
		fmt.Printf("%-4d  %6.2f MiB/s %5dms  %-3s  %s\n",
			okCount, r.SpeedMBs, r.TTFB.Milliseconds(), cc, r.ServerTemplate)
		if okCount >= opts.Top {
			break
		}
	}

	failCount := 0
	for _, r := range results {
		if r.Err != nil {
			failCount++
		}
	}
	fmt.Printf("\nSummary: %d reachable finalists, %d filtered/failed\n", len(results)-failCount, failCount)
	if okCount == 0 {
		return fmt.Errorf("all benchmarked mirrors failed")
	}

	rendered := mirrors.RenderMirrorlist(results, opts.Top)
	target := *output
	if *apply {
		target = "/etc/pacman.d/mirrorlist"
	}
	if target != "" {
		backup, err := mirrors.WriteMirrorlistAtomically(target, rendered, *apply)
		if err != nil {
			if errors.Is(err, fs.ErrPermission) {
				return fmt.Errorf("%w (re-run with: sudo pacbolt mirrors --apply)", err)
			}
			return err
		}
		if backup != "" {
			fmt.Printf("Backup saved: %s\n", backup)
		}
		fmt.Printf("Mirrorlist written: %s\n", target)
	}
	return nil
}

func cmdUpdate(ctx context.Context, args []string) error {
	fsFlag := flag.NewFlagSet("update", flag.ContinueOnError)
	noSync := fsFlag.Bool("no-sync", false, "Skip isolated DB sync before planning (live installs still run atomic -Syu)")
	dryRun := fsFlag.Bool("dry-run", false, "Show pacman + AUR upgrade plan without downloading or installing")
	noInstall := fsFlag.Bool("no-install", false, "Prefetch/build packages only; never mutate live sync DB or install")
	pacmanOnly := fsFlag.Bool("pacman-only", false, "Update official pacman repos only (skip AUR)")
	aurOnly := fsFlag.Bool("aur-only", false, "Update AUR packages only (skip pacman repos)")
	aurHelper := fsFlag.Bool("aur-helper", false, "Delegate AUR updates to paru/yay instead of pacbolt's native builder")
	noConfirmAUR := fsFlag.Bool("noconfirm-aur", false, "Skip interactive PKGBUILD/diff review before building AUR packages")
	devel := fsFlag.Bool("devel", false, "Also rebuild VCS (-git/-svn/etc.) AUR packages even if RPC version didn't bump")
	sig := fsFlag.Bool("sig", true, "Prefetch .sig signature files alongside pacman packages")
	concurrency := fsFlag.Int("j", 12, "Parallel pacman package downloads")
	aurJobs := fsFlag.Int("aur-jobs", 4, "Parallel AUR clone/build concurrency")
	maxMirrors := fsFlag.Int("mirrors", 10, "Top N mirrors from mirrorlist to rotate across")
	cacheDir := fsFlag.String("cache", "", "Override pacman package cache/staging directory")
	stallSec := fsFlag.Int("stall-timeout", 8, "Per-read/connect stall timeout in seconds before failing over")
	if err := fsFlag.Parse(args); err != nil {
		return err
	}
	if *pacmanOnly && *aurOnly {
		return errors.New("--pacman-only and --aur-only cannot be used together")
	}

	return update.Run(ctx, update.Options{
		Sync:         !*noSync,
		DryRun:       *dryRun,
		NoInstall:    *noInstall,
		PacmanOnly:   *pacmanOnly,
		AUROnly:      *aurOnly,
		AURHelper:    *aurHelper,
		NoConfirmAUR: *noConfirmAUR,
		CheckVCS:     *devel,
		DownloadSig:  *sig,
		Concurrency:  *concurrency,
		AURJobs:      *aurJobs,
		MaxMirrors:   *maxMirrors,
		CacheDir:     *cacheDir,
		StallSec:     *stallSec,
	})
}

func cmdAUR(ctx context.Context, args []string) error {
	fsFlag := flag.NewFlagSet("aur", flag.ContinueOnError)
	dryRun := fsFlag.Bool("dry-run", false, "Check outdated AUR packages without cloning or building")
	noInstall := fsFlag.Bool("no-install", false, "Build packages into cache without installing")
	noConfirmAUR := fsFlag.Bool("noconfirm-aur", false, "Skip interactive PKGBUILD/diff review before building")
	devel := fsFlag.Bool("devel", false, "Also rebuild VCS (-git/-svn/etc.) AUR packages")
	binAlts := fsFlag.Bool("bin-alts", false, "List source-built foreign packages that have prebuilt -bin AUR replacements")
	jobs := fsFlag.Int("j", 4, "Parallel PKGBUILD clone, source prefetch, and build concurrency")
	if err := fsFlag.Parse(args); err != nil {
		return err
	}

	if *binAlts {
		foreign, err := aur.ListForeign(ctx)
		if err != nil {
			return err
		}
		fmt.Printf("==> Scanning %d foreign packages for prebuilt -bin alternatives...\n", len(foreign))
		alts, err := aur.FindBinAlternatives(ctx, foreign, "")
		if err != nil {
			return err
		}
		if len(alts) == 0 {
			fmt.Println("No popular -bin alternatives found for your installed source packages.")
			return nil
		}
		fmt.Println("\nInstalled                    ->  Prebuilt -bin               Version             Votes")
		fmt.Println("---------------------------      --------------------------  ------------------  -----")
		for _, a := range alts {
			fmt.Printf("%-27s  ->  %-26s  %-18s  %d\n", a.InstalledName, a.BinName, a.BinVersion, a.BinVotes)
		}
		return nil
	}

	res, err := aur.Run(ctx, aur.BuildOptions{
		Concurrency:  *jobs,
		DryRun:       *dryRun,
		NoInstall:    *noInstall,
		NoConfirmAUR: *noConfirmAUR,
		CheckVCS:     *devel,
	})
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
	return nil
}

func cmdTune(args []string) error {
	fsFlag := flag.NewFlagSet("tune", flag.ContinueOnError)
	parallel := fsFlag.Int("parallel", 10, "ParallelDownloads value for /etc/pacman.conf (1-32)")
	countries := fsFlag.String("countries", "", "Countries for /etc/xdg/reflector/reflector.conf (e.g. India,Singapore,Japan)")
	withTmpfs := fsFlag.Bool("with-tmpfs", false, "Also set per-user RAM tmpfs BUILDDIR in makepkg drop-in")
	keepDebug := fsFlag.Bool("keep-debug", false, "Keep OPTIONS=(debug) instead of disabling -debug package generation")
	disableLTO := fsFlag.Bool("disable-lto", false, "Also add OPTIONS+=(!lto) for faster AUR linking")
	apply := fsFlag.Bool("apply", false, "Validate, back up, and apply changes (requires root for /etc)")
	if err := fsFlag.Parse(args); err != nil {
		return err
	}

	opts := tune.DefaultOptions(runtime.NumCPU())
	opts.ParallelDownloads = *parallel
	opts.Countries = *countries
	opts.WithTmpfs = *withTmpfs
	opts.KeepDebug = *keepDebug
	opts.DisableLTO = *disableLTO
	opts.Apply = *apply

	changes, err := tune.BuildPlan(opts)
	if err != nil {
		return err
	}

	anyChange := false
	for _, ch := range changes {
		if !ch.Changed {
			fmt.Printf("[OK]   %s (already optimal)\n", ch.Path)
			continue
		}
		anyChange = true
		fmt.Printf("\n[EDIT] %s\n", ch.Path)
		for _, s := range ch.Summary {
			fmt.Printf("  - %s\n", s)
		}
		fmt.Print(ch.Diff)
	}

	if !anyChange {
		fmt.Println("\nAll checked configs are already tuned.")
		return nil
	}
	if !opts.Apply {
		fmt.Println("\nPreview only (no files modified). Apply with: sudo pacbolt tune --apply")
		return nil
	}

	backups, err := tune.Apply(changes)
	if err != nil {
		if len(backups) > 0 {
			fmt.Fprintln(os.Stderr, "Backups created before error:")
			for _, b := range backups {
				fmt.Fprintf(os.Stderr, "  %s\n", b)
			}
		}
		if errors.Is(err, fs.ErrPermission) {
			return fmt.Errorf("%w (re-run with: sudo pacbolt tune --apply)", err)
		}
		return err
	}
	fmt.Println("\nApplied changes successfully.")
	if len(backups) > 0 {
		fmt.Println("Backups created:")
		for _, b := range backups {
			fmt.Printf("  %s\n", b)
		}
	}
	return nil
}
