package diagnose

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"net/url"
	"os"
	"os/exec"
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
)

const tmpfsMagic = 0x01021994

// Severity levels for diagnostic findings.
type Severity string

const (
	SeverityCritical Severity = "CRITICAL"
	SeverityWarn     Severity = "WARN"
	SeverityInfo     Severity = "INFO"
	SeverityOK       Severity = "OK"
)

// Finding is a single actionable diagnostic observation.
type Finding struct {
	Severity Severity
	Area     string
	Title    string
	Detail   string
	Fix      string
}

// UpgradeEvent records phase timings parsed from /var/log/pacman.log.
type UpgradeEvent struct {
	StartedAt     time.Time
	SyncDuration  time.Duration
	WaitDuration  time.Duration // download + user confirmation between sync/start and pre-hook/txn
	TxnDuration   time.Duration
	HooksDuration time.Duration
	TotalDuration time.Duration
	Completed     bool
}

// HookStat summarizes total time spent in a pacman ALPM hook across the log.
type HookStat struct {
	Name      string
	Count     int
	TotalTime time.Duration
	MaxTime   time.Duration
}

// LogSummary aggregates pacman.log timing statistics.
type LogSummary struct {
	RecentUpgrades []UpgradeEvent
	SlowestHooks   []HookStat
	TotalUpgrades  int
	AvgSync        time.Duration
	AvgWait        time.Duration
	AvgTxn         time.Duration
}

// Report holds the complete diagnostic result.
type Report struct {
	Pacman          config.PacmanConfig
	Mirrorlist      config.Mirrorlist
	Makepkg         config.MakepkgConfig
	Reflector       config.ReflectorConfig
	Mkinitcpio      config.MkinitcpioConfig
	Log             LogSummary
	CPUs            int
	TotalRAMBytes   uint64
	TmpAvailBytes   uint64
	TmpIsTmpfs      bool
	ForeignCount    int
	AURBinCount     int
	AURVCSCount     int
	AURDebugCount   int
	AURBinAlts      []aur.BinAlternative
	CcacheInstalled bool
	ReflectorTimer  string
	CustomHooks     []string
	ReadErrors      []string
	Findings        []Finding
	hasMirrorlist   bool
	hasMakepkg      bool
}

