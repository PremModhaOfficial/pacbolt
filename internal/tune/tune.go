package tune

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"time"
)

const (
	DefaultMakepkgDropIn = "/etc/makepkg.conf.d/99-pacbolt.conf"
	MinParallelDownloads = 1
	MaxParallelDownloads = 32
)

// Options controls which config optimizations to propose or apply.
type Options struct {
	ParallelDownloads int
	CPUs              int
	Countries         string // optional; if empty, preserves any existing --country in reflector.conf
	WithTmpfs         bool
	KeepDebug         bool
	DisableLTO        bool
	Apply             bool
	PacmanConfPath    string
	MakepkgDropInPath string
	ReflectorConfPath string
}

// Change describes a single file modification proposal.
type Change struct {
	Path      string
	Summary   []string
	OldBody   string
	NewBody   string
	Diff      string
	Changed   bool
	Validator string // "pacman-conf", "bash-n", or ""
}

// DefaultOptions fills in standard Arch Linux config paths.
func DefaultOptions(cpus int) Options {
	if cpus <= 0 {
		cpus = 4
	}
	return Options{
		ParallelDownloads: 10,
		CPUs:              cpus,
		PacmanConfPath:    "/etc/pacman.conf",
		MakepkgDropInPath: DefaultMakepkgDropIn,
		ReflectorConfPath: "/etc/xdg/reflector/reflector.conf",
	}
}

// BuildPlan reads current config files and generates minimal unified diffs without modifying disk.
func BuildPlan(opts Options) ([]Change, error) {
	if opts.ParallelDownloads < MinParallelDownloads || opts.ParallelDownloads > MaxParallelDownloads {
		return nil, fmt.Errorf("--parallel must be between %d and %d (got %d)",
			MinParallelDownloads, MaxParallelDownloads, opts.ParallelDownloads)
	}
	if strings.ContainsAny(opts.Countries, "\r\n\x00") {
		return nil, errors.New("--countries cannot contain newlines or control characters")
	}

	var changes []Change

	if body, err := os.ReadFile(opts.PacmanConfPath); err == nil {
		next, summary, pErr := PatchPacmanConf(string(body), opts.ParallelDownloads)
		if pErr != nil {
			return nil, fmt.Errorf("patch %s: %w", opts.PacmanConfPath, pErr)
		}
		ch := makeChange(opts.PacmanConfPath, string(body), next, summary)
		ch.Validator = "pacman-conf"
		changes = append(changes, ch)
	} else {
		return nil, fmt.Errorf("read %s: %w", opts.PacmanConfPath, err)
	}

	// Write makepkg tuning into /etc/makepkg.conf.d/99-pacbolt.conf drop-in instead of mutating
	// /etc/makepkg.conf directly — avoids bash-array regex bugs and .pacnew merge conflicts!
	dropInPath := opts.MakepkgDropInPath
	if dropInPath == "" {
		dropInPath = DefaultMakepkgDropIn
	}
	oldDropIn := ""
	if b, err := os.ReadFile(dropInPath); err == nil {
		oldDropIn = string(b)
	} else if !os.IsNotExist(err) {
		return nil, fmt.Errorf("read %s: %w", dropInPath, err)
	}
	_, ccacheErr := exec.LookPath("ccache")
	nextDropIn, mSummary := RenderMakepkgDropIn(opts.CPUs, opts.WithTmpfs, !opts.KeepDebug, opts.DisableLTO, ccacheErr == nil)
	ch := makeChange(dropInPath, oldDropIn, nextDropIn, mSummary)
	ch.Validator = "bash-n"
	changes = append(changes, ch)

	if body, err := os.ReadFile(opts.ReflectorConfPath); err == nil {
		next, summary := PatchReflectorConf(string(body), opts.Countries)
		changes = append(changes, makeChange(opts.ReflectorConfPath, string(body), next, summary))
	} else if !os.IsNotExist(err) {
		return nil, fmt.Errorf("read %s: %w", opts.ReflectorConfPath, err)
	}

	return changes, nil
}

