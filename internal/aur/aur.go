package aur

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"sync"
	"syscall"
	"time"
)

const (
	RPCURL            = "https://aur.archlinux.org/rpc/v5/info"
	GitBaseURL        = "https://aur.archlinux.org"
	maxRPCBytes       = 16 << 20
	tailBufBytes      = 64 << 10
	perRepoGitTimeout = 60 * time.Second
)

// ResolveRPCURL returns override, PACBOLT_AUR_RPC_URL env var, or default RPCURL.
func ResolveRPCURL(override string) string {
	if s := strings.TrimSpace(override); s != "" {
		return s
	}
	if s := strings.TrimSpace(os.Getenv("PACBOLT_AUR_RPC_URL")); s != "" {
		return s
	}
	return RPCURL
}

// ResolveGitBaseURL returns override, PACBOLT_AUR_GIT_BASE env var, or default GitBaseURL.
func ResolveGitBaseURL(override string) string {
	if s := strings.TrimSpace(override); s != "" {
		return s
	}
	if s := strings.TrimSpace(os.Getenv("PACBOLT_AUR_GIT_BASE")); s != "" {
		return s
	}
	return GitBaseURL
}

// RPCResponse matches AUR RPC v5 /info JSON output.
type RPCResponse struct {
	Version     int       `json:"version"`
	Type        string    `json:"type"`
	ResultCount int       `json:"resultcount"`
	Results     []Package `json:"results"`
	Error       string    `json:"error,omitempty"`
}

// Package describes one AUR package returned by RPC v5.
type Package struct {
	Name        string   `json:"Name"`
	PackageBase string   `json:"PackageBase"`
	Version     string   `json:"Version"`
	Description string   `json:"Description"`
	URL         string   `json:"URL"`
	NumVotes    int      `json:"NumVotes"`
	OutOfDate   *int64   `json:"OutOfDate"`
	Depends     []string `json:"Depends"`
	MakeDepends []string `json:"MakeDepends"`
	CheckDeps   []string `json:"CheckDepends"`
	Provides    []string `json:"Provides"`
}

// ForeignPkg represents a locally installed foreign package from `pacman -Qm`.
type ForeignPkg struct {
	Name    string
	Version string
}

// OutdatedPkg pairs a locally installed package with its newer AUR version.
type OutdatedPkg struct {
	Name             string
	InstalledVersion string
	AURVersion       string
	PackageBase      string
	Depends          []string
	MakeDepends      []string
	CheckDeps        []string
	Provides         []string
	IsVCS            bool
	IsBin            bool
}

// BinAlternative recommends switching a slow source package to a prebuilt -bin package.
type BinAlternative struct {
	InstalledName string
	BinName       string
	BinVersion    string
	BinVotes      int
}

// SyncResult holds paths and previous HEAD commits from SyncRepos.
type SyncResult struct {
	Paths       map[string]string
	PrevCommits map[string]string
	Errors      map[string]error
}

// BuildOptions controls parallel AUR cloning, review, building, and batched installation.
type BuildOptions struct {
	CacheDir           string
	PkgDest            string
	Concurrency        int
	DryRun             bool
	NoInstall          bool
	NoConfirmAUR       bool // explicit opt-in to skip interactive PKGBUILD/diff review
	CheckVCS           bool // when true, include -git/-vcs packages even if AUR RPC version didn't bump
	RPCURL             string
	GitBaseURL         string
	PrecheckedOutdated []OutdatedPkg
	HasPrechecked      bool
	PreSynced          *SyncResult
}

// BuildResult summarizes an AUR build run.
type BuildResult struct {
	Outdated    []OutdatedPkg
	BuiltPkgs   []string // paths to built .pkg.tar* files
	Failed      []BuildFailure
	ClonedRepos int
	Elapsed     time.Duration
}

// BuildFailure records one failed package build.
type BuildFailure struct {
	Name string
	Err  error
}