// ParsePacmanLog parses /var/log/pacman.log into recent upgrade events and hook durations.
// It inspects tags/prefixes before parsing timestamps for high throughput on large logs.
func ParsePacmanLog(r io.Reader) (LogSummary, error) {
	var summary LogSummary
	type activeHook struct {
		name           string
		start          time.Time
		lastScriptletT time.Time
	}
	hookAgg := map[string]*HookStat{}

	var (
		syncStart    time.Time
		upgradeStart time.Time
		txnStart     time.Time
		txnEnd       time.Time
		inUpgrade    bool
		inPostHooks  bool
		hadTxnOrHook bool
		lastHook     activeHook
		lastEventTS  time.Time
		cur          UpgradeEvent
	)

	recordHookDuration := func(name string, d time.Duration) {
		if d < 0 || d > 30*time.Minute {
			return
		}
		st := hookAgg[name]
		if st == nil {
			st = &HookStat{Name: name}
			hookAgg[name] = st
		}
		st.Count++
		st.TotalTime += d
		if d > st.MaxTime {
			st.MaxTime = d
		}
		if inPostHooks && inUpgrade {
			cur.HooksDuration += d
		}
	}

	flushHook := func(end time.Time) {
		if lastHook.name == "" {
			return
		}
		if !end.IsZero() && !end.Before(lastHook.start) {
			recordHookDuration(lastHook.name, end.Sub(lastHook.start))
		}
		lastHook = activeHook{}
	}

	flushTrailingHook := func() {
		if lastHook.name == "" {
			return
		}
		// Use the last [ALPM-SCRIPTLET] emitted by this hook as a safe lower-bound end time
		// rather than attributing idle time until the next pacman command.
		if !lastHook.lastScriptletT.IsZero() && !lastHook.lastScriptletT.Before(lastHook.start) {
			recordHookDuration(lastHook.name, lastHook.lastScriptletT.Sub(lastHook.start))
		}
		lastHook = activeHook{}
	}

	finalizeUpgrade := func(end time.Time, completed bool) {
		if !inUpgrade {
			return
		}
		// Skip no-op `pacman -Syu` runs ("there is nothing to do") that never started a txn or hook.
		if !completed && !hadTxnOrHook {
			inUpgrade = false
			inPostHooks = false
			cur = UpgradeEvent{}
			return
		}
		cur.Completed = completed
		if completed && !end.IsZero() && !cur.StartedAt.IsZero() {
			if d := end.Sub(cur.StartedAt); d >= 0 && d <= 12*time.Hour {
				cur.TotalDuration = d
			}
		}
		summary.RecentUpgrades = append(summary.RecentUpgrades, cur)
		inUpgrade = false
		inPostHooks = false
		hadTxnOrHook = false
		cur = UpgradeEvent{}
	}

	scanner := bufio.NewScanner(r)
	buf := make([]byte, 0, 64*1024)
	scanner.Buffer(buf, 1024*1024)

	for scanner.Scan() {
		line := scanner.Text()
		rawTS, tag, msg, ok := splitLogLineFast(line)
		if !ok {
			continue
		}

		// Fast path: skip irrelevant lines BEFORE parsing timestamp.
		if tag == "ALPM-SCRIPTLET" {
			if lastHook.name == "" {
				continue
			}
			ts, ok := parseFastTimestamp(rawTS)
			if ok && !ts.Before(lastHook.start) {
				lastHook.lastScriptletT = ts
			}
			continue
		}
		if tag != "PACMAN" && tag != "ALPM" {
			continue
		}
		if tag == "ALPM" && lastHook.name == "" &&
			!strings.HasPrefix(msg, "running '") &&
			msg != "transaction started" &&
			msg != "transaction completed" {
			continue
		}

		ts, ok := parseFastTimestamp(rawTS)
		if !ok {
			continue
		}

		if lastHook.name != "" {
			if tag == "PACMAN" && strings.HasPrefix(msg, "Running '") {
				flushTrailingHook()
			} else if tag == "ALPM" && (strings.HasPrefix(msg, "running '") ||
				strings.HasPrefix(msg, "transaction ") ||
				strings.HasPrefix(msg, "upgraded ") ||
				strings.HasPrefix(msg, "installed ") ||
				strings.HasPrefix(msg, "removed ") ||
				strings.HasPrefix(msg, "downgraded ") ||
				strings.HasPrefix(msg, "reinstalled ")) {
				flushHook(ts)
			} else if tag == "PACMAN" {
				flushHook(ts)
			}
		}

		switch {
		case tag == "PACMAN" && msg == "synchronizing package lists":
			syncStart = ts
		case tag == "PACMAN" && msg == "starting full system upgrade":
			if inUpgrade {
				finalizeUpgrade(lastEventTS, inPostHooks)
			}
			inUpgrade = true
			inPostHooks = false
			hadTxnOrHook = false
			upgradeStart = ts
			cur = UpgradeEvent{StartedAt: ts}
			if !syncStart.IsZero() && !ts.Before(syncStart) && ts.Sub(syncStart) <= 30*time.Minute {
				cur.SyncDuration = ts.Sub(syncStart)
				cur.StartedAt = syncStart
			}
			syncStart = time.Time{}
		case tag == "ALPM" && strings.HasPrefix(msg, "running '"):
			name := extractHookName(msg)
			lastHook = activeHook{name: name, start: ts}
			if inUpgrade {
				hadTxnOrHook = true
				// Any hook running before transaction started is a pre-transaction hook.
				if txnStart.IsZero() && !inPostHooks && cur.WaitDuration == 0 && !upgradeStart.IsZero() && !ts.Before(upgradeStart) {
					if d := ts.Sub(upgradeStart); d <= 2*time.Hour {
						cur.WaitDuration = d
					}
				}
			}
		case tag == "ALPM" && msg == "transaction started":
			txnStart = ts
			if inUpgrade {
				hadTxnOrHook = true
				if cur.WaitDuration == 0 && !upgradeStart.IsZero() && !ts.Before(upgradeStart) {
					if d := ts.Sub(upgradeStart); d <= 2*time.Hour {
						cur.WaitDuration = d
					}
				}
			}
		case tag == "ALPM" && msg == "transaction completed":
			txnEnd = ts
			if inUpgrade && !txnStart.IsZero() && !ts.Before(txnStart) && ts.Sub(txnStart) <= 2*time.Hour {
				cur.TxnDuration = ts.Sub(txnStart)
			}
			inPostHooks = true
			txnStart = time.Time{}
		case tag == "PACMAN" && strings.HasPrefix(msg, "Running '"):
			if inUpgrade && inPostHooks {
				end := txnEnd
				if !lastEventTS.IsZero() && lastEventTS.After(end) {
					end = lastEventTS
				}
				finalizeUpgrade(end, true)
			} else if inUpgrade {
				// Next pacman command started while no transaction ever began -> no-op `-Syu`!
				finalizeUpgrade(ts, false)
			}
			// Clear syncStart on every new pacman invocation so an earlier `pacman -Sy`
			// is never misattributed to a later `pacman -Su`.
			syncStart = time.Time{}
		}
		if lastEventTS.IsZero() || !ts.Before(lastEventTS) {
			lastEventTS = ts
		}
	}
	if err := scanner.Err(); err != nil {
		return summary, err
	}
	flushTrailingHook()
	if inUpgrade {
		finalizeUpgrade(lastEventTS, inPostHooks)
	}

	// Include all completed upgrades in averages (including sub-second <1s phases) to avoid upward bias.
	var syncSum, waitSum, txnSum time.Duration
	var completedN int
	summary.TotalUpgrades = len(summary.RecentUpgrades)
	for _, ev := range summary.RecentUpgrades {
		if !ev.Completed {
			continue
		}
		syncSum += ev.SyncDuration
		waitSum += ev.WaitDuration
		txnSum += ev.TxnDuration
		completedN++
	}
	if completedN > 0 {
		summary.AvgSync = syncSum / time.Duration(completedN)
		summary.AvgWait = waitSum / time.Duration(completedN)
		summary.AvgTxn = txnSum / time.Duration(completedN)
	}

	if len(summary.RecentUpgrades) > 8 {
		summary.RecentUpgrades = summary.RecentUpgrades[len(summary.RecentUpgrades)-8:]
	}

	for _, st := range hookAgg {
		if st.TotalTime > 0 {
			summary.SlowestHooks = append(summary.SlowestHooks, *st)
		}
	}
	sort.Slice(summary.SlowestHooks, func(i, j int) bool {
		return summary.SlowestHooks[i].TotalTime > summary.SlowestHooks[j].TotalTime
	})
	if len(summary.SlowestHooks) > 8 {
		summary.SlowestHooks = summary.SlowestHooks[:8]
	}

	return summary, nil
}