// Apply validates each staged change, creates O_EXCL|O_NOFOLLOW backups preserving permissions,
// and atomically writes + fsyncs the target files.
func Apply(changes []Change) ([]string, error) {
	var backups []string
	ts := time.Now().Format("20060102-150405")
	for _, ch := range changes {
		if !ch.Changed {
			continue
		}
		dir := filepath.Dir(ch.Path)
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return backups, fmt.Errorf("create dir %s: %w", dir, err)
		}

		mode := os.FileMode(0o644)
		var origUID, origGID = -1, -1
		existed := false
		if info, statErr := os.Lstat(ch.Path); statErr == nil {
			if info.Mode()&os.ModeSymlink != 0 {
				return backups, fmt.Errorf("refusing to overwrite symlink %s", ch.Path)
			}
			existed = true
			mode = info.Mode().Perm()
			if st, ok := info.Sys().(*syscall.Stat_t); ok {
				origUID = int(st.Uid)
				origGID = int(st.Gid)
			}
		} else if !os.IsNotExist(statErr) {
			return backups, statErr
		}

		tmp, err := os.CreateTemp(dir, ".pacbolt-tune-*")
		if err != nil {
			return backups, fmt.Errorf("temp file for %s: %w", ch.Path, err)
		}
		tmpName := tmp.Name()
		if _, err := tmp.WriteString(ch.NewBody); err != nil {
			tmp.Close()
			_ = os.Remove(tmpName)
			return backups, err
		}
		if err := tmp.Chmod(mode); err != nil {
			tmp.Close()
			_ = os.Remove(tmpName)
			return backups, err
		}
		if origUID >= 0 && os.Geteuid() == 0 {
			_ = tmp.Chown(origUID, origGID)
		}
		if err := tmp.Sync(); err != nil {
			tmp.Close()
			_ = os.Remove(tmpName)
			return backups, err
		}
		if err := tmp.Close(); err != nil {
			_ = os.Remove(tmpName)
			return backups, err
		}

		// Validate syntax before touching the live config!
		if vErr := validateTempConfig(ch.Validator, tmpName); vErr != nil {
			_ = os.Remove(tmpName)
			return backups, fmt.Errorf("validation failed for %s: %w", ch.Path, vErr)
		}

		if existed {
			backupPath := fmt.Sprintf("%s.pacbolt-%s.bak", ch.Path, ts)
			bf, bErr := os.OpenFile(backupPath, os.O_WRONLY|os.O_CREATE|os.O_EXCL|syscall.O_NOFOLLOW, mode)
			if bErr != nil {
				_ = os.Remove(tmpName)
				return backups, fmt.Errorf("backup %s: %w", ch.Path, bErr)
			}
			if _, wErr := bf.WriteString(ch.OldBody); wErr != nil {
				bf.Close()
				_ = os.Remove(tmpName)
				return backups, fmt.Errorf("write backup %s: %w", backupPath, wErr)
			}
			if origUID >= 0 && os.Geteuid() == 0 {
				_ = bf.Chown(origUID, origGID)
			}
			if sErr := bf.Sync(); sErr != nil {
				bf.Close()
				_ = os.Remove(tmpName)
				return backups, sErr
			}
			if cErr := bf.Close(); cErr != nil {
				_ = os.Remove(tmpName)
				return backups, cErr
			}
			backups = append(backups, backupPath)
		}

		if err := os.Rename(tmpName, ch.Path); err != nil {
			_ = os.Remove(tmpName)
			return backups, err
		}
		if df, dErr := os.Open(dir); dErr == nil {
			_ = df.Sync()
			_ = df.Close()
		}
	}
	return backups, nil
}