// ValidatePkgName verifies an Arch package or pkgbase name matches safe grammar
// (no path traversal, no leading '-' or '.', no whitespace or slashes).
func ValidatePkgName(name string) error {
	if name == "" || len(name) > 128 {
		return fmt.Errorf("invalid package name %q", name)
	}
	if name[0] == '-' || name[0] == '.' {
		return fmt.Errorf("package name %q cannot start with %q", name, name[0])
	}
	if strings.Contains(name, "..") {
		return fmt.Errorf("package name %q cannot contain '..'", name)
	}
	for i := 0; i < len(name); i++ {
		c := name[i]
		ok := (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '@' || c == '.' || c == '_' || c == '+' || c == '-'
		if !ok {
			return fmt.Errorf("package name %q contains disallowed char %q", name, c)
		}
	}
	return nil
}

// ListForeign runs `pacman -Qm` and returns installed foreign packages.
func ListForeign(ctx context.Context) ([]ForeignPkg, error) {
	out, err := exec.CommandContext(ctx, "pacman", "-Qm").Output()
	if err != nil {
		if exitErr, ok := err.(*exec.ExitError); ok && exitErr.ExitCode() == 1 && len(bytes.TrimSpace(out)) == 0 {
			return nil, nil
		}
		return nil, err
	}
	return ParseForeignList(string(out)), nil
}

// ParseForeignList parses `pacman -Qm` output lines (`name version`).
func ParseForeignList(output string) []ForeignPkg {
	var out []ForeignPkg
	for _, line := range strings.Split(output, "\n") {
		fields := strings.Fields(line)
		if len(fields) >= 2 {
			out = append(out, ForeignPkg{Name: fields[0], Version: fields[1]})
		}
	}
	return out
}

// FetchInfo queries AUR RPC v5 in concurrent batches (up to 3 in flight) for the given package names.
func FetchInfo(ctx context.Context, rpcURL string, names []string) (map[string]Package, error) {
	rpcURL = ResolveRPCURL(rpcURL)
	res := make(map[string]Package, len(names))
	if len(names) == 0 {
		return res, nil
	}

	const batchSize = 150
	var batches [][]string
	for i := 0; i < len(names); i += batchSize {
		end := i + batchSize
		if end > len(names) {
			end = len(names)
		}
		batches = append(batches, names[i:end])
	}

	client := &http.Client{
		Timeout:       12 * time.Second,
		CheckRedirect: noHTTPSDowngradeRedirect,
	}

	sem := make(chan struct{}, 3)
	var (
		mu       sync.Mutex
		firstErr error
		wg       sync.WaitGroup
	)
	for _, batch := range batches {
		b := batch
		wg.Add(1)
		go func() {
			defer wg.Done()
			sem <- struct{}{}
			defer func() { <-sem }()
			if ctx.Err() != nil {
				return
			}
			pkgs, err := fetchBatch(ctx, client, rpcURL, b)
			mu.Lock()
			defer mu.Unlock()
			if err != nil {
				if firstErr == nil {
					firstErr = err
				}
				return
			}
			for _, p := range pkgs {
				if ValidatePkgName(p.Name) != nil {
					continue
				}
				if p.PackageBase != "" && ValidatePkgName(p.PackageBase) != nil {
					continue
				}
				res[p.Name] = p
			}
		}()
	}
	wg.Wait()
	if firstErr != nil {
		return res, firstErr
	}
	if ctx.Err() != nil {
		return res, ctx.Err()
	}
	return res, nil
}

func fetchBatch(ctx context.Context, client *http.Client, rpcURL string, names []string) ([]Package, error) {
	q := url.Values{}
	for _, n := range names {
		q.Add("arg[]", n)
	}
	sep := "?"
	if strings.Contains(rpcURL, "?") {
		sep = "&"
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, rpcURL+sep+q.Encode(), nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("User-Agent", "pacbolt/0.4")
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	var parsed RPCResponse
	decErr := json.NewDecoder(io.LimitReader(resp.Body, maxRPCBytes)).Decode(&parsed)
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("AUR RPC returned HTTP %s", resp.Status)
	}
	if decErr != nil {
		return nil, fmt.Errorf("decode AUR RPC response: %w", decErr)
	}
	if parsed.Type == "error" && parsed.Error != "" {
		return nil, fmt.Errorf("AUR RPC error: %s", parsed.Error)
	}
	return parsed.Results, nil
}

// CheckOutdated compares local foreign packages against AUR RPC metadata using pure-Go ALPM vercmp.
// Use CheckOutdatedWithVCS when you also want VCS (-git/-vcs) packages flagged for rebuild.
func CheckOutdated(ctx context.Context, foreign []ForeignPkg, rpcURL string) ([]OutdatedPkg, map[string]Package, error) {
	return CheckOutdatedWithVCS(ctx, foreign, rpcURL, false)
}

// CheckOutdatedWithVCS compares local foreign packages against AUR RPC metadata, optionally
// including VCS (-git/-svn/etc.) packages even when RPC version <= installed version.
func CheckOutdatedWithVCS(ctx context.Context, foreign []ForeignPkg, rpcURL string, includeVCS bool) ([]OutdatedPkg, map[string]Package, error) {
	names := make([]string, 0, len(foreign))
	for _, f := range foreign {
		if strings.HasSuffix(f.Name, "-debug") {
			continue
		}
		names = append(names, f.Name)
	}
	info, err := FetchInfo(ctx, rpcURL, names)
	if err != nil {
		return nil, nil, err
	}

	var outdated []OutdatedPkg
	for _, f := range foreign {
		if strings.HasSuffix(f.Name, "-debug") {
			continue
		}
		pkg, ok := info[f.Name]
		if !ok {
			continue
		}
		if strings.TrimSpace(pkg.Version) == "" || strings.HasPrefix(pkg.Version, "-") {
			continue
		}
		base := pkg.PackageBase
		if base == "" {
			base = f.Name
		}
		if ValidatePkgName(base) != nil {
			continue
		}
		isVCS := IsVCSPackage(f.Name) || IsVCSPackage(base)
		if CompareVersions(pkg.Version, f.Version) > 0 || (includeVCS && isVCS) {
			outdated = append(outdated, OutdatedPkg{
				Name:             f.Name,
				InstalledVersion: f.Version,
				AURVersion:       pkg.Version,
				PackageBase:      base,
				Depends:          pkg.Depends,
				MakeDepends:      pkg.MakeDepends,
				CheckDeps:        pkg.CheckDeps,
				Provides:         pkg.Provides,
				IsVCS:            isVCS,
				IsBin:            IsBinPackage(f.Name),
			})
		}
	}
	sort.Slice(outdated, func(i, j int) bool {
		return outdated[i].Name < outdated[j].Name
	})
	return outdated, info, nil
}

// FindBinAlternatives checks if any source-built foreign packages have a -bin equivalent in AUR.
func FindBinAlternatives(ctx context.Context, foreign []ForeignPkg, rpcURL string) ([]BinAlternative, error) {
	installed := make(map[string]bool, len(foreign))
	for _, f := range foreign {
		installed[f.Name] = true
	}

	var candidates []string
	mapping := map[string]string{}
	for _, f := range foreign {
		if IsBinPackage(f.Name) || strings.HasSuffix(f.Name, "-debug") || strings.HasSuffix(f.Name, "-dkms") {
			continue
		}
		base := stripVCSSuffix(f.Name)
		if base == "" {
			continue
		}
		binName := base + "-bin"
		if installed[binName] {
			continue
		}
		if _, dup := mapping[binName]; dup {
			continue
		}
		candidates = append(candidates, binName)
		mapping[binName] = f.Name
	}
	if len(candidates) == 0 {
		return nil, nil
	}

	info, err := FetchInfo(ctx, rpcURL, candidates)
	if err != nil {
		return nil, err
	}
	var alts []BinAlternative
	for binName, pkg := range info {
		if pkg.NumVotes < 5 {
			continue
		}
		if orig, ok := mapping[binName]; ok {
			alts = append(alts, BinAlternative{
				InstalledName: orig,
				BinName:       pkg.Name,
				BinVersion:    pkg.Version,
				BinVotes:      pkg.NumVotes,
			})
		}
	}
	sort.Slice(alts, func(i, j int) bool {
		if alts[i].BinVotes != alts[j].BinVotes {
			return alts[i].BinVotes > alts[j].BinVotes
		}
		return alts[i].InstalledName < alts[j].InstalledName
	})
	return alts, nil
}

// GroupByLayers performs a topological layering of AUR packages based on inter-AUR dependencies
// (Depends, MakeDepends, CheckDeps, and virtual Provides) so independent packages build in parallel.
func GroupByLayers(pkgs []OutdatedPkg) [][]OutdatedPkg {
	byName := make(map[string]OutdatedPkg, len(pkgs))
	remaining := make(map[string]bool, len(pkgs))
	// Map virtual provides -> list of package names providing it.
	providers := map[string][]string{}
	for _, p := range pkgs {
		byName[p.Name] = p
		remaining[p.Name] = true
		providers[p.Name] = append(providers[p.Name], p.Name)
		for _, prov := range p.Provides {
			pn := stripVersionConstraint(prov)
			if pn != "" {
				providers[pn] = append(providers[pn], p.Name)
			}
		}
	}

	hasRemainingDep := func(name string, deps []string) bool {
		for _, dep := range deps {
			depName := stripVersionConstraint(dep)
			for _, provOwner := range providers[depName] {
				if provOwner != name && remaining[provOwner] {
					return true
				}
			}
		}
		return false
	}

	var layers [][]OutdatedPkg
	for len(remaining) > 0 {
		var layer []OutdatedPkg
		for name := range remaining {
			p := byName[name]
			if !hasRemainingDep(name, p.Depends) && !hasRemainingDep(name, p.MakeDepends) && !hasRemainingDep(name, p.CheckDeps) {
				layer = append(layer, p)
			}
		}
		if len(layer) == 0 {
			for name := range remaining {
				layer = append(layer, byName[name])
			}
		}
		sort.Slice(layer, func(i, j int) bool { return layer[i].Name < layer[j].Name })
		for _, p := range layer {
			delete(remaining, p.Name)
		}
		layers = append(layers, layer)
	}
	return layers
}

func hardenedGitArgs(gitBaseURL string, extra ...string) []string {
	args := []string{
		"-c", "protocol.allow=never",
		"-c", "core.hooksPath=/dev/null",
		"-c", "http.lowSpeedLimit=1024",
		"-c", "http.lowSpeedTime=30",
	}
	switch {
	case strings.HasPrefix(gitBaseURL, "https://"):
		args = append(args, "-c", "protocol.https.allow=always")
	case strings.HasPrefix(gitBaseURL, "http://"):
		args = append(args, "-c", "protocol.http.allow=always")
	case filepath.IsAbs(gitBaseURL) || strings.HasPrefix(gitBaseURL, "file://"):
		args = append(args, "-c", "protocol.file.allow=always")
	}
	return append(args, extra...)
}

func runHardenedGit(ctx context.Context, gitBaseURL string, args ...string) ([]byte, error) {
	tctx, cancel := context.WithTimeout(ctx, perRepoGitTimeout)
	defer cancel()
	cmd := exec.CommandContext(tctx, "git", hardenedGitArgs(gitBaseURL, args...)...)
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Cancel = func() error {
		if cmd.Process != nil {
			return syscall.Kill(-cmd.Process.Pid, syscall.SIGTERM)
		}
		return nil
	}
	cmd.WaitDelay = 3 * time.Second
	return cmd.CombinedOutput()
}

// SyncRepos concurrently shallow-clones or fetch+resets AUR PKGBUILD repositories safely.
func SyncRepos(ctx context.Context, pkgs []OutdatedPkg, cacheDir, gitBaseURL string, concurrency int) SyncResult {
	res := SyncResult{
		Paths:       map[string]string{},
		PrevCommits: map[string]string{},
		Errors:      map[string]error{},
	}
	gitBaseURL = ResolveGitBaseURL(gitBaseURL)
	if concurrency <= 0 {
		concurrency = 8
	}
	cleanCache := filepath.Clean(cacheDir)
	if err := os.MkdirAll(cleanCache, 0o700); err != nil {
		res.Errors["_cache"] = fmt.Errorf("create AUR cache dir %s: %w", cleanCache, err)
		return res
	}

	bases := map[string]bool{}
	var baseList []string
	for _, p := range pkgs {
		base := p.PackageBase
		if base == "" {
			base = p.Name
		}
		if !bases[base] {
			bases[base] = true
			baseList = append(baseList, base)
		}
	}

	var mu sync.Mutex
	jobs := make(chan string, len(baseList))
	for _, b := range baseList {
		jobs <- b
	}
	close(jobs)

	workers := concurrency
	if workers > len(baseList) {
		workers = len(baseList)
	}
	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for base := range jobs {
				if ctx.Err() != nil {
					return
				}
				if err := ValidatePkgName(base); err != nil {
					mu.Lock()
					res.Errors[base] = err
					mu.Unlock()
					continue
				}
				dir := filepath.Join(cleanCache, base)
				rel, relErr := filepath.Rel(cleanCache, dir)
				if relErr != nil || rel == "." || strings.HasPrefix(rel, "..") || strings.Contains(rel, string(filepath.Separator)) {
					mu.Lock()
					res.Errors[base] = fmt.Errorf("unsafe repo path %q for %q", dir, base)
					mu.Unlock()
					continue
				}
				repoURL := strings.TrimRight(gitBaseURL, "/") + "/" + base + ".git"

				prevCommit, err := syncOneRepo(ctx, gitBaseURL, repoURL, dir)
				mu.Lock()
				if err != nil {
					res.Errors[base] = err
				} else {
					res.Paths[base] = dir
					if prevCommit != "" {
						res.PrevCommits[base] = prevCommit
					}
				}
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	return res
}

func syncOneRepo(ctx context.Context, gitBaseURL, repoURL, dir string) (prevCommit string, err error) {
	if _, statErr := os.Stat(filepath.Join(dir, ".git")); statErr == nil {
		if out, hErr := runHardenedGit(ctx, gitBaseURL, "-C", dir, "rev-parse", "HEAD"); hErr == nil {
			prevCommit = strings.TrimSpace(string(out))
		}
		if _, fErr := runHardenedGit(ctx, gitBaseURL, "-C", dir, "fetch", "--depth=1", "--quiet", "--", repoURL, "HEAD"); fErr == nil {
			if _, rErr := runHardenedGit(ctx, gitBaseURL, "-C", dir, "reset", "--hard", "--quiet", "FETCH_HEAD"); rErr == nil {
				// Clean untracked artifacts left over from previous builds that could collide.
				_, _ = runHardenedGit(ctx, gitBaseURL, "-C", dir, "clean", "-fdq")
				return prevCommit, nil
			}
		}
		_ = os.RemoveAll(dir)
		prevCommit = ""
	} else {
		_ = os.RemoveAll(dir)
	}

	if out, cErr := runHardenedGit(ctx, gitBaseURL, "clone", "--depth=1", "--quiet", "--", repoURL, dir); cErr != nil {
		return "", fmt.Errorf("git clone %s: %w (%s)", repoURL, cErr, strings.TrimSpace(string(out)))
	}
	return prevCommit, nil
}

// DefaultCacheDirs returns safe user-scoped cache and package output directories.
func DefaultCacheDirs() (aurDir, pkgDest string, err error) {
	base, err := os.UserCacheDir()
	if err != nil {
		return "", "", fmt.Errorf("resolve user cache dir: %w", err)
	}
	if strings.TrimSpace(base) == "" {
		return "", "", errors.New("resolved empty user cache dir")
	}
	return filepath.Join(base, "pacbolt", "aur"), filepath.Join(base, "pacbolt", "aur-pkgs"), nil
}

// Run checks outdated AUR packages, fetches PKGBUILDs concurrently, requires full review of
// PKGBUILD + *.install + tracked files (unless NoConfirmAUR), installs official-repo deps once,
// drops sudo tickets before every untrusted makepkg call, prefetches sources concurrently,
// builds independent packages concurrently into private per-run PKGDESTs, and installs each layer.
func Run(ctx context.Context, opts BuildOptions) (BuildResult, error) {
	start := time.Now()
	var res BuildResult

	if os.Geteuid() == 0 && !opts.DryRun {
		return res, errors.New("do not run AUR builds as root; makepkg refuses root (pacbolt calls sudo only for pacman)")
	}

	if opts.CacheDir == "" || opts.PkgDest == "" {
		defAur, defPkg, err := DefaultCacheDirs()
		if err != nil {
			return res, err
		}
		if opts.CacheDir == "" {
			opts.CacheDir = defAur
		}
		if opts.PkgDest == "" {
			opts.PkgDest = defPkg
		}
	}
	if opts.Concurrency <= 0 {
		opts.Concurrency = 4
	}
	rpcURL := ResolveRPCURL(opts.RPCURL)
	gitBase := ResolveGitBaseURL(opts.GitBaseURL)

	var outdated []OutdatedPkg
	if opts.HasPrechecked {
		outdated = opts.PrecheckedOutdated
	} else {
		foreign, err := ListForeign(ctx)
		if err != nil {
			return res, fmt.Errorf("list foreign packages: %w", err)
		}
		if len(foreign) == 0 {
			fmt.Println("==> [AUR] No foreign packages installed.")
			res.Elapsed = time.Since(start)
			return res, nil
		}
		fmt.Printf("==> [AUR] Checking %d foreign packages via batched RPC v5...\n", len(foreign))
		var cErr error
		outdated, _, cErr = CheckOutdatedWithVCS(ctx, foreign, rpcURL, opts.CheckVCS)
		if cErr != nil {
			return res, fmt.Errorf("check AUR updates: %w", cErr)
		}
	}
	res.Outdated = outdated

	if len(outdated) == 0 {
		fmt.Println("==> [AUR] All AUR packages are up to date.")
		res.Elapsed = time.Since(start)
		return res, nil
	}

	fmt.Printf("==> [AUR] %d outdated package(s):\n", len(outdated))
	for _, p := range outdated {
		tag := "src"
		if p.IsBin {
			tag = "bin"
		} else if p.IsVCS {
			tag = "vcs"
		}
		fmt.Printf("    %-28s %-18s -> %-18s [%s]\n", p.Name, p.InstalledVersion, p.AURVersion, tag)
	}

	if opts.DryRun {
		res.Elapsed = time.Since(start)
		return res, nil
	}

	var synced SyncResult
	if opts.PreSynced != nil {
		synced = *opts.PreSynced
	} else {
		fmt.Printf("==> [AUR] Syncing PKGBUILDs concurrently (shallow clones -> %s)...\n", opts.CacheDir)
		syncCtx, cancelSync := context.WithTimeout(ctx, 3*time.Minute)
		synced = SyncRepos(syncCtx, outdated, opts.CacheDir, gitBase, max(opts.Concurrency, 6))
		cancelSync()
	}
	res.ClonedRepos = len(synced.Paths)

	// Map each PackageBase to all wanted installed pkgnames from it.
	wantedByBase := map[string]map[string]bool{}
	for _, p := range outdated {
		if wantedByBase[p.PackageBase] == nil {
			wantedByBase[p.PackageBase] = map[string]bool{}
		}
		wantedByBase[p.PackageBase][p.Name] = true
	}

	// Track failed package names (including all sibling split names of sync-failed bases!).
	failedPkgs := map[string]bool{}
	for base, e := range synced.Errors {
		res.Failed = append(res.Failed, BuildFailure{Name: base, Err: e})
		for pkgName := range wantedByBase[base] {
			failedPkgs[pkgName] = true
		}
	}

	// Security gate: display FULL PKGBUILD + *.install + tracked files/diffs BEFORE any makepkg runs.
	approvedBases := map[string]bool{}
	if opts.NoConfirmAUR {
		for base := range synced.Paths {
			approvedBases[base] = true
		}
	} else {
		approved, err := reviewPKGBUILDs(ctx, gitBase, outdated, synced)
		if err != nil {
			return res, err
		}
		approvedBases = approved
	}

	if len(approvedBases) == 0 {
		fmt.Println("==> [AUR] No packages approved for build.")
		res.Elapsed = time.Since(start)
		return res, nil
	}

	if err := os.MkdirAll(opts.PkgDest, 0o700); err != nil {
		return res, fmt.Errorf("create PKGDEST %s: %w", opts.PkgDest, err)
	}
	srcDestRoot := filepath.Join(opts.CacheDir, "srcdest")
	if err := os.MkdirAll(srcDestRoot, 0o700); err != nil {
		return res, fmt.Errorf("create SRCDEST root %s: %w", srcDestRoot, err)
	}

	// Install ALL missing official-repo dependencies ONCE across all approved packages
	// (avoids per-layer pacman -T / sudo password prompts and includes split-package deps!).
	if !opts.NoInstall {
		var approvedPkgs []OutdatedPkg
		for _, p := range outdated {
			if approvedBases[p.PackageBase] && !failedPkgs[p.Name] {
				approvedPkgs = append(approvedPkgs, p)
			}
		}
		if depErr := installMissingRepoDeps(ctx, approvedPkgs, outdated); depErr != nil {
			return res, fmt.Errorf("install official-repo dependencies for AUR: %w", depErr)
		}
	}

	// Drop any warm sudo timestamp IMMEDIATELY before running untrusted makepkg (--verifysource / build)!
	if err := dropSudoTicket(ctx); err != nil {
		return res, err
	}

	// Start concurrent source prefetch across ALL approved bases immediately so network
	// fetches for layer N+1 overlap with compilation of layer N!
	approvedBaseList := make([]string, 0, len(approvedBases))
	for b := range approvedBases {
		if _, ok := synced.Paths[b]; ok {
			approvedBaseList = append(approvedBaseList, b)
		}
	}
	sort.Strings(approvedBaseList)
	prefetchDone := startBackgroundPrefetch(ctx, approvedBaseList, synced.Paths, srcDestRoot, opts.PkgDest, max(opts.Concurrency, 4))

	layers := GroupByLayers(outdated)
	builtBases := map[string]bool{}

	for li, layer := range layers {
		var toBuild []OutdatedPkg
		for _, p := range layer {
			if hasFailedDep(p, failedPkgs) {
				res.Failed = append(res.Failed, BuildFailure{Name: p.Name, Err: errors.New("skipped due to failed AUR dependency")})
				for sib := range wantedByBase[p.PackageBase] {
					failedPkgs[sib] = true
				}
				continue
			}
			base := p.PackageBase
			if !approvedBases[base] || builtBases[base] {
				continue
			}
			if _, ok := synced.Paths[base]; !ok {
				continue
			}
			builtBases[base] = true
			toBuild = append(toBuild, p)
		}
		if len(toBuild) == 0 {
			continue
		}

		// Ensure sudo ticket is cold before every layer's untrusted makepkg builds (crucial after layer N's `sudo pacman -U`!).
		if li > 0 {
			if err := dropSudoTicket(ctx); err != nil {
				return res, err
			}
		}

		buildWorkers := opts.Concurrency
		if buildWorkers > len(toBuild) {
			buildWorkers = len(toBuild)
		}
		if cpus := runtime.NumCPU(); buildWorkers > cpus {
			buildWorkers = cpus
		}
		if buildWorkers < 1 {
			buildWorkers = 1
		}
		fmt.Printf("==> [AUR] Layer %d/%d: building %d package base(s) (workers=%d)...\n",
			li+1, len(layers), len(toBuild), buildWorkers)

		layerFiles, layerFails := buildLayerParallel(ctx, toBuild, synced.Paths, wantedByBase, prefetchDone, srcDestRoot, opts.PkgDest, buildWorkers)
		for _, bf := range layerFails {
			res.Failed = append(res.Failed, bf)
			failedPkgs[bf.Name] = true
			for _, p := range toBuild {
				if p.Name == bf.Name || p.PackageBase == bf.Name {
					for sib := range wantedByBase[p.PackageBase] {
						failedPkgs[sib] = true
					}
				}
			}
			fmt.Printf("    [FAIL] %s: %v\n", bf.Name, bf.Err)
		}
		res.BuiltPkgs = append(res.BuiltPkgs, layerFiles...)

		if len(layerFiles) > 0 && !opts.NoInstall {
			fmt.Printf("==> [AUR] Installing %d built package(s) from layer %d in a single pacman -U transaction...\n", len(layerFiles), li+1)
			args := append([]string{"-U", "--needed", "--"}, layerFiles...)
			if err := runInteractiveSudoPacman(ctx, args); err != nil {
				return res, fmt.Errorf("batched pacman -U failed: %w", err)
			}
		}
	}

	res.BuiltPkgs = uniqueStrings(res.BuiltPkgs)
	if len(res.BuiltPkgs) > 0 && opts.NoInstall {
		fmt.Printf("==> [AUR] Built %d package(s) ready in %s (--no-install)\n", len(res.BuiltPkgs), opts.PkgDest)
	}
	res.Elapsed = time.Since(start)
	return res, nil
}

func dropSudoTicket(ctx context.Context) error {
	if _, err := exec.LookPath("sudo"); err != nil {
		return nil
	}
	if err := exec.CommandContext(ctx, "sudo", "-k").Run(); err != nil {
		return fmt.Errorf("failed to invalidate sudo timestamp before untrusted AUR build: %w", err)
	}
	return nil
}

func runInteractiveSudoPacman(ctx context.Context, pacmanArgs []string) error {
	cmd := exec.CommandContext(ctx, "sudo", append([]string{"pacman"}, pacmanArgs...)...)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	// Forward SIGINT cleanly so pacman releases db.lck gracefully rather than SIGKILLing sudo.
	cmd.Cancel = func() error {
		if cmd.Process != nil {
			return cmd.Process.Signal(os.Interrupt)
		}
		return nil
	}
	cmd.WaitDelay = 10 * time.Second
	return cmd.Run()
}

func reviewPKGBUILDs(ctx context.Context, gitBase string, outdated []OutdatedPkg, synced SyncResult) (map[string]bool, error) {
	approved := map[string]bool{}
	seen := map[string]bool{}
	reader := bufio.NewReader(os.Stdin)

	for _, p := range outdated {
		base := p.PackageBase
		if seen[base] {
			continue
		}
		seen[base] = true
		dir, ok := synced.Paths[base]
		if !ok {
			continue
		}

		fmt.Printf("\n================ PKGBUILD Review: %s (%s -> %s) ================\n", base, p.InstalledVersion, p.AURVersion)
		shownFull := false
		if prev := synced.PrevCommits[base]; prev != "" {
			out, err := runHardenedGit(ctx, gitBase, "-C", dir, "diff", "--no-ext-diff", prev+"..HEAD", "--", ".")
			if err == nil && len(bytes.TrimSpace(out)) > 0 {
				fmt.Println(sanitizeTerminalOutput(string(out)))
				shownFull = true
			} else {
				fmt.Println("(Showing full repository files: no diff or commit history rewritten)")
			}
		}
		if !shownFull {
			if err := displayRepoFiles(ctx, gitBase, dir); err != nil {
				return approved, fmt.Errorf("failed to display files for review of %s: %w", base, err)
			}
		}

		fmt.Printf("Approve building %s? [y/N/q(uit)]: ", base)
		line, err := reader.ReadString('\n')
		if err != nil && len(line) == 0 {
			return approved, errors.New("aborted PKGBUILD review (non-interactive stdin; pass --noconfirm-aur to opt out of review)")
		}
		ans := strings.ToLower(strings.TrimSpace(line))
		switch ans {
		case "y", "yes":
			approved[base] = true
		case "q", "quit":
			return approved, errors.New("cancelled by user during PKGBUILD review")
		default:
			fmt.Printf("    Skipped %s\n", base)
		}
	}
	return approved, nil
}

func displayRepoFiles(ctx context.Context, gitBase, dir string) error {
	out, err := runHardenedGit(ctx, gitBase, "-C", dir, "ls-files")
	if err != nil {
		return err
	}
	files := strings.Split(strings.TrimSpace(string(out)), "\n")
	if len(files) == 0 {
		return errors.New("repository contains no tracked files")
	}
	for _, rel := range files {
		rel = strings.TrimSpace(rel)
		if rel == "" || rel == ".SRCINFO" || rel == ".gitignore" {
			continue
		}
		p := filepath.Join(dir, rel)
		info, sErr := os.Lstat(p)
		if sErr != nil {
			return sErr
		}
		fmt.Printf("\n--- %s ---\n", rel)
		if info.Mode()&os.ModeSymlink != 0 {
			target, _ := os.Readlink(p)
			fmt.Printf("[symlink -> %s]\n", sanitizeTerminalOutput(target))
			continue
		}
		body, rErr := os.ReadFile(p)
		if rErr != nil {
			return rErr
		}
		fmt.Println(sanitizeTerminalOutput(string(body)))
	}
	return nil
}

// sanitizeTerminalOutput strips ANSI/control escapes (except \n and \t) so malicious PKGBUILDs
// cannot spoof or hide lines during review.
func sanitizeTerminalOutput(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c == 0x1b {
			// Skip ANSI CSI sequence if present.
			if i+1 < len(s) && s[i+1] == '[' {
				i += 2
				for i < len(s) && !(s[i] >= '@' && s[i] <= '~') {
					i++
				}
			}
			continue
		}
		if c < 0x20 && c != '\n' && c != '\t' {
			continue
		}
		if c == 0x7f {
			continue
		}
		b.WriteByte(c)
	}
	return b.String()
}

func installMissingRepoDeps(ctx context.Context, approved []OutdatedPkg, allAUR []OutdatedPkg) error {
	aurSet := map[string]bool{}
	for _, p := range allAUR {
		aurSet[p.Name] = true
		for _, prov := range p.Provides {
			if pn := stripVersionConstraint(prov); pn != "" {
				aurSet[pn] = true
			}
		}
	}
	var depSpecs []string
	seen := map[string]bool{}
	for _, p := range approved {
		for _, list := range [][]string{p.Depends, p.MakeDepends, p.CheckDeps} {
			for _, d := range list {
				d = strings.TrimSpace(d)
				if d == "" || strings.HasPrefix(d, "-") {
					continue
				}
				name := stripVersionConstraint(d)
				if aurSet[name] || seen[d] {
					continue
				}
				seen[d] = true
				depSpecs = append(depSpecs, d)
			}
		}
	}
	if len(depSpecs) == 0 {
		return nil
	}
	out, _ := exec.CommandContext(ctx, "pacman", append([]string{"-T", "--"}, depSpecs...)...).Output()
	var missing []string
	for _, line := range strings.Split(strings.TrimSpace(string(out)), "\n") {
		tok := stripVersionConstraint(strings.TrimSpace(line))
		if tok != "" && !strings.HasPrefix(tok, "-") && !aurSet[tok] {
			missing = append(missing, tok)
		}
	}
	missing = uniqueStrings(missing)
	if len(missing) == 0 {
		return nil
	}
	fmt.Printf("==> [AUR] Installing %d missing official-repo dependency(ies): %s\n", len(missing), strings.Join(missing, " "))
	return runInteractiveSudoPacman(ctx, append([]string{"-S", "--asdeps", "--needed", "--"}, missing...))
}

func startBackgroundPrefetch(ctx context.Context, bases []string, repoPaths map[string]string, srcDestRoot, pkgDest string, concurrency int) map[string]<-chan struct{} {
	doneMap := make(map[string]chan struct{}, len(bases))
	roMap := make(map[string]<-chan struct{}, len(bases))
	for _, b := range bases {
		ch := make(chan struct{})
		doneMap[b] = ch
		roMap[b] = ch
	}
	if len(bases) == 0 {
		return roMap
	}
	if concurrency <= 0 {
		concurrency = 4
	}
	jobs := make(chan string, len(bases))
	for _, b := range bases {
		jobs <- b
	}
	close(jobs)

	workers := concurrency
	if workers > len(bases) {
		workers = len(bases)
	}
	for i := 0; i < workers; i++ {
		go func() {
			for base := range jobs {
				func() {
					defer close(doneMap[base])
					if ctx.Err() != nil {
						return
					}
					dir := repoPaths[base]
					if dir == "" {
						return
					}
					perBaseSrc := filepath.Join(srcDestRoot, base)
					_ = os.MkdirAll(perBaseSrc, 0o700)
					cmd := exec.CommandContext(ctx, "makepkg", "--verifysource", "--nodeps", "--noconfirm")
					cmd.Dir = dir
					cmd.Env = append(os.Environ(), "SRCDEST="+perBaseSrc, "PKGDEST="+pkgDest, "PKGEXT=.pkg.tar")
					cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
					cmd.Cancel = func() error {
						if cmd.Process != nil {
							return syscall.Kill(-cmd.Process.Pid, syscall.SIGTERM)
						}
						return nil
					}
					cmd.WaitDelay = 5 * time.Second
					_ = cmd.Run()
				}()
			}
		}()
	}
	return roMap
}

func buildLayerParallel(
	ctx context.Context,
	toBuild []OutdatedPkg,
	repoPaths map[string]string,
	wantedByBase map[string]map[string]bool,
	prefetchDone map[string]<-chan struct{},
	srcDestRoot string,
	pkgDestRoot string,
	workers int,
) ([]string, []BuildFailure) {
	var (
		mu       sync.Mutex
		allFiles []string
		fails    []BuildFailure
	)
	jobs := make(chan OutdatedPkg, len(toBuild))
	for _, p := range toBuild {
		jobs <- p
	}
	close(jobs)

	// Distribute CPU cores evenly across workers without leaving remainder cores idle.
	cpus := runtime.NumCPU()
	baseJobs := cpus / workers
	if baseJobs < 1 {
		baseJobs = 1
	}
	remJobs := cpus % workers

	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		workerMakeJobs := baseJobs
		if i < remJobs {
			workerMakeJobs++
		}
		wg.Add(1)
		go func(makeJobs int) {
			defer wg.Done()
			for p := range jobs {
				if ctx.Err() != nil {
					return
				}
				if ch, ok := prefetchDone[p.PackageBase]; ok {
					select {
					case <-ch:
					case <-ctx.Done():
						return
					}
				}
				dir := repoPaths[p.PackageBase]
				wanted := wantedByBase[p.PackageBase]
				perBaseSrc := filepath.Join(srcDestRoot, p.PackageBase)
				files, err := buildOne(ctx, dir, perBaseSrc, pkgDestRoot, p.PackageBase, wanted, makeJobs, workers == 1)
				mu.Lock()
				if err != nil {
					fails = append(fails, BuildFailure{Name: p.Name, Err: err})
				} else {
					allFiles = append(allFiles, files...)
					fmt.Printf("    [OK]   %s (%d pkg file(s))\n", p.Name, len(files))
				}
				mu.Unlock()
			}
		}(workerMakeJobs)
	}
	wg.Wait()
	return uniqueStrings(allFiles), fails
}