// Run inspects the local Arch Linux system concurrently and builds a diagnostic report.
func Run(ctx context.Context) (Report, error) {
	rep := Report{
		CPUs: runtime.NumCPU(),
	}

	var err error
	if rep.Pacman, err = config.ParsePacmanConf("/etc/pacman.conf"); err != nil {
		return rep, fmt.Errorf("read /etc/pacman.conf: %w", err)
	}

	var mu sync.Mutex
	addErr := func(msg string) {
		mu.Lock()
		rep.ReadErrors = append(rep.ReadErrors, msg)
		mu.Unlock()
	}

	if ml, mlErr := config.ParseMirrorlist("/etc/pacman.d/mirrorlist"); mlErr == nil {
		rep.Mirrorlist = ml
		rep.hasMirrorlist = true
	} else {
		addErr(fmt.Sprintf("mirrorlist: %v", mlErr))
	}
	if mk, mkErr := config.ParseMakepkgConf("/etc/makepkg.conf"); mkErr == nil {
		rep.Makepkg = mk
		rep.hasMakepkg = true
	} else {
		addErr(fmt.Sprintf("makepkg.conf: %v", mkErr))
	}
	if rf, rfErr := config.ParseReflectorConf("/etc/xdg/reflector/reflector.conf"); rfErr == nil {
		rep.Reflector = rf
	} else {
		addErr(fmt.Sprintf("reflector.conf: %v", rfErr))
	}
	if mki, mkiErr := config.ParseMkinitcpioConf("/etc/mkinitcpio.conf", "/etc/mkinitcpio.d"); mkiErr == nil {
		rep.Mkinitcpio = mki
	}

	rep.TotalRAMBytes = readMemTotalBytes("/proc/meminfo")
	rep.TmpAvailBytes, rep.TmpIsTmpfs = readTmpInfo()
	_, ccacheErr := exec.LookPath("ccache")
	rep.CcacheInstalled = ccacheErr == nil
	rep.CustomHooks = listDirFiles("/etc/pacman.d/hooks")

	// Run log parsing, AUR check, and systemd timer check concurrently!
	var wg sync.WaitGroup

	wg.Add(1)
	go func() {
		defer wg.Done()
		f, lErr := os.Open("/var/log/pacman.log")
		if lErr != nil {
			addErr(fmt.Sprintf("pacman.log: %v", lErr))
			return
		}
		defer f.Close()
		sum, pErr := ParsePacmanLog(f)
		if pErr != nil {
			addErr(fmt.Sprintf("pacman.log parse: %v", pErr))
			return
		}
		mu.Lock()
		rep.Log = sum
		mu.Unlock()
	}()

	wg.Add(1)
	go func() {
		defer wg.Done()
		listCtx, listCancel := context.WithTimeout(ctx, 2*time.Second)
		foreign, fErr := aur.ListForeign(listCtx)
		listCancel()
		if fErr != nil {
			addErr(fmt.Sprintf("pacman -Qm: %v", fErr))
			return
		}
		var binCnt, vcsCnt, dbgCnt int
		for _, f := range foreign {
			if strings.HasSuffix(f.Name, "-debug") {
				dbgCnt++
			} else if aur.IsBinPackage(f.Name) {
				binCnt++
			} else if aur.IsVCSPackage(f.Name) {
				vcsCnt++
			}
		}
		rpcCtx, rpcCancel := context.WithTimeout(ctx, 6*time.Second)
		alts, altErr := aur.FindBinAlternatives(rpcCtx, foreign, "")
		rpcCancel()
		if altErr != nil {
			addErr(fmt.Sprintf("AUR -bin check: %v", altErr))
		}
		mu.Lock()
		rep.ForeignCount = len(foreign)
		rep.AURBinCount = binCnt
		rep.AURVCSCount = vcsCnt
		rep.AURDebugCount = dbgCnt
		rep.AURBinAlts = alts
		mu.Unlock()
	}()

	wg.Add(1)
	go func() {
		defer wg.Done()
		state := readReflectorTimerState(ctx)
		mu.Lock()
		rep.ReflectorTimer = state
		mu.Unlock()
	}()

	wg.Wait()
	rep.Findings = analyze(rep)
	return rep, nil
}

