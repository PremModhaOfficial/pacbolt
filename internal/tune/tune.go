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
	Validator string // "pacman-conf", "bash-n", "reflector-conf", or ""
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
	if err := validateCountriesArg(opts.Countries); err != nil {
		return nil, err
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
		rch := makeChange(opts.ReflectorConfPath, string(body), next, summary)
		rch.Validator = "reflector-conf"
		changes = append(changes, rch)
	} else if !os.IsNotExist(err) {
		return nil, fmt.Errorf("read %s: %w", opts.ReflectorConfPath, err)
	}

	return changes, nil
}

func validateCountriesArg(s string) error {
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c < 0x20 || c == 0x7f || c == '\'' || c == '"' || c == '\\' || c == '#' || c == ';' {
			return fmt.Errorf("--countries contains disallowed character %q", c)
		}
	}
	return nil
}

type stagedChange struct {
	ch       Change
	dir      string
	tmpName  string
	mode     os.FileMode
	origUID  int
	origGID  int
	existed  bool
	backupAt string
}

// Apply is transactional across all changed files:
// Phase 1 preflights Lstat/symlink/ownership checks, stages temp files, and runs ALL validators
// before modifying ANY live file.
// Phase 2 creates O_EXCL|O_NOFOLLOW backups and atomically renames + fsyncs, rolling back on failure.
func Apply(changes []Change) ([]string, error) {
	ts := time.Now().Format("20060102-150405")
	var staged []stagedChange
	cleanupStaged := func() {
		for _, s := range staged {
			if s.tmpName != "" {
				_ = os.Remove(s.tmpName)
			}
		}
	}

	// Phase 1: preflight, stage, and validate EVERY change before touching any live config!
	for _, ch := range changes {
		if !ch.Changed {
			continue
		}
		dir := filepath.Dir(ch.Path)
		if err := os.MkdirAll(dir, 0o755); err != nil {
			cleanupStaged()
			return nil, fmt.Errorf("create dir %s: %w", dir, err)
		}

		sc := stagedChange{
			ch:      ch,
			dir:     dir,
			mode:    0o644,
			origUID: -1,
			origGID: -1,
		}
		if info, statErr := os.Lstat(ch.Path); statErr == nil {
			if info.Mode()&os.ModeSymlink != 0 {
				cleanupStaged()
				return nil, fmt.Errorf("refusing to overwrite symlink %s", ch.Path)
			}
			sc.existed = true
			sc.mode = info.Mode().Perm()
			if st, ok := info.Sys().(*syscall.Stat_t); ok {
				sc.origUID = int(st.Uid)
				sc.origGID = int(st.Gid)
				if os.Geteuid() != 0 && sc.origUID != os.Geteuid() {
					cleanupStaged()
					return nil, fmt.Errorf("cannot preserve ownership (uid %d) on %s as non-root", sc.origUID, ch.Path)
				}
			}
		} else if !os.IsNotExist(statErr) {
			cleanupStaged()
			return nil, statErr
		}

		tmp, err := os.CreateTemp(dir, ".pacbolt-tune-*")
		if err != nil {
			cleanupStaged()
			return nil, fmt.Errorf("temp file for %s: %w", ch.Path, err)
		}
		sc.tmpName = tmp.Name()
		staged = append(staged, sc)
		idx := len(staged) - 1

		if _, err := tmp.WriteString(ch.NewBody); err != nil {
			tmp.Close()
			cleanupStaged()
			return nil, err
		}
		if err := tmp.Chmod(sc.mode); err != nil {
			tmp.Close()
			cleanupStaged()
			return nil, err
		}
		if sc.origUID >= 0 && os.Geteuid() == 0 {
			if err := tmp.Chown(sc.origUID, sc.origGID); err != nil {
				tmp.Close()
				cleanupStaged()
				return nil, fmt.Errorf("chown staged %s: %w", ch.Path, err)
			}
		}
		if err := tmp.Sync(); err != nil {
			tmp.Close()
			cleanupStaged()
			return nil, err
		}
		if err := tmp.Close(); err != nil {
			cleanupStaged()
			return nil, err
		}

		if vErr := validateTempConfig(ch.Validator, staged[idx].tmpName, ch.NewBody); vErr != nil {
			cleanupStaged()
			return nil, fmt.Errorf("validation failed for %s: %w", ch.Path, vErr)
		}
	}

	// Phase 2: write backups and atomically commit all staged files.
	var backups []string
	var committed []stagedChange
	rollback := func() {
		for i := len(committed) - 1; i >= 0; i-- {
			c := committed[i]
			if c.existed && c.backupAt != "" {
				if orig, err := os.ReadFile(c.backupAt); err == nil {
					_ = os.WriteFile(c.ch.Path, orig, c.mode)
				}
			} else if !c.existed {
				_ = os.Remove(c.ch.Path)
			}
		}
	}

	for i := range staged {
		sc := &staged[i]
		if sc.existed {
			backupPath := fmt.Sprintf("%s.pacbolt-%s.bak", sc.ch.Path, ts)
			bf, bErr := os.OpenFile(backupPath, os.O_WRONLY|os.O_CREATE|os.O_EXCL|syscall.O_NOFOLLOW, sc.mode)
			if bErr != nil {
				rollback()
				cleanupStaged()
				return backups, fmt.Errorf("backup %s: %w", sc.ch.Path, bErr)
			}
			if _, wErr := bf.WriteString(sc.ch.OldBody); wErr != nil {
				bf.Close()
				rollback()
				cleanupStaged()
				return backups, fmt.Errorf("write backup %s: %w", backupPath, wErr)
			}
			if sc.origUID >= 0 && os.Geteuid() == 0 {
				if cErr := bf.Chown(sc.origUID, sc.origGID); cErr != nil {
					bf.Close()
					rollback()
					cleanupStaged()
					return backups, fmt.Errorf("chown backup %s: %w", backupPath, cErr)
				}
			}
			if sErr := bf.Sync(); sErr != nil {
				bf.Close()
				rollback()
				cleanupStaged()
				return backups, sErr
			}
			if cErr := bf.Close(); cErr != nil {
				rollback()
				cleanupStaged()
				return backups, cErr
			}
			sc.backupAt = backupPath
			backups = append(backups, backupPath)
		}

		if err := os.Rename(sc.tmpName, sc.ch.Path); err != nil {
			rollback()
			cleanupStaged()
			return backups, err
		}
		sc.tmpName = ""
		committed = append(committed, *sc)

		if df, dErr := os.Open(sc.dir); dErr == nil {
			sErr := df.Sync()
			_ = df.Close()
			if sErr != nil {
				return backups, fmt.Errorf("sync dir %s: %w", sc.dir, sErr)
			}
		}
	}
	return backups, nil
}