// tailBuffer is a bounded, concurrency-safe ring buffer that retains only the last `limit` bytes
// of verbose makepkg output so parallel builds cannot exhaust RAM.
type tailBuffer struct {
	mu    sync.Mutex
	buf   []byte
	limit int
}

func newTailBuffer(limit int) *tailBuffer {
	return &tailBuffer{limit: limit}
}

func (t *tailBuffer) Write(p []byte) (int, error) {
	t.mu.Lock()
	defer t.mu.Unlock()
	if len(p) >= t.limit {
		t.buf = append(t.buf[:0], p[len(p)-t.limit:]...)
		return len(p), nil
	}
	if len(t.buf)+len(p) > t.limit {
		drop := len(t.buf) + len(p) - t.limit
		copy(t.buf, t.buf[drop:])
		t.buf = t.buf[:len(t.buf)-drop]
	}
	t.buf = append(t.buf, p...)
	return len(p), nil
}

func (t *tailBuffer) String() string {
	t.mu.Lock()
	defer t.mu.Unlock()
	return string(t.buf)
}

func buildOne(ctx context.Context, dir, perBaseSrc, pkgDestRoot, pkgBase string, wanted map[string]bool, makeJobs int, streamOutput bool) ([]string, error) {
	_ = os.MkdirAll(perBaseSrc, 0o700)
	// Build into a fresh private per-run directory so earlier untrusted builds or stale
	// same-version files in a shared PKGDEST can NEVER poison or symlink-hijack outputs!
	runDest, err := os.MkdirTemp(pkgDestRoot, "run-"+pkgBase+"-*")
	if err != nil {
		return nil, fmt.Errorf("create private PKGDEST: %w", err)
	}
	if err := os.Chmod(runDest, 0o700); err != nil {
		_ = os.RemoveAll(runDest)
		return nil, err
	}

	cleanDest := filepath.Clean(runDest)
	env := append(os.Environ(),
		"SRCDEST="+perBaseSrc,
		"PKGDEST="+cleanDest,
		"PKGEXT=.pkg.tar",
		fmt.Sprintf("MAKEFLAGS=-j%d", makeJobs),
	)

	cmd := exec.CommandContext(ctx, "makepkg", "--noconfirm")
	cmd.Dir = dir
	cmd.Env = env
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.Cancel = func() error {
		if cmd.Process != nil {
			return syscall.Kill(-cmd.Process.Pid, syscall.SIGTERM)
		}
		return nil
	}
	cmd.WaitDelay = 5 * time.Second

	var tail *tailBuffer
	if streamOutput {
		cmd.Stdout = os.Stdout
		cmd.Stderr = os.Stderr
	} else {
		tail = newTailBuffer(tailBufBytes)
		cmd.Stdout = tail
		cmd.Stderr = tail
	}

	if err := cmd.Run(); err != nil {
		var exitErr *exec.ExitError
		if !(errors.As(err, &exitErr) && exitErr.ExitCode() == 13) {
			msg := ""
			if tail != nil {
				s := strings.TrimSpace(tail.String())
				if len(s) > 600 {
					s = s[len(s)-600:]
				}
				msg = s
			}
			_ = os.RemoveAll(runDest)
			if msg != "" {
				return nil, fmt.Errorf("%w: %s", err, msg)
			}
			return nil, err
		}
	}

	files, err := listBuiltMatchingPackages(ctx, dir, cleanDest, wanted, env)
	if err != nil {
		_ = os.RemoveAll(runDest)
		return nil, err
	}
	if len(files) == 0 {
		_ = os.RemoveAll(runDest)
		return nil, fmt.Errorf("makepkg succeeded but produced 0 matching packages in %s", cleanDest)
	}
	return files, nil
}