func analyze(rep Report) []Finding {
	var out []Finding

	if rep.hasMirrorlist {
		if rep.Mirrorlist.ReflectorCmd != "" {
			cmd := rep.Mirrorlist.ReflectorCmd
			if strings.Contains(cmd, "--sort score") && !strings.Contains(cmd, "--country") {
				out = append(out, Finding{
					Severity: SeverityCritical,
					Area:     "Mirrors",
					Title:    "Mirrorlist sorted by global score without country filter",
					Detail:   fmt.Sprintf("Last generated with: %s", cmd),
					Fix:      "Run: pacbolt mirrors --top 15 --apply  (2-stage TTFB + throughput benchmark)",
				})
			} else if strings.Contains(cmd, "--sort age") && !strings.Contains(cmd, "--country") {
				out = append(out, Finding{
					Severity: SeverityCritical,
					Area:     "Mirrors",
					Title:    "Mirrorlist sorted by sync age, not download speed",
					Detail:   fmt.Sprintf("Last generated with: %s", cmd),
					Fix:      "Run: pacbolt mirrors --top 15 --apply",
				})
			}
		}

		if len(rep.Mirrorlist.Servers) == 0 {
			out = append(out, Finding{
				Severity: SeverityCritical,
				Area:     "Mirrors",
				Title:    "No active mirrors found in /etc/pacman.d/mirrorlist",
				Detail:   "pacman cannot download updates without Server entries.",
				Fix:      "Run: pacbolt mirrors --top 15 --apply",
			})
		} else {
			httpCount := 0
			for _, s := range rep.Mirrorlist.Servers {
				if strings.HasPrefix(s, "http://") {
					httpCount++
				}
			}
			topHost := hostFromURL(rep.Mirrorlist.Servers[0])
			if httpCount > 0 {
				out = append(out, Finding{
					Severity: SeverityInfo,
					Area:     "Mirrors",
					Title:    fmt.Sprintf("%d/%d mirrors use plain HTTP (top: %s)", httpCount, len(rep.Mirrorlist.Servers), topHost),
					Detail:   "HTTPS mirrors are recommended for transport integrity/privacy.",
					Fix:      "Run: pacbolt mirrors --protocol https --top 15 --apply",
				})
			} else {
				out = append(out, Finding{
					Severity: SeverityOK,
					Area:     "Mirrors",
					Title:    fmt.Sprintf("%d HTTPS mirrors configured (top: %s)", len(rep.Mirrorlist.Servers), topHost),
				})
			}
		}
	}

	if rep.ReflectorTimer == "enabled" && rep.Reflector.Exists {
		if rep.Reflector.Sort != "rate" || rep.Reflector.Country == "" {
			out = append(out, Finding{
				Severity: SeverityWarn,
				Area:     "Reflector",
				Title:    "reflector.timer will overwrite your mirrorlist with unbenchmarked mirrors",
				Detail:   fmt.Sprintf("reflector.conf uses --sort %q --country %q --latest %q", rep.Reflector.Sort, rep.Reflector.Country, rep.Reflector.Latest),
				Fix:      "Run: pacbolt tune --countries <YourCountry>  (switches reflector.conf to --sort rate)",
			})
		}
	}

	if rep.Pacman.ParallelDownloads <= 1 {
		out = append(out, Finding{
			Severity: SeverityCritical,
			Area:     "Pacman",
			Title:    "ParallelDownloads is disabled (1 at a time)",
			Detail:   "Single-stream downloads are bottlenecked by per-connection latency and slow mirrors.",
			Fix:      "Run: pacbolt tune  (raises ParallelDownloads to 10) and use `pacbolt update`",
		})
	} else if rep.Pacman.ParallelDownloads < 10 {
		out = append(out, Finding{
			Severity: SeverityWarn,
			Area:     "Pacman",
			Title:    fmt.Sprintf("ParallelDownloads = %d (can be raised for faster downloads)", rep.Pacman.ParallelDownloads),
			Detail:   "Even with ParallelDownloads, pacman hits one mirror per file sequentially on fallback. `pacbolt update` load-balances across multiple fast mirrors concurrently.",
			Fix:      "Run: pacbolt tune  (raises ParallelDownloads to 10) and use `pacbolt update`",
		})
	} else {
		out = append(out, Finding{
			Severity: SeverityOK,
			Area:     "Pacman",
			Title:    fmt.Sprintf("ParallelDownloads = %d", rep.Pacman.ParallelDownloads),
		})
	}

	if rep.Log.AvgSync >= 15*time.Second {
		out = append(out, Finding{
			Severity: SeverityCritical,
			Area:     "Timing",
			Title:    fmt.Sprintf("DB sync averages %s (should be <5s)", roundDuration(rep.Log.AvgSync)),
			Detail:   "Slow repository metadata downloads indicate poor mirror latency or a slow custom repo.",
			Fix:      "Run: pacbolt mirrors --top 15 --apply",
		})
	}
	if rep.Log.AvgWait >= 30*time.Second && rep.Log.AvgWait > rep.Log.AvgTxn*2 {
		out = append(out, Finding{
			Severity: SeverityWarn,
			Area:     "Timing",
			Title:    fmt.Sprintf("Download/pre-transaction phase averages %s vs %s to install", roundDuration(rep.Log.AvgWait), roundDuration(rep.Log.AvgTxn)),
			Detail:   "Most update wall time is spent fetching packages rather than extracting/installing them.",
			Fix:      "Use `pacbolt update` for parallel multi-mirror downloads with automatic slow-mirror failover",
		})
	}

	for _, repo := range rep.Pacman.Repos {
		if repo.Name == "core" || repo.Name == "extra" || repo.Name == "multilib" {
			continue
		}
		if len(repo.Servers) > 0 {
			out = append(out, Finding{
				Severity: SeverityInfo,
				Area:     "Repos",
				Title:    fmt.Sprintf("Custom repo [%s] configured (%s)", repo.Name, hostFromURL(repo.Servers[0])),
				Detail:   "Custom single-server repos can stall `pacman -Sy` if slow or unreachable.",
				Fix:      "Check response time if DB sync hangs",
			})
		} else if len(repo.Includes) > 0 {
			out = append(out, Finding{
				Severity: SeverityInfo,
				Area:     "Repos",
				Title:    fmt.Sprintf("Custom repo [%s] configured (via %s)", repo.Name, repo.Includes[0]),
				Detail:   "Custom repos can stall `pacman -Sy` if slow or unreachable.",
				Fix:      "Check response time if DB sync hangs",
			})
		}
	}

	if rep.hasMakepkg {
		if !rep.Makepkg.HasMakeflags {
			sev := SeverityWarn
			if rep.ForeignCount >= 15 {
				sev = SeverityCritical
			}
			out = append(out, Finding{
				Severity: sev,
				Area:     "AUR/Makepkg",
				Title:    fmt.Sprintf("MAKEFLAGS is unset (single-threaded builds on %d CPUs with %d foreign packages)", rep.CPUs, rep.ForeignCount),
				Detail:   "AUR packages compiled from source run with `-j1` by default, multiplying build times dramatically.",
				Fix:      fmt.Sprintf("Run: pacbolt tune  (writes /etc/makepkg.conf.d/99-pacbolt.conf with MAKEFLAGS=\"-j%d\")", rep.CPUs),
			})
		}
		if !rep.Makepkg.HasBuildDir && rep.TmpIsTmpfs && rep.TmpAvailBytes >= 4<<30 {
			out = append(out, Finding{
				Severity: SeverityInfo,
				Area:     "AUR/Makepkg",
				Title:    fmt.Sprintf("BUILDDIR is unset (%s free on /tmp tmpfs)", formatBytes(rep.TmpAvailBytes)),
				Detail:   "Building small/medium AUR packages in RAM avoids disk I/O overhead.",
				Fix:      "Run: pacbolt tune --with-tmpfs",
			})
		}
		if rep.Makepkg.PkgExt != "" && rep.Makepkg.PkgExt != ".pkg.tar" {
			out = append(out, Finding{
				Severity: SeverityInfo,
				Area:     "AUR/Makepkg",
				Title:    fmt.Sprintf("PKGEXT='%s' compresses locally built AUR packages before immediate install", rep.Makepkg.PkgExt),
				Detail:   "Setting PKGEXT='.pkg.tar' skips compression/decompression for local AUR installs (huge win for -bin browsers/apps).",
				Fix:      "Run: pacbolt tune",
			})
		}
		if rep.Makepkg.DebugEnabled {
			detail := "makepkg OPTIONS includes 'debug', spending extra time stripping & packing unused -debug packages."
			if rep.AURDebugCount > 0 {
				detail = fmt.Sprintf("You currently have %d installed -debug package(s) from OPTIONS=(debug).", rep.AURDebugCount)
			}
			out = append(out, Finding{
				Severity: SeverityWarn,
				Area:     "AUR/Makepkg",
				Title:    "OPTIONS enables 'debug' symbol packages on every AUR build",
				Detail:   detail,
				Fix:      "Run: pacbolt tune  (adds OPTIONS+=(!debug) drop-in)",
			})
		}
		if rep.Makepkg.LtoEnabled && rep.ForeignCount > 0 {
			out = append(out, Finding{
				Severity: SeverityInfo,
				Area:     "AUR/Makepkg",
				Title:    "OPTIONS enables 'lto' (Link-Time Optimization) for AUR builds",
				Detail:   "LTO can significantly slow down linking on large C/C++/Rust AUR packages.",
				Fix:      "Optional: run `pacbolt tune --disable-lto` for faster source builds",
			})
		}
		if !rep.CcacheInstalled && rep.ForeignCount >= 10 {
			out = append(out, Finding{
				Severity: SeverityInfo,
				Area:     "AUR/Makepkg",
				Title:    "ccache is not installed (rebuilds C/C++ AUR & -git packages from scratch)",
				Detail:   "Installing ccache speeds up repeated rebuilds of packages like -git sources.",
				Fix:      "sudo pacman -S ccache  (then `sudo pacbolt tune --apply` enables BUILDENV+=(ccache))",
			})
		}
	}

	if len(rep.AURBinAlts) > 0 {
		var pairs []string
		for i, a := range rep.AURBinAlts {
			if i >= 6 {
				pairs = append(pairs, fmt.Sprintf("+%d more", len(rep.AURBinAlts)-i))
				break
			}
			pairs = append(pairs, fmt.Sprintf("%s -> %s", a.InstalledName, a.BinName))
		}
		out = append(out, Finding{
			Severity: SeverityWarn,
			Area:     "AUR",
			Title:    fmt.Sprintf("%d source-built AUR package(s) have prebuilt -bin alternatives", len(rep.AURBinAlts)),
			Detail:   fmt.Sprintf("Avoid compiling from source: %s", strings.Join(pairs, ", ")),
			Fix:      "Run: pacbolt aur --bin-alts  for the full list",
		})
	}

	if len(rep.Mkinitcpio.Presets) > 1 {
		out = append(out, Finding{
			Severity: SeverityInfo,
			Area:     "Hooks",
			Title:    fmt.Sprintf("%d kernel presets installed (%s)", len(rep.Mkinitcpio.Presets), strings.Join(rep.Mkinitcpio.Presets, ", ")),
			Detail:   "Every kernel or initramfs-related update rebuilds initramfs images for all installed kernels.",
			Fix:      "Remove unused kernels if you don't need them as a fallback",
		})
	}
	if len(rep.CustomHooks) > 0 {
		out = append(out, Finding{
			Severity: SeverityInfo,
			Area:     "Hooks",
			Title:    fmt.Sprintf("%d custom pacman hooks in /etc/pacman.d/hooks (%s)", len(rep.CustomHooks), strings.Join(rep.CustomHooks, ", ")),
			Detail:   "Custom hooks run synchronously on matching package transactions.",
		})
	}

	// Stably sort findings by severity: CRITICAL > WARN > INFO > OK.
	sevRank := func(s Severity) int {
		switch s {
		case SeverityCritical:
			return 0
		case SeverityWarn:
			return 1
		case SeverityInfo:
			return 2
		default:
			return 3
		}
	}
	sort.SliceStable(out, func(i, j int) bool {
		return sevRank(out[i].Severity) < sevRank(out[j].Severity)
	})

	return out
}