func validateTempConfig(validator, tmpPath string) error {
	switch validator {
	case "pacman-conf":
		if _, err := exec.LookPath("pacman-conf"); err != nil {
			return nil
		}
		out, err := exec.Command("pacman-conf", "--config", tmpPath, "ParallelDownloads").CombinedOutput()
		if err != nil {
			return fmt.Errorf("pacman-conf check: %w (%s)", err, strings.TrimSpace(string(out)))
		}
	case "bash-n":
		if _, err := exec.LookPath("bash"); err != nil {
			return nil
		}
		out, err := exec.Command("bash", "-n", tmpPath).CombinedOutput()
		if err != nil {
			return fmt.Errorf("bash -n syntax check: %w (%s)", err, strings.TrimSpace(string(out)))
		}
	}
	return nil
}

// RenderMakepkgDropIn generates a clean /etc/makepkg.conf.d/99-pacbolt.conf drop-in file.
func RenderMakepkgDropIn(cpus int, withTmpfs, disableDebug, disableLTO, enableCcache bool) (string, []string) {
	if cpus <= 0 {
		cpus = 4
	}
	var b strings.Builder
	var summary []string
	b.WriteString("# Managed by pacbolt (safe drop-in override; remove this file to revert)\n")
	fmt.Fprintf(&b, "MAKEFLAGS=\"-j%d\"\n", cpus)
	summary = append(summary, fmt.Sprintf("Enable parallel builds (MAKEFLAGS=\"-j%d\")", cpus))

	b.WriteString("PKGEXT='.pkg.tar'\n")
	summary = append(summary, "Skip archive compression for local AUR installs (PKGEXT='.pkg.tar')")

	if withTmpfs {
		// Per-user runtime/tmp path prevents shared world-writable /tmp/makepkg collisions.
		b.WriteString("BUILDDIR=\"${XDG_RUNTIME_DIR:-/tmp/makepkg-${USER}}/makepkg\"\n")
		summary = append(summary, "Build AUR packages in per-user RAM tmpfs (BUILDDIR)")
	}
	if disableDebug {
		b.WriteString("OPTIONS+=(!debug)\n")
		summary = append(summary, "Disable -debug symbol package generation (OPTIONS+=(!debug))")
	}
	if disableLTO {
		b.WriteString("OPTIONS+=(!lto)\n")
		summary = append(summary, "Disable LTO for faster AUR linking (OPTIONS+=(!lto))")
	}
	if enableCcache {
		b.WriteString("BUILDENV+=(ccache)\n")
		summary = append(summary, "Enable ccache compiler caching (BUILDENV+=(ccache))")
	}
	return b.String(), summary
}