func listBuiltMatchingPackages(ctx context.Context, dir, cleanDest string, wanted map[string]bool, env []string) ([]string, error) {
	cmdList := exec.CommandContext(ctx, "makepkg", "--packagelist")
	cmdList.Dir = dir
	cmdList.Env = env
	listOut, err := cmdList.Output()
	if err != nil {
		return nil, fmt.Errorf("makepkg --packagelist: %w", err)
	}
	return FilterBuiltPackageFiles(string(listOut), cleanDest, wanted), nil
}

// FilterBuiltPackageFiles validates paths returned by `makepkg --packagelist`:
// uses Lstat (rejects symlinks), verifies UID ownership and containment inside cleanDest,
// rejects empty wanted sets, and filters by exact parsed pkgname (avoiding split-pkg bloat
// and avoiding false-positive "-debug-" drops).
func FilterBuiltPackageFiles(packagelistOutput, cleanDest string, wanted map[string]bool) []string {
	if len(wanted) == 0 {
		return nil
	}
	euid := os.Geteuid()
	var files []string
	for _, line := range strings.Split(strings.TrimSpace(packagelistOutput), "\n") {
		p := filepath.Clean(strings.TrimSpace(line))
		if p == "" || filepath.Dir(p) != cleanDest {
			continue
		}
		base := filepath.Base(p)
		if !strings.Contains(base, ".pkg.tar") {
			continue
		}
		pkgName := ParsePkgNameFromFilename(base)
		if pkgName == "" || strings.HasSuffix(pkgName, "-debug") {
			continue
		}
		if !wanted[pkgName] {
			continue
		}
		info, statErr := os.Lstat(p)
		if statErr != nil || !info.Mode().IsRegular() {
			continue
		}
		if st, ok := info.Sys().(*syscall.Stat_t); ok && int(st.Uid) != euid {
			continue
		}
		files = append(files, p)
	}
	return files
}