// Format renders a human-readable diagnostic report.
func Format(rep Report) string {
	var b strings.Builder
	b.WriteString("=== pacbolt Diagnostic Report ===\n")
	fmt.Fprintf(&b, "System: %d CPUs | RAM: %s | Foreign (AUR): %d (%d bin, %d vcs, %d debug) | reflector.timer: %s\n",
		rep.CPUs, formatBytes(rep.TotalRAMBytes), rep.ForeignCount, rep.AURBinCount, rep.AURVCSCount, rep.AURDebugCount, rep.ReflectorTimer)
	if rep.TmpIsTmpfs {
		fmt.Fprintf(&b, "/tmp:   tmpfs (%s available)\n", formatBytes(rep.TmpAvailBytes))
	}
	fmt.Fprintf(&b, "Pacman: ParallelDownloads=%d | Mirrors=%d | Repos=%d\n",
		rep.Pacman.ParallelDownloads, len(rep.Mirrorlist.Servers), len(rep.Pacman.Repos))
	if rep.Makepkg.HasMakeflags {
		fmt.Fprintf(&b, "Makepkg: MAKEFLAGS=%q | PKGEXT=%q\n", rep.Makepkg.Makeflags, rep.Makepkg.PkgExt)
	} else {
		fmt.Fprintf(&b, "Makepkg: MAKEFLAGS=(unset) | PKGEXT=%q\n", rep.Makepkg.PkgExt)
	}

	if len(rep.ReadErrors) > 0 {
		b.WriteString("\n--- Read Warnings ---\n")
		for _, e := range rep.ReadErrors {
			fmt.Fprintf(&b, "  ! %s\n", e)
		}
	}

	if rep.Log.TotalUpgrades > 0 {
		b.WriteString("\n--- Recent Upgrade Timings (/var/log/pacman.log) ---\n")
		fmt.Fprintf(&b, "Upgrades parsed: %d | Avg Sync: %s | Avg Download/Wait: %s | Avg Install: %s\n",
			rep.Log.TotalUpgrades,
			roundDuration(rep.Log.AvgSync),
			roundDuration(rep.Log.AvgWait),
			roundDuration(rep.Log.AvgTxn))
		for _, ev := range rep.Log.RecentUpgrades {
			status := "ok"
			if !ev.Completed {
				status = "incomplete"
			}
			fmt.Fprintf(&b, "  %s  sync=%-7s wait=%-8s txn=%-7s hooks=%-7s [%s]\n",
				ev.StartedAt.Format("2006-01-02 15:04"),
				roundDuration(ev.SyncDuration),
				roundDuration(ev.WaitDuration),
				roundDuration(ev.TxnDuration),
				roundDuration(ev.HooksDuration),
				status)
		}
	}

	if len(rep.Log.SlowestHooks) > 0 {
		b.WriteString("\n--- Slowest ALPM Hooks ---\n")
		for _, h := range rep.Log.SlowestHooks {
			fmt.Fprintf(&b, "  %-34s total=%-8s max=%-7s runs=%d\n",
				h.Name, roundDuration(h.TotalTime), roundDuration(h.MaxTime), h.Count)
		}
	}

	b.WriteString("\n--- Findings & Fixes ---\n")
	for _, f := range rep.Findings {
		fmt.Fprintf(&b, "[%-8s] %-11s %s\n", f.Severity, f.Area+":", f.Title)
		if f.Detail != "" {
			fmt.Fprintf(&b, "           %s\n", f.Detail)
		}
		if f.Fix != "" {
			fmt.Fprintf(&b, "           -> %s\n", f.Fix)
		}
	}
	return b.String()
}