// PatchPacmanConf updates or inserts ParallelDownloads strictly inside [options]
// using a two-pass match (active key first, then commented `#ParallelDownloads = ...` key)
// so prose comments are never clobbered and duplicate directives are never created.
func PatchPacmanConf(content string, parallel int) (string, []string, error) {
	if parallel < MinParallelDownloads || parallel > MaxParallelDownloads {
		return content, nil, fmt.Errorf("parallel must be in [%d, %d]", MinParallelDownloads, MaxParallelDownloads)
	}
	target := fmt.Sprintf("ParallelDownloads = %d", parallel)
	hasTrailingNL := strings.HasSuffix(content, "\n")
	lines := strings.Split(strings.TrimSuffix(content, "\n"), "\n")

	optStart, optEnd := -1, len(lines)
	inOptions := false
	for i, raw := range lines {
		trimmed := strings.TrimSpace(raw)
		if strings.HasPrefix(trimmed, "[") && strings.HasSuffix(trimmed, "]") {
			if trimmed == "[options]" {
				optStart = i
				inOptions = true
			} else if inOptions {
				optEnd = i
				break
			}
		}
	}
	if optStart < 0 {
		return content, nil, errors.New("missing [options] section in pacman.conf")
	}

	var summary []string

	// Pass 1: find last active ParallelDownloads = ... inside [options].
	activeIdx := -1
	for i := optStart + 1; i < optEnd; i++ {
		trimmed := strings.TrimSpace(lines[i])
		if trimmed == "" || strings.HasPrefix(trimmed, "#") {
			continue
		}
		if k, _, ok := strings.Cut(trimmed, "="); ok && strings.TrimSpace(k) == "ParallelDownloads" {
			activeIdx = i
		}
	}
	if activeIdx >= 0 {
		if strings.TrimSpace(lines[activeIdx]) != target {
			lines[activeIdx] = target
			summary = append(summary, fmt.Sprintf("Set %s", target))
		}
		return joinPreserveNL(lines, hasTrailingNL), summary, nil
	}

	// Pass 2: uncomment `#ParallelDownloads = ...` (must contain `=`, ignoring prose comments).
	for i := optStart + 1; i < optEnd; i++ {
		trimmed := strings.TrimSpace(lines[i])
		if !strings.HasPrefix(trimmed, "#") {
			continue
		}
		body := strings.TrimSpace(strings.TrimLeft(trimmed, "#"))
		if k, _, ok := strings.Cut(body, "="); ok && strings.TrimSpace(k) == "ParallelDownloads" {
			lines[i] = target
			summary = append(summary, fmt.Sprintf("Enable %s", target))
			return joinPreserveNL(lines, hasTrailingNL), summary, nil
		}
	}

	// Pass 3: insert before the end of [options].
	insertAt := optEnd
	for insertAt > optStart+1 && strings.TrimSpace(lines[insertAt-1]) == "" {
		insertAt--
	}
	newLines := make([]string, 0, len(lines)+1)
	newLines = append(newLines, lines[:insertAt]...)
	newLines = append(newLines, target)
	newLines = append(newLines, lines[insertAt:]...)
	summary = append(summary, fmt.Sprintf("Add %s", target))
	return joinPreserveNL(newLines, hasTrailingNL), summary, nil
}

// PatchReflectorConf updates speed-related flags in reflector.conf IN PLACE while
// preserving all user comments and unrelated options (--ipv4, --age, --exclude, etc.).
func PatchReflectorConf(content, countries string) (string, []string) {
	hasTrailingNL := strings.HasSuffix(content, "\n") || content == ""
	rawLines := strings.Split(strings.TrimSuffix(content, "\n"), "\n")

	desired := []struct {
		flag  string
		short string
		val   string
		quote bool
		note  string
	}{
		{flag: "--save", val: "/etc/pacman.d/mirrorlist", note: "Set --save /etc/pacman.d/mirrorlist"},
		{flag: "--protocol", short: "-p", val: "https", note: "Set --protocol https"},
		{flag: "--latest", short: "-l", val: "30", note: "Set --latest 30"},
		{flag: "--number", short: "-n", val: "15", note: "Set --number 15"},
		{flag: "--sort", val: "rate", note: "Set --sort rate"},
	}
	countries = strings.TrimSpace(countries)
	if countries != "" {
		desired = append(desired, struct {
			flag  string
			short string
			val   string
			quote bool
			note  string
		}{flag: "--country", short: "-c", val: countries, quote: true, note: fmt.Sprintf("Set --country %s", countries)})
	}

	var summary []string
	found := map[string]bool{}

	for i, line := range rawLines {
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, "#") {
			continue
		}
		fields := strings.Fields(trimmed)
		if len(fields) == 0 {
			continue
		}
		head, _, _ := strings.Cut(fields[0], "=")
		for _, d := range desired {
			if head == d.flag || (d.short != "" && head == d.short) {
				found[d.flag] = true
				formatted := formatReflectorLine(d.flag, d.val, d.quote)
				if trimmed != formatted {
					rawLines[i] = formatted
					summary = append(summary, d.note)
				}
				break
			}
		}
	}

	for _, d := range desired {
		if !found[d.flag] {
			rawLines = append(rawLines, formatReflectorLine(d.flag, d.val, d.quote))
			summary = append(summary, d.note)
		}
	}

	next := joinPreserveNL(rawLines, hasTrailingNL)
	if next == content {
		return content, nil
	}
	return next, summary
}