// ParsePkgNameFromFilename extracts <pkgname> from "<pkgname>-<pkgver>-<pkgrel>-<arch>.pkg.tar*".
func ParsePkgNameFromFilename(filename string) string {
	idx := strings.LastIndex(filename, ".pkg.tar")
	if idx <= 0 {
		return ""
	}
	stem := filename[:idx]
	for i := 0; i < 3; i++ {
		last := strings.LastIndexByte(stem, '-')
		if last <= 0 {
			return ""
		}
		stem = stem[:last]
	}
	return stem
}

func hasFailedDep(p OutdatedPkg, failed map[string]bool) bool {
	for _, list := range [][]string{p.Depends, p.MakeDepends, p.CheckDeps} {
		for _, d := range list {
			if failed[stripVersionConstraint(d)] {
				return true
			}
		}
	}
	return false
}

// CompareVersions implements libalpm's exact `alpm_pkg_vercmp` algorithm in pure Go
// (zero subprocess forks, handles epochs, pkgrel, separator-run lengths, and alternating alpha/numeric segments).
func CompareVersions(a, b string) int {
	if a == b {
		return 0
	}
	ea, va, ra := splitEVR(a)
	eb, vb, rb := splitEVR(b)

	if c := rpmvercmp(ea, eb); c != 0 {
		return c
	}
	if c := rpmvercmp(va, vb); c != 0 {
		return c
	}
	if ra != "" && rb != "" {
		return rpmvercmp(ra, rb)
	}
	return 0
}