func splitLogLineFast(line string) (rawTS, tag, msg string, ok bool) {
	if len(line) < 6 || line[0] != '[' {
		return "", "", "", false
	}
	close1 := strings.IndexByte(line, ']')
	if close1 <= 1 {
		return "", "", "", false
	}
	rawTS = line[1:close1]
	rest := strings.TrimSpace(line[close1+1:])
	if len(rest) < 3 || rest[0] != '[' {
		return "", "", "", false
	}
	close2 := strings.IndexByte(rest, ']')
	if close2 <= 1 {
		return "", "", "", false
	}
	return rawTS, rest[1:close2], strings.TrimSpace(rest[close2+1:]), true
}

func parseFastTimestamp(raw string) (time.Time, bool) {
	// Fast path for standard pacman ISO-8601 format: 2026-12-22T10:08:43+0530 (24 chars).
	if len(raw) == 24 && raw[4] == '-' && raw[7] == '-' && raw[10] == 'T' && raw[13] == ':' && raw[16] == ':' && (raw[19] == '+' || raw[19] == '-') {
		y, ok1 := parseDigits(raw[0:4])
		mo, ok2 := parseDigits(raw[5:7])
		d, ok3 := parseDigits(raw[8:10])
		h, ok4 := parseDigits(raw[11:13])
		mi, ok5 := parseDigits(raw[14:16])
		s, ok6 := parseDigits(raw[17:19])
		zh, ok7 := parseDigits(raw[20:22])
		zm, ok8 := parseDigits(raw[22:24])
		if ok1 && ok2 && ok3 && ok4 && ok5 && ok6 && ok7 && ok8 {
			off := (zh*60 + zm) * 60
			if raw[19] == '-' {
				off = -off
			}
			return time.Date(y, time.Month(mo), d, h, mi, s, 0, time.FixedZone("", off)), true
		}
	}
	for _, layout := range []string{"2006-01-02T15:04:05-0700", time.RFC3339, "2006-01-02 15:04"} {
		if t, err := time.Parse(layout, raw); err == nil {
			return t, true
		}
	}
	return time.Time{}, false
}