func validateTempConfig(validator, tmpPath, body string) error {
	switch validator {
	case "pacman-conf":
		bin, err := exec.LookPath("pacman-conf")
		if err != nil {
			return errors.New("required validator `pacman-conf` not found in PATH")
		}
		out, err := exec.Command(bin, "--config", tmpPath, "ParallelDownloads").CombinedOutput()
		if err != nil {
			return fmt.Errorf("pacman-conf check: %w (%s)", err, strings.TrimSpace(string(out)))
		}
	case "bash-n":
		bin, err := exec.LookPath("bash")
		if err != nil {
			return errors.New("required validator `bash` not found in PATH")
		}
		out, err := exec.Command(bin, "-n", tmpPath).CombinedOutput()
		if err != nil {
			return fmt.Errorf("bash -n syntax check: %w (%s)", err, strings.TrimSpace(string(out)))
		}
	case "reflector-conf":
		// Verify balanced quotes and no raw control chars in every non-comment line.
		for lineNo, raw := range strings.Split(body, "\n") {
			if err := checkBalancedShellLine(raw); err != nil {
				return fmt.Errorf("reflector.conf line %d: %w", lineNo+1, err)
			}
		}
	}
	return nil
}

func checkBalancedShellLine(line string) error {
	inSingle, inDouble, escaped := false, false, false
	for i := 0; i < len(line); i++ {
		c := line[i]
		if c < 0x20 && c != '\t' && c != '\r' {
			return fmt.Errorf("unexpected control character 0x%02x", c)
		}
		if escaped {
			escaped = false
			continue
		}
		if c == '\\' && !inSingle {
			escaped = true
			continue
		}
		if c == '\'' && !inDouble {
			inSingle = !inSingle
			continue
		}
		if c == '"' && !inSingle {
			inDouble = !inDouble
			continue
		}
		if c == '#' && !inSingle && !inDouble {
			break
		}
	}
	if inSingle || inDouble || escaped {
		return errors.New("unclosed quote or trailing escape")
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
// using a two-pass match (active key first, then commented `#ParallelDownloads = ...` key).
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

// PatchReflectorConf updates managed speed flags IN PLACE while preserving ALL user comments,
// inline comments (`--sort age # keep`), and sibling flags on the same line (`--sort age --ipv4`).
func PatchReflectorConf(content, countries string) (string, []string) {
	hasTrailingNL := strings.HasSuffix(content, "\n") || content == ""
	var rawLines []string
	if content != "" {
		rawLines = strings.Split(strings.TrimSuffix(content, "\n"), "\n")
	}

	type desiredFlag struct {
		flag  string
		short string
		val   string
		quote bool
		note  string
	}
	desired := []desiredFlag{
		{flag: "--save", val: "/etc/pacman.d/mirrorlist", note: "Set --save /etc/pacman.d/mirrorlist"},
		{flag: "--protocol", short: "-p", val: "https", note: "Set --protocol https"},
		{flag: "--latest", short: "-l", val: "30", note: "Set --latest 30"},
		{flag: "--number", short: "-n", val: "15", note: "Set --number 15"},
		{flag: "--sort", val: "rate", note: "Set --sort rate"},
	}
	countries = strings.TrimSpace(countries)
	if countries != "" {
		desired = append(desired, desiredFlag{
			flag: "--country", short: "-c", val: countries, quote: true,
			note: fmt.Sprintf("Set --country %s", countries),
		})
	}

	var summary []string
	found := map[string]bool{}

	for i, line := range rawLines {
		codePart, commentPart := splitInlineCommentPart(line)
		tokens := splitReflectorTokens(codePart)
		if len(tokens) == 0 {
			continue
		}
		lineChanged := false
		for ti := 0; ti < len(tokens); ti++ {
			tok := tokens[ti]
			head, _, hasEq := strings.Cut(tok, "=")
			for _, d := range desired {
				if head != d.flag && (d.short == "" || head != d.short) {
					continue
				}
				found[d.flag] = true
				formattedVal := formatReflectorValue(d.val, d.quote)
				if hasEq {
					wantTok := d.flag + "=" + formattedVal
					if tok != wantTok {
						tokens[ti] = wantTok
						lineChanged = true
						summary = append(summary, d.note)
					}
				} else if ti+1 < len(tokens) && !strings.HasPrefix(tokens[ti+1], "-") {
					if tokens[ti] != d.flag || tokens[ti+1] != formattedVal {
						tokens[ti] = d.flag
						tokens[ti+1] = formattedVal
						lineChanged = true
						summary = append(summary, d.note)
					}
					ti++
				} else {
					tokens[ti] = d.flag + " " + formattedVal
					lineChanged = true
					summary = append(summary, d.note)
				}
				break
			}
		}
		if lineChanged {
			rebuilt := strings.Join(tokens, " ")
			if commentPart != "" {
				rebuilt += " " + commentPart
			}
			rawLines[i] = rebuilt
		}
	}

	for _, d := range desired {
		if !found[d.flag] {
			rawLines = append(rawLines, d.flag+" "+formatReflectorValue(d.val, d.quote))
			summary = append(summary, d.note)
		}
	}

	next := joinPreserveNL(rawLines, hasTrailingNL)
	if next == content {
		return content, nil
	}
	return next, summary
}

func formatReflectorValue(val string, quoteIfSpace bool) string {
	if quoteIfSpace && strings.ContainsAny(val, " \t") {
		escaped := strings.ReplaceAll(val, "'", `'\''`)
		return "'" + escaped + "'"
	}
	return val
}

func splitInlineCommentPart(line string) (code, comment string) {
	inSingle, inDouble, escaped := false, false, false
	for i := 0; i < len(line); i++ {
		c := line[i]
		if escaped {
			escaped = false
			continue
		}
		if c == '\\' && !inSingle {
			escaped = true
			continue
		}
		if c == '\'' && !inDouble {
			inSingle = !inSingle
			continue
		}
		if c == '"' && !inSingle {
			inDouble = !inDouble
			continue
		}
		if c == '#' && !inSingle && !inDouble {
			return strings.TrimRight(line[:i], " \t"), strings.TrimSpace(line[i:])
		}
	}
	return line, ""
}

// splitReflectorTokens splits a shell-like line while preserving original quoting on tokens.
func splitReflectorTokens(line string) []string {
	var tokens []string
	var cur strings.Builder
	inSingle, inDouble, escaped := false, false, false
	for i := 0; i < len(line); i++ {
		c := line[i]
		if escaped {
			cur.WriteByte(c)
			escaped = false
			continue
		}
		if c == '\\' && !inSingle {
			cur.WriteByte(c)
			escaped = true
			continue
		}
		if c == '\'' && !inDouble {
			inSingle = !inSingle
			cur.WriteByte(c)
			continue
		}
		if c == '"' && !inSingle {
			inDouble = !inDouble
			cur.WriteByte(c)
			continue
		}
		if (c == ' ' || c == '\t') && !inSingle && !inDouble {
			if cur.Len() > 0 {
				tokens = append(tokens, cur.String())
				cur.Reset()
			}
			continue
		}
		cur.WriteByte(c)
	}
	if cur.Len() > 0 {
		tokens = append(tokens, cur.String())
	}
	return tokens
}

func joinPreserveNL(lines []string, trailingNL bool) string {
	out := strings.Join(lines, "\n")
	if trailingNL && out != "" {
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

// UnifiedDiff produces an order-preserving LCS unified diff with standard hunk headers and context.
func UnifiedDiff(oldBody, newBody string, ctxLines int) string {
	if oldBody == newBody {
		return ""
	}
	oldLines := splitLinesForDiff(oldBody)
	newLines := splitLinesForDiff(newBody)
	n, m := len(oldLines), len(newLines)
	if n*m > 2_000_000 {
		return fmt.Sprintf("@@ -1,%d +1,%d @@\n(file too large for inline LCS diff)\n", n, m)
	}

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
		kind byte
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
		if oldCnt == 0 {
			oldStart = 0
		}
		if newCnt == 0 {
			newStart = 0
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