func splitEVR(evr string) (epoch, ver, rel string) {
	epoch = "0"
	if colon := strings.IndexByte(evr, ':'); colon >= 0 {
		if colon > 0 {
			epoch = evr[:colon]
		}
		evr = evr[colon+1:]
	}
	if dash := strings.LastIndexByte(evr, '-'); dash >= 0 {
		ver = evr[:dash]
		rel = evr[dash+1:]
	} else {
		ver = evr
	}
	return epoch, ver, rel
}

// rpmvercmp matches libalpm's exact rpmvercmp rules including separator-run length comparison.
func rpmvercmp(a, b string) int {
	if a == b {
		return 0
	}
	ia, ib := 0, 0
	na, nb := len(a), len(b)

	for ia < na && ib < nb {
		sepStartA, sepStartB := ia, ib
		for ia < na && !isAlnum(a[ia]) {
			ia++
		}
		for ib < nb && !isAlnum(b[ib]) {
			ib++
		}
		// Match libalpm: if separator runs differ in length before next segment, longer run wins.
		if (ia - sepStartA) != (ib - sepStartB) {
			if (ia - sepStartA) < (ib - sepStartB) {
				return -1
			}
			return 1
		}
		if ia >= na || ib >= nb {
			break
		}

		isNumA := isDigit(a[ia])
		isNumB := isDigit(b[ib])
		if isNumA != isNumB {
			if isNumA {
				return 1
			}
			return -1
		}

		sa, sb := ia, ib
		if isNumA {
			for ia < na && isDigit(a[ia]) {
				ia++
			}
			for ib < nb && isDigit(b[ib]) {
				ib++
			}
			segA := strings.TrimLeft(a[sa:ia], "0")
			segB := strings.TrimLeft(b[sb:ib], "0")
			if len(segA) != len(segB) {
				if len(segA) > len(segB) {
					return 1
				}
				return -1
			}
			if segA != segB {
				if segA > segB {
					return 1
				}
				return -1
			}
		} else {
			for ia < na && isAlpha(a[ia]) {
				ia++
			}
			for ib < nb && isAlpha(b[ib]) {
				ib++
			}
			segA, segB := a[sa:ia], b[sb:ib]
			if segA != segB {
				if segA > segB {
					return 1
				}
				return -1
			}
		}
	}

	if ia == na && ib == nb {
		return 0
	}
	if ia < na {
		if isAlpha(a[ia]) {
			return -1
		}
		return 1
	}
	if isAlpha(b[ib]) {
		return 1
	}
	return -1
}