func parseDigits(s string) (int, bool) {
	v := 0
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c < '0' || c > '9' {
			return 0, false
		}
		v = v*10 + int(c-'0')
	}
	return v, len(s) > 0
}

func extractHookName(msg string) string {
	s := strings.TrimPrefix(msg, "running '")
	if idx := strings.IndexByte(s, '\''); idx >= 0 {
		return s[:idx]
	}
	return s
}

func hostFromURL(raw string) string {
	u, err := url.Parse(strings.ReplaceAll(raw, "$repo", "extra"))
	if err != nil || u.Host == "" {
		return raw
	}
	return u.Host
}

func roundDuration(d time.Duration) string {
	if d <= 0 {
		return "-"
	}
	if d < time.Millisecond {
		return "<1ms"
	}
	if d < time.Second {
		return fmt.Sprintf("%dms", d.Milliseconds())
	}
	return d.Round(100 * time.Millisecond).String()
}

func formatBytes(b uint64) string {
	const (
		KB = 1024
		MB = 1024 * KB
		GB = 1024 * MB
	)
	switch {
	case b >= GB:
		return fmt.Sprintf("%.1f GiB", float64(b)/float64(GB))
	case b >= MB:
		return fmt.Sprintf("%.1f MiB", float64(b)/float64(MB))
	case b >= KB:
		return fmt.Sprintf("%.1f KiB", float64(b)/float64(KB))
	default:
		return fmt.Sprintf("%d B", b)
	}
}

