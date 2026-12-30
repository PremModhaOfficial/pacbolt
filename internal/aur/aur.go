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
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	RPCURL      = "https://aur.archlinux.org/rpc/v5/info"
	GitBaseURL  = "https://aur.archlinux.org"
	maxRPCBytes = 16 << 20
)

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
	CheckVCS           bool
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

// FetchInfo queries AUR RPC v5 in batches for the given package names.
func FetchInfo(ctx context.Context, rpcURL string, names []string) (map[string]Package, error) {
	if rpcURL == "" {
		rpcURL = RPCURL
	}
	res := make(map[string]Package, len(names))
	if len(names) == 0 {
		return res, nil
	}

	client := &http.Client{
		Timeout:       12 * time.Second,
		CheckRedirect: noHTTPSDowngradeRedirect,
	}
	const batchSize = 150
	for i := 0; i < len(names); i += batchSize {
		end := i + batchSize
		if end > len(names) {
			end = len(names)
		}
		q := url.Values{}
		for _, n := range names[i:end] {
			q.Add("arg[]", n)
		}
		sep := "?"
		if strings.Contains(rpcURL, "?") {
			sep = "&"
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, rpcURL+sep+q.Encode(), nil)
		if err != nil {
			return res, err
		}
		req.Header.Set("User-Agent", "pacbolt/0.3")
		resp, err := client.Do(req)
		if err != nil {
			return res, err
		}
		var parsed RPCResponse
		decErr := json.NewDecoder(io.LimitReader(resp.Body, maxRPCBytes)).Decode(&parsed)
		resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			return res, fmt.Errorf("AUR RPC returned HTTP %s", resp.Status)
		}
		if decErr != nil {
			return res, fmt.Errorf("decode AUR RPC response: %w", decErr)
		}
		if parsed.Type == "error" && parsed.Error != "" {
			return res, fmt.Errorf("AUR RPC error: %s", parsed.Error)
		}
		for _, p := range parsed.Results {
			if ValidatePkgName(p.Name) != nil {
				continue
			}
			if p.PackageBase != "" && ValidatePkgName(p.PackageBase) != nil {
				continue
			}
			res[p.Name] = p
		}
	}
	return res, nil
}