func isDigit(c byte) bool { return c >= '0' && c <= '9' }
func isAlpha(c byte) bool { return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') }
func isAlnum(c byte) bool { return isDigit(c) || isAlpha(c) }

// IsBinPackage returns true if the package name indicates a prebuilt binary package.
func IsBinPackage(name string) bool {
	return strings.HasSuffix(name, "-bin") || strings.HasSuffix(name, "-appimage")
}

// IsVCSPackage returns true if the package tracks a moving VCS branch.
func IsVCSPackage(name string) bool {
	for _, suf := range []string{"-git", "-svn", "-hg", "-bzr", "-cvs", "-darcs"} {
		if strings.HasSuffix(name, suf) {
			return true
		}
	}
	return false
}

func stripVCSSuffix(name string) string {
	for _, suf := range []string{"-git", "-svn", "-hg", "-bzr", "-cvs", "-darcs"} {
		if strings.HasSuffix(name, suf) {
			return strings.TrimSuffix(name, suf)
		}
	}
	return name
}

func stripVersionConstraint(dep string) string {
	for i, ch := range dep {
		if ch == '=' || ch == '>' || ch == '<' || ch == ':' {
			return dep[:i]
		}
	}
	return dep
}

func uniqueStrings(in []string) []string {
	seen := map[string]bool{}
	out := make([]string, 0, len(in))
	for _, s := range in {
		if !seen[s] {
			seen[s] = true
			out = append(out, s)
		}
	}
	return out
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