func readMemTotalBytes(path string) uint64 {
	f, err := os.Open(path)
	if err != nil {
		return 0
	}
	defer f.Close()
	scanner := bufio.NewScanner(f)
	for scanner.Scan() {
		line := scanner.Text()
		if strings.HasPrefix(line, "MemTotal:") {
			fields := strings.Fields(line)
			if len(fields) >= 2 {
				if kb, err := strconv.ParseUint(fields[1], 10, 64); err == nil {
					return kb * 1024
				}
			}
		}
	}
	return 0
}

// readTmpInfo queries /tmp via syscall.Statfs with zero subprocess overhead.
func readTmpInfo() (avail uint64, isTmpfs bool) {
	var st syscall.Statfs_t
	if err := syscall.Statfs("/tmp", &st); err != nil {
		return 0, false
	}
	return st.Bavail * uint64(st.Bsize), st.Type == tmpfsMagic
}

func readReflectorTimerState(ctx context.Context) string {
	out, err := exec.CommandContext(ctx, "systemctl", "is-enabled", "reflector.timer").Output()
	if err != nil {
		s := strings.TrimSpace(string(out))
		if s != "" {
			return s
		}
		return "unknown"
	}
	return strings.TrimSpace(string(out))
}

func listDirFiles(dir string) []string {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}
	var names []string
	for _, e := range entries {
		if !e.IsDir() {
			names = append(names, filepath.Base(e.Name()))
		}
	}
	sort.Strings(names)
	return names
}