// CheckOutdated compares local foreign packages against AUR RPC metadata using pure-Go ALPM vercmp.
func CheckOutdated(ctx context.Context, foreign []ForeignPkg, rpcURL string) ([]OutdatedPkg, map[string]Package, error) {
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
		if CompareVersions(pkg.Version, f.Version) > 0 {
			base := pkg.PackageBase
			if base == "" {
				base = f.Name
			}
			if ValidatePkgName(base) != nil {
				continue
			}
			outdated = append(outdated, OutdatedPkg{
				Name:             f.Name,
				InstalledVersion: f.Version,
				AURVersion:       pkg.Version,
				PackageBase:      base,
				Depends:          pkg.Depends,
				MakeDepends:      pkg.MakeDepends,
				CheckDeps:        pkg.CheckDeps,
				IsVCS:            IsVCSPackage(f.Name),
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
	// Pass 1: build complete installed set first (pacman -Qm is alphabetical so "foo" precedes "foo-bin").
	installed := make(map[string]bool, len(foreign))
	for _, f := range foreign {
		installed[f.Name] = true
	}

	// Pass 2: collect unique -bin candidates.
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
// (Depends, MakeDepends, and CheckDeps) so independent packages can build in parallel.
func GroupByLayers(pkgs []OutdatedPkg) [][]OutdatedPkg {
	byName := make(map[string]OutdatedPkg, len(pkgs))
	remaining := make(map[string]bool, len(pkgs))
	for _, p := range pkgs {
		byName[p.Name] = p
		remaining[p.Name] = true
	}

	hasRemainingDep := func(name string, deps []string) bool {
		for _, dep := range deps {
			depName := stripVersionConstraint(dep)
			if depName != name && remaining[depName] {
				return true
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

// SyncRepos concurrently shallow-clones or fetch+resets AUR PKGBUILD repositories safely.
func SyncRepos(ctx context.Context, pkgs []OutdatedPkg, cacheDir, gitBaseURL string, concurrency int) SyncResult {
	res := SyncResult{
		Paths:       map[string]string{},
		PrevCommits: map[string]string{},
		Errors:      map[string]error{},
	}
	if gitBaseURL == "" {
		gitBaseURL = GitBaseURL
	}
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

	gitProtoFlags := []string{"-c", "protocol.allow=never", "-c", "core.hooksPath=/dev/null"}
	switch {
	case strings.HasPrefix(gitBaseURL, "https://"):
		gitProtoFlags = append(gitProtoFlags, "-c", "protocol.https.allow=always")
	case strings.HasPrefix(gitBaseURL, "http://"):
		gitProtoFlags = append(gitProtoFlags, "-c", "protocol.http.allow=always")
	default:
		// Local bare repos in tests.
		gitProtoFlags = append(gitProtoFlags, "-c", "protocol.file.allow=always")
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

				prevCommit, err := syncOneRepo(ctx, gitProtoFlags, repoURL, dir)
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

func syncOneRepo(ctx context.Context, protoFlags []string, repoURL, dir string) (prevCommit string, err error) {
	if _, statErr := os.Stat(filepath.Join(dir, ".git")); statErr == nil {
		if out, hErr := exec.CommandContext(ctx, "git", "-C", dir, "rev-parse", "HEAD").Output(); hErr == nil {
			prevCommit = strings.TrimSpace(string(out))
		}
		// Fetch explicitly from repoURL (never trusting local .git/config origin) and hard-reset
		// so dirty PKGBUILDs, detached HEADs, or maintainer force-pushes never fail.
		fetchArgs := append(append([]string{}, protoFlags...), "-C", dir, "fetch", "--depth=1", "--quiet", "--", repoURL, "HEAD")
		if out, fErr := exec.CommandContext(ctx, "git", fetchArgs...).CombinedOutput(); fErr == nil {
			resetArgs := append(append([]string{}, protoFlags...), "-C", dir, "reset", "--hard", "--quiet", "FETCH_HEAD")
			if rOut, rErr := exec.CommandContext(ctx, "git", resetArgs...).CombinedOutput(); rErr == nil {
				return prevCommit, nil
			} else {
				_ = rOut
			}
		} else {
			_ = out
		}
		// Fall back to a clean re-clone if the cached repo is damaged.
		_ = os.RemoveAll(dir)
		prevCommit = ""
	} else {
		_ = os.RemoveAll(dir)
	}

	cloneArgs := append(append([]string{}, protoFlags...), "clone", "--depth=1", "--quiet", "--", repoURL, dir)
	if out, cErr := exec.CommandContext(ctx, "git", cloneArgs...).CombinedOutput(); cErr != nil {
		return "", fmt.Errorf("git clone %s: %w (%s)", repoURL, cErr, strings.TrimSpace(string(out)))
	}
	return prevCommit, nil
}

// DefaultCacheDirs returns safe user-scoped cache and package output directories.
func DefaultCacheDirs() (aurDir, pkgDest string, err error) {
	base, err := os.UserCacheDir()
	if err != nil || strings.TrimSpace(base) == "" {
		return "", "", fmt.Errorf("resolve user cache dir: %w", err)
	}
	return filepath.Join(base, "pacbolt", "aur"), filepath.Join(base, "pacbolt", "aur-pkgs"), nil
}

// Run checks outdated AUR packages, fetches PKGBUILDs concurrently, requires PKGBUILD review
// (unless NoConfirmAUR), prefetches sources in parallel, batches official repo dependencies,
// builds independent packages concurrently per topological layer, and installs each layer atomically.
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
		outdated, _, cErr = CheckOutdated(ctx, foreign, opts.RPCURL)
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
		synced = SyncRepos(ctx, outdated, opts.CacheDir, opts.GitBaseURL, max(opts.Concurrency, 6))
	}
	res.ClonedRepos = len(synced.Paths)
	for base, e := range synced.Errors {
		res.Failed = append(res.Failed, BuildFailure{Name: base, Err: e})
	}

	// Security gate: review PKGBUILDs/diffs BEFORE running any makepkg command
	// (because even `makepkg --verifysource` and `--packagelist` execute bash in PKGBUILD).
	approvedBases := map[string]bool{}
	if opts.NoConfirmAUR {
		for base := range synced.Paths {
			approvedBases[base] = true
		}
	} else {
		approved, err := reviewPKGBUILDs(ctx, outdated, synced)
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

	// Invalidate any hot sudo ticket from an earlier `pacman -Syu` before running untrusted PKGBUILDs.
	_ = exec.CommandContext(ctx, "sudo", "-k").Run()

	// Map each PackageBase to the exact set of installed pkgnames we want from it (split-package safety!).
	wantedByBase := map[string]map[string]bool{}
	for _, p := range outdated {
		if wantedByBase[p.PackageBase] == nil {
			wantedByBase[p.PackageBase] = map[string]bool{}
		}
		wantedByBase[p.PackageBase][p.Name] = true
	}

	layers := GroupByLayers(outdated)
	builtBases := map[string]bool{}
	failedPkgs := map[string]bool{}

	for li, layer := range layers {
		var toBuild []OutdatedPkg
		for _, p := range layer {
			if hasFailedDep(p, failedPkgs) {
				res.Failed = append(res.Failed, BuildFailure{Name: p.Name, Err: errors.New("skipped due to failed AUR dependency")})
				failedPkgs[p.Name] = true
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

		// Batch-install missing official-repo dependencies for the entire layer in ONE pacman -S call
		// so makepkg workers can build concurrently without pacman db.lck races!
		if !opts.NoInstall {
			if depErr := installMissingRepoDeps(ctx, toBuild, outdated); depErr != nil {
				fmt.Printf("==> [AUR] Warning: batched repo dep install failed (%v); falling back to per-package syncdeps\n", depErr)
			}
		}

		buildWorkers := opts.Concurrency
		if buildWorkers > len(toBuild) {
			buildWorkers = len(toBuild)
		}
		if buildWorkers < 1 {
			buildWorkers = 1
		}
		fmt.Printf("==> [AUR] Layer %d/%d: prefetching sources & building %d package base(s) (workers=%d)...\n",
			li+1, len(layers), len(toBuild), buildWorkers)

		prefetchSources(ctx, toBuild, synced.Paths, opts.PkgDest, max(opts.Concurrency, 4))

		// Re-drop sudo timestamp right after batched dep install and before parallel makepkg builds.
		_ = exec.CommandContext(ctx, "sudo", "-k").Run()

		// Scale MAKEFLAGS per worker so parallel builds don't oversubscribe CPU/RAM.
		perWorkerJobs := runtime.NumCPU() / buildWorkers
		if perWorkerJobs < 1 {
			perWorkerJobs = 1
		}

		layerFiles, layerFails := buildLayerParallel(ctx, toBuild, synced.Paths, wantedByBase, opts.PkgDest, buildWorkers, perWorkerJobs)
		for _, bf := range layerFails {
			res.Failed = append(res.Failed, bf)
			failedPkgs[bf.Name] = true
			fmt.Printf("    [FAIL] %s: %v\n", bf.Name, bf.Err)
		}
		res.BuiltPkgs = append(res.BuiltPkgs, layerFiles...)

		// Install this layer immediately so dependent layers compile/link against the new versions!
		if len(layerFiles) > 0 && !opts.NoInstall {
			fmt.Printf("==> [AUR] Installing %d built package(s) from layer %d in a single pacman -U transaction...\n", len(layerFiles), li+1)
			args := append([]string{"-U", "--needed", "--"}, layerFiles...)
			cmd := exec.CommandContext(ctx, "sudo", append([]string{"pacman"}, args...)...)
			cmd.Stdin = os.Stdin
			cmd.Stdout = os.Stdout
			cmd.Stderr = os.Stderr
			if err := cmd.Run(); err != nil {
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

func reviewPKGBUILDs(ctx context.Context, outdated []OutdatedPkg, synced SyncResult) (map[string]bool, error) {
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
		fmt.Printf("\n--- PKGBUILD review: %s (%s -> %s) ---\n", base, p.InstalledVersion, p.AURVersion)
		if prev := synced.PrevCommits[base]; prev != "" {
			diffCmd := exec.CommandContext(ctx, "git", "-C", dir, "diff", prev+"..HEAD", "--stat", "--", "PKGBUILD", "*.install")
			if out, err := diffCmd.Output(); err == nil && len(bytes.TrimSpace(out)) > 0 {
				fmt.Print(string(out))
			}
			fullDiff := exec.CommandContext(ctx, "git", "-C", dir, "diff", prev+"..HEAD", "--", "PKGBUILD")
			if out, err := fullDiff.Output(); err == nil {
				printTruncated(string(out), 80)
			}
		} else {
			if body, err := os.ReadFile(filepath.Join(dir, "PKGBUILD")); err == nil {
				printTruncated(string(body), 80)
			}
		}
		fmt.Printf("Approve building %s? [y/N/a(ll)/q(uit)]: ", base)
		line, err := reader.ReadString('\n')
		if err != nil && len(line) == 0 {
			return approved, errors.New("aborted PKGBUILD review (non-interactive stdin; pass --noconfirm-aur to opt out of review)")
		}
		ans := strings.ToLower(strings.TrimSpace(line))
		switch ans {
		case "y", "yes":
			approved[base] = true
		case "a", "all":
			for b := range synced.Paths {
				approved[b] = true
			}
			return approved, nil
		case "q", "quit":
			return approved, errors.New("cancelled by user during PKGBUILD review")
		default:
			fmt.Printf("    Skipped %s\n", base)
		}
	}
	return approved, nil
}

func printTruncated(s string, maxLines int) {
	lines := strings.Split(s, "\n")
	if len(lines) <= maxLines {
		fmt.Println(s)
		return
	}
	fmt.Println(strings.Join(lines[:maxLines], "\n"))
	fmt.Printf("... (%d more lines omitted)\n", len(lines)-maxLines)
}

func installMissingRepoDeps(ctx context.Context, layer []OutdatedPkg, allAUR []OutdatedPkg) error {
	aurSet := map[string]bool{}
	for _, p := range allAUR {
		aurSet[p.Name] = true
	}
	var depSpecs []string
	seen := map[string]bool{}
	for _, p := range layer {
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
	// `pacman -T` outputs unsatisfied dependencies (exits 127 when any are missing).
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
	args := append([]string{"pacman", "-S", "--asdeps", "--needed", "--"}, missing...)
	cmd := exec.CommandContext(ctx, "sudo", args...)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	return cmd.Run()
}

func prefetchSources(ctx context.Context, pkgs []OutdatedPkg, repoPaths map[string]string, pkgDest string, concurrency int) {
	if len(pkgs) == 0 {
		return
	}
	if concurrency <= 0 {
		concurrency = 4
	}
	jobs := make(chan OutdatedPkg, len(pkgs))
	for _, p := range pkgs {
		jobs <- p
	}
	close(jobs)

	workers := concurrency
	if workers > len(pkgs) {
		workers = len(pkgs)
	}
	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for p := range jobs {
				if ctx.Err() != nil {
					return
				}
				dir := repoPaths[p.PackageBase]
				if dir == "" {
					continue
				}
				cmd := exec.CommandContext(ctx, "makepkg", "--verifysource", "--nodeps", "--noconfirm")
				cmd.Dir = dir
				cmd.Env = append(os.Environ(), "PKGDEST="+pkgDest, "PKGEXT=.pkg.tar")
				_ = cmd.Run()
			}
		}()
	}
	wg.Wait()
}

func buildLayerParallel(
	ctx context.Context,
	toBuild []OutdatedPkg,
	repoPaths map[string]string,
	wantedByBase map[string]map[string]bool,
	pkgDest string,
	workers int,
	perWorkerJobs int,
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

	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for p := range jobs {
				if ctx.Err() != nil {
					return
				}
				dir := repoPaths[p.PackageBase]
				wanted := wantedByBase[p.PackageBase]
				files, err := buildOne(ctx, dir, pkgDest, wanted, p.IsVCS, perWorkerJobs, workers == 1)
				mu.Lock()
				if err != nil {
					fails = append(fails, BuildFailure{Name: p.Name, Err: err})
				} else {
					allFiles = append(allFiles, files...)
					fmt.Printf("    [OK]   %s (%d pkg file(s))\n", p.Name, len(files))
				}
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	return uniqueStrings(allFiles), fails
}

func buildOne(ctx context.Context, dir, pkgDest string, wanted map[string]bool, isVCS bool, makeJobs int, streamOutput bool) ([]string, error) {
	cleanDest := filepath.Clean(pkgDest)
	env := append(os.Environ(),
		"PKGDEST="+cleanDest,
		"PKGEXT=.pkg.tar",
		fmt.Sprintf("MAKEFLAGS=-j%d", makeJobs),
	)

	// Reuse already-built package files in PKGDEST for non-VCS packages instead of rebuilding!
	if !isVCS {
		if existing, err := listBuiltMatchingPackages(ctx, dir, cleanDest, wanted, env); err == nil && len(existing) >= len(wanted) && len(existing) > 0 {
			return existing, nil
		}
	}

	cmd := exec.CommandContext(ctx, "makepkg", "--noconfirm")
	cmd.Dir = dir
	cmd.Env = env
	var outputBuf bytes.Buffer
	if streamOutput {
		cmd.Stdout = os.Stdout
		cmd.Stderr = os.Stderr
	} else {
		cmd.Stdout = &outputBuf
		cmd.Stderr = &outputBuf
	}
	if err := cmd.Run(); err != nil {
		// Exit code 13 = makepkg E_ALREADY_BUILT (packages already built in PKGDEST).
		var exitErr *exec.ExitError
		if !(errors.As(err, &exitErr) && exitErr.ExitCode() == 13) {
			tail := strings.TrimSpace(outputBuf.String())
			if len(tail) > 400 {
				tail = tail[len(tail)-400:]
			}
			if tail != "" {
				return nil, fmt.Errorf("%w: %s", err, tail)
			}
			return nil, err
		}
	}

	files, err := listBuiltMatchingPackages(ctx, dir, cleanDest, wanted, env)
	if err != nil {
		return nil, err
	}
	if len(files) == 0 {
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
// keeps only regular files directly inside cleanDest whose parsed pkgname is in wanted
// (avoiding split-package bloat and avoiding false-positive "-debug-" substring drops).
func FilterBuiltPackageFiles(packagelistOutput, cleanDest string, wanted map[string]bool) []string {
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
		if len(wanted) > 0 && !wanted[pkgName] {
			continue
		}
		if info, statErr := os.Stat(p); statErr == nil && info.Mode().IsRegular() {
			files = append(files, p)
		}
	}
	return files
}

// ParsePkgNameFromFilename extracts <pkgname> from "<pkgname>-<pkgver>-<pkgrel>-<arch>.pkg.tar*".
func ParsePkgNameFromFilename(filename string) string {
	idx := strings.Index(filename, ".pkg.tar")
	if idx <= 0 {
		return ""
	}
	stem := filename[:idx]
	// Strip last 3 '-' separated fields: -<pkgver>-<pkgrel>-<arch>.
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
// (zero subprocess forks, handles epochs, pkgrel, and alternating alpha/numeric segments).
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

// rpmvercmp follows libalpm's rpmvercmp segment comparison rules.
func rpmvercmp(a, b string) int {
	if a == b {
		return 0
	}
	ia, ib := 0, 0
	na, nb := len(a), len(b)

	for ia < na && ib < nb {
		// Skip non-alphanumeric separators.
		for ia < na && !isAlnum(a[ia]) {
			ia++
		}
		for ib < nb && !isAlnum(b[ib]) {
			ib++
		}
		if ia >= na || ib >= nb {
			break
		}

		// Compare separator count difference if both started after separators.
		isNumA := isDigit(a[ia])
		isNumB := isDigit(b[ib])
		if isNumA != isNumB {
			// Numeric segments are always newer than alpha segments in libalpm.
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
	// Remaining alpha segment is older than nothing (e.g. 1.0a < 1.0); numeric/separator is newer (1.0.1 > 1.0).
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
	if len(via) > 0 && strings.EqualFold(via[0].URL.Scheme, "https") && !strings.EqualFold(req.URL.Scheme, "https") {
		return fmt.Errorf("refused HTTPS->%s redirect to %s", req.URL.Scheme, req.URL.Host)
	}
	return nil
}

// ParseIntSign helper kept for potential external callers.
var _ = strconv.Atoi