func formatReflectorLine(flag, val string, quoteIfSpace bool) string {
	if quoteIfSpace && strings.ContainsAny(val, " \t") {
		escaped := strings.ReplaceAll(val, "'", `'\''`)
		return fmt.Sprintf("%s '%s'", flag, escaped)
	}
	return fmt.Sprintf("%s %s", flag, val)
}

func joinPreserveNL(lines []string, trailingNL bool) string {
	out := strings.Join(lines, "\n")
	if trailingNL {
		out += "\n"
	}
	return out
}

func makeChange(path, oldBody, newBody string, summary []string) Change {
	ch := Change{
		Path:    path,
		Summary: summary,
		OldBody: oldBody,
		NewBody: newBody,
		Changed: oldBody != newBody,
	}
	if ch.Changed {
		ch.Diff = UnifiedDiff(oldBody, newBody, 2)
	}
	return ch
}

// UnifiedDiff produces a real order-preserving LCS unified diff with line numbers and context.
func UnifiedDiff(oldBody, newBody string, ctxLines int) string {
	if oldBody == newBody {
		return ""
	}
	oldLines := splitLinesForDiff(oldBody)
	newLines := splitLinesForDiff(newBody)
	n, m := len(oldLines), len(newLines)

	// Build LCS DP table (config files are small, typically <300 lines).
	dp := make([][]int, n+1)
	for i := range dp {
		dp[i] = make([]int, m+1)
	}
	for i := n - 1; i >= 0; i-- {
		for j := m - 1; j >= 0; j-- {
			if oldLines[i] == newLines[j] {
				dp[i][j] = dp[i+1][j+1] + 1
			} else if dp[i+1][j] >= dp[i][j+1] {
				dp[i][j] = dp[i+1][j]
			} else {
				dp[i][j] = dp[i][j+1]
			}
		}
	}

	type op struct {
		kind byte // ' ', '-', '+'
		text string
		oldL int
		newL int
	}
	var ops []op
	i, j := 0, 0
	for i < n || j < m {
		if i < n && j < m && oldLines[i] == newLines[j] {
			ops = append(ops, op{' ', oldLines[i], i + 1, j + 1})
			i++
			j++
		} else if i < n && (j == m || dp[i+1][j] >= dp[i][j+1]) {
			ops = append(ops, op{'-', oldLines[i], i + 1, j + 1})
			i++
		} else {
			ops = append(ops, op{'+', newLines[j], i + 1, j + 1})
			j++
		}
	}

	// Mark changed ops and ctxLines neighbors to emit compact unified hunks.
	keep := make([]bool, len(ops))
	for idx, o := range ops {
		if o.kind != ' ' {
			lo := idx - ctxLines
			if lo < 0 {
				lo = 0
			}
			hi := idx + ctxLines
			if hi >= len(ops) {
				hi = len(ops) - 1
			}
			for k := lo; k <= hi; k++ {
				keep[k] = true
			}
		}
	}

	var b strings.Builder
	for idx := 0; idx < len(ops); {
		if !keep[idx] {
			idx++
			continue
		}
		start := idx
		oldStart, newStart := ops[start].oldL, ops[start].newL
		oldCnt, newCnt := 0, 0
		for idx < len(ops) && keep[idx] {
			switch ops[idx].kind {
			case ' ':
				oldCnt++
				newCnt++
			case '-':
				oldCnt++
			case '+':
				newCnt++
			}
			idx++
		}
		fmt.Fprintf(&b, "@@ -%d,%d +%d,%d @@\n", oldStart, oldCnt, newStart, newCnt)
		for k := start; k < idx; k++ {
			fmt.Fprintf(&b, "%c%s\n", ops[k].kind, ops[k].text)
		}
	}
	return b.String()
}

func splitLinesForDiff(s string) []string {
	if s == "" {
		return nil
	}
	return strings.Split(strings.TrimSuffix(s, "\n"), "\n")
}
