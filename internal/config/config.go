package config

import (
	"bufio"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
)

// Repo describes a configured pacman repository section.
type Repo struct {
	Name     string
	Servers  []string
	Includes []string
}

// PacmanConfig holds the subset of /etc/pacman.conf relevant to update speed.
type PacmanConfig struct {
	Path                   string
	ParallelDownloads      int
	HasParallelDownloads   bool
	DisableDownloadTimeout bool
	Color                  bool
	VerbosePkgLists        bool
	DownloadUser           string
	CacheDir               string   // primary CacheDir (CacheDirs[0])
	CacheDirs              []string // all configured CacheDir paths in order
	Repos                  []Repo
}

// Mirrorlist holds parsed /etc/pacman.d/mirrorlist metadata and servers.
type Mirrorlist struct {
	Path         string
	Servers      []string
	ReflectorCmd string
	GeneratedAt  string
}

// MakepkgConfig holds update/AUR build settings from /etc/makepkg.conf (+ makepkg.conf.d).
type MakepkgConfig struct {
	Path           string
	Makeflags      string
	HasMakeflags   bool
	BuildDir       string
	HasBuildDir    bool
	PkgExt         string
	CompressZst    string
	CcacheEnabled  bool
	CcacheDisabled bool
	DebugEnabled   bool
	LtoEnabled     bool
}

// ReflectorConfig holds parsed /etc/xdg/reflector/reflector.conf tokens.
type ReflectorConfig struct {
	Path    string
	Exists  bool
	Args    []string
	Country string
	Sort    string
	Latest  string
	Save    string
	Proto   string
}

// MkinitcpioConfig holds minimal info from /etc/mkinitcpio.conf and presets.
type MkinitcpioConfig struct {
	Path        string
	Compression string
	Hooks       []string
	Presets     []string
}

// ParsePacmanConf parses a pacman.conf file, expanding Include globs and merging duplicate sections.
func ParsePacmanConf(path string) (PacmanConfig, error) {
	cfg := PacmanConfig{
		Path:              path,
		ParallelDownloads: 1, // pacman default when unset
	}

	repoIndex := map[string]int{}
	seenFiles := map[string]bool{}
	if err := parsePacmanFile(path, &cfg, repoIndex, "", seenFiles); err != nil {
		return cfg, err
	}

	if len(cfg.CacheDirs) == 0 {
		cfg.CacheDirs = []string{"/var/cache/pacman/pkg"}
	}
	cfg.CacheDir = cfg.CacheDirs[0]
	return cfg, nil
}

func parsePacmanFile(path string, cfg *PacmanConfig, repoIndex map[string]int, inheritedSection string, seenFiles map[string]bool) error {
	clean := filepath.Clean(path)
	if seenFiles[clean] {
		return nil
	}
	seenFiles[clean] = true

	f, err := os.Open(clean)
	if err != nil {
		return err
	}
	defer f.Close()

	section := inheritedSection
	getOrAddRepo := func(name string) *Repo {
		if idx, ok := repoIndex[name]; ok {
			return &cfg.Repos[idx]
		}
		repoIndex[name] = len(cfg.Repos)
		cfg.Repos = append(cfg.Repos, Repo{Name: name})
		return &cfg.Repos[len(cfg.Repos)-1]
	}

	scanner := bufio.NewScanner(f)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		if strings.HasPrefix(line, "[") && strings.HasSuffix(line, "]") {
			section = strings.TrimSpace(line[1 : len(line)-1])
			if section != "options" && section != "" {
				getOrAddRepo(section)
			}
			continue
		}

		key, val, hasVal := splitOption(line)
		val = stripInlineComment(val)
		if section == "options" {
			switch key {
			case "ParallelDownloads":
				if hasVal {
					if n, err := strconv.Atoi(val); err == nil && n > 0 {
						cfg.ParallelDownloads = n
						cfg.HasParallelDownloads = true
					}
				}
			case "DisableDownloadTimeout":
				cfg.DisableDownloadTimeout = true
			case "Color":
				cfg.Color = true
			case "VerbosePkgLists":
				cfg.VerbosePkgLists = true
			case "DownloadUser":
				if hasVal && val != "" {
					cfg.DownloadUser = val
				}
			case "CacheDir":
				if hasVal {
					for _, dir := range strings.Fields(val) {
						cfg.CacheDirs = append(cfg.CacheDirs, filepath.Clean(dir))
					}
				}
			case "Include":
				if hasVal && val != "" {
					matches, gErr := filepath.Glob(val)
					if gErr != nil {
						return gErr
					}
					if len(matches) == 0 && !strings.ContainsAny(val, "*?[") {
						if err := parsePacmanFile(val, cfg, repoIndex, "options", seenFiles); err != nil {
							return err
						}
					} else {
						sort.Strings(matches)
						for _, m := range matches {
							if err := parsePacmanFile(m, cfg, repoIndex, "options", seenFiles); err != nil {
								return err
							}
						}
					}
				}
			}
		} else if section != "" {
			repo := getOrAddRepo(section)
			switch key {
			case "Server":
				if hasVal && val != "" {
					repo.Servers = append(repo.Servers, val)
				}
			case "Include":
				if hasVal && val != "" {
					repo.Includes = append(repo.Includes, val)
				}
			}
		}
	}
	return scanner.Err()
}

// ParseMirrorlist parses Server URLs and reflector header comments from a mirrorlist.
func ParseMirrorlist(path string) (Mirrorlist, error) {
	ml := Mirrorlist{Path: path}
	f, err := os.Open(path)
	if err != nil {
		return ml, err
	}
	defer f.Close()

	scanner := bufio.NewScanner(f)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if strings.HasPrefix(line, "#") {
			comment := strings.TrimSpace(strings.TrimPrefix(line, "#"))
			if strings.HasPrefix(comment, "With:") {
				ml.ReflectorCmd = strings.TrimSpace(strings.TrimPrefix(comment, "With:"))
			} else if strings.HasPrefix(comment, "When:") {
				ml.GeneratedAt = strings.TrimSpace(strings.TrimPrefix(comment, "When:"))
			}
			continue
		}
		if key, val, ok := splitOption(line); ok && key == "Server" {
			val = stripInlineComment(val)
			if val != "" {
				ml.Servers = append(ml.Servers, val)
			}
		}
	}
	return ml, scanner.Err()
}

// ParseMakepkgConf extracts key build settings from makepkg.conf and any drop-ins in <path>.d/*.conf.
func ParseMakepkgConf(path string) (MakepkgConfig, error) {
	cfg := MakepkgConfig{Path: path}
	if err := parseMakepkgFile(path, &cfg); err != nil {
		return cfg, err
	}
	dropInDir := path + ".d"
	if entries, err := os.ReadDir(dropInDir); err == nil {
		var confs []string
		for _, e := range entries {
			if !e.IsDir() && strings.HasSuffix(e.Name(), ".conf") {
				confs = append(confs, filepath.Join(dropInDir, e.Name()))
			}
		}
		sort.Strings(confs)
		for _, p := range confs {
			if err := parseMakepkgFile(p, &cfg); err != nil {
				return cfg, err
			}
		}
	}
	return cfg, nil
}

func parseMakepkgFile(path string, cfg *MakepkgConfig) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()

	var (
		arrayKey    string
		arrayAppend bool
		arrayBuf    strings.Builder
	)

	applyArray := func(key string, isAppend bool, content string) {
		tokens := strings.Fields(content)
		switch key {
		case "BUILDENV":
			if !isAppend {
				cfg.CcacheEnabled = false
				cfg.CcacheDisabled = false
			}
			for _, tok := range tokens {
				switch tok {
				case "ccache":
					cfg.CcacheEnabled = true
					cfg.CcacheDisabled = false
				case "!ccache":
					cfg.CcacheEnabled = false
					cfg.CcacheDisabled = true
				}
			}
		case "OPTIONS":
			if !isAppend {
				cfg.DebugEnabled = false
				cfg.LtoEnabled = false
			}
			for _, tok := range tokens {
				switch tok {
				case "debug":
					cfg.DebugEnabled = true
				case "!debug":
					cfg.DebugEnabled = false
				case "lto":
					cfg.LtoEnabled = true
				case "!lto":
					cfg.LtoEnabled = false
				}
			}
		}
	}

	scanner := bufio.NewScanner(f)
	for scanner.Scan() {
		raw := stripInlineComment(scanner.Text())
		line := strings.TrimSpace(raw)
		if line == "" {
			continue
		}

		if arrayKey != "" {
			if endIdx := strings.IndexByte(line, ')'); endIdx >= 0 {
				arrayBuf.WriteByte(' ')
				arrayBuf.WriteString(line[:endIdx])
				applyArray(arrayKey, arrayAppend, arrayBuf.String())
				arrayKey = ""
				arrayAppend = false
				arrayBuf.Reset()
			} else {
				arrayBuf.WriteByte(' ')
				arrayBuf.WriteString(line)
			}
			continue
		}

		key, val, ok := splitOption(line)
		if !ok {
			continue
		}
		isAppend := false
		if strings.HasSuffix(key, "+") {
			isAppend = true
			key = strings.TrimSpace(strings.TrimSuffix(key, "+"))
		}

		if (key == "BUILDENV" || key == "OPTIONS") && strings.HasPrefix(val, "(") {
			rest := val[1:]
			if endIdx := strings.IndexByte(rest, ')'); endIdx >= 0 {
				applyArray(key, isAppend, rest[:endIdx])
			} else {
				arrayKey = key
				arrayAppend = isAppend
				arrayBuf.Reset()
				arrayBuf.WriteString(rest)
			}
			continue
		}

		unquoted := unquote(val)
		switch key {
		case "MAKEFLAGS":
			cfg.Makeflags = unquoted
			cfg.HasMakeflags = true
		case "BUILDDIR":
			cfg.BuildDir = unquoted
			cfg.HasBuildDir = true
		case "PKGEXT":
			cfg.PkgExt = unquoted
		case "COMPRESSZST":
			cfg.CompressZst = val
		}
	}
	return scanner.Err()
}

// ParseReflectorConf parses reflector.conf flag lines with shell-like quoting and comment stripping.
func ParseReflectorConf(path string) (ReflectorConfig, error) {
	cfg := ReflectorConfig{Path: path}
	f, err := os.Open(path)
	if err != nil {
		if os.IsNotExist(err) {
			return cfg, nil
		}
		return cfg, err
	}
	defer f.Close()
	cfg.Exists = true

	scanner := bufio.NewScanner(f)
	for scanner.Scan() {
		tokens := splitShellTokens(scanner.Text())
		cfg.Args = append(cfg.Args, tokens...)
	}
	if err := scanner.Err(); err != nil {
		return cfg, err
	}

	var countries []string
	for i := 0; i < len(cfg.Args); i++ {
		arg := cfg.Args[i]
		flagName, inlineVal, hasInline := strings.Cut(arg, "=")
		nextVal := func() string {
			if hasInline {
				return inlineVal
			}
			if i+1 < len(cfg.Args) && !strings.HasPrefix(cfg.Args[i+1], "-") {
				i++
				return cfg.Args[i]
			}
			return ""
		}
		switch flagName {
		case "--country", "-c":
			if v := nextVal(); v != "" {
				countries = append(countries, v)
			}
		case "--sort":
			cfg.Sort = nextVal()
		case "--latest", "-l":
			cfg.Latest = nextVal()
		case "--save":
			cfg.Save = nextVal()
		case "--protocol", "-p":
			cfg.Proto = nextVal()
		}
	}
	if len(countries) > 0 {
		cfg.Country = strings.Join(countries, ",")
	}
	return cfg, nil
}

// ParseMkinitcpioConf parses compression, hooks (including multiline arrays), and preset names.
func ParseMkinitcpioConf(confPath, presetDir string) (MkinitcpioConfig, error) {
	cfg := MkinitcpioConfig{Path: confPath}
	if f, err := os.Open(confPath); err == nil {
		defer f.Close()
		inHooks := false
		var hooksBuf strings.Builder
		scanner := bufio.NewScanner(f)
		for scanner.Scan() {
			line := strings.TrimSpace(stripInlineComment(scanner.Text()))
			if line == "" {
				continue
			}
			if inHooks {
				if endIdx := strings.IndexByte(line, ')'); endIdx >= 0 {
					hooksBuf.WriteByte(' ')
					hooksBuf.WriteString(line[:endIdx])
					cfg.Hooks = strings.Fields(hooksBuf.String())
					inHooks = false
					hooksBuf.Reset()
				} else {
					hooksBuf.WriteByte(' ')
					hooksBuf.WriteString(line)
				}
				continue
			}
			key, val, ok := splitOption(line)
			if !ok {
				continue
			}
			switch key {
			case "COMPRESSION":
				cfg.Compression = unquote(val)
			case "HOOKS":
				if strings.HasPrefix(val, "(") {
					rest := val[1:]
					if endIdx := strings.IndexByte(rest, ')'); endIdx >= 0 {
						cfg.Hooks = strings.Fields(rest[:endIdx])
					} else {
						inHooks = true
						hooksBuf.Reset()
						hooksBuf.WriteString(rest)
					}
				}
			}
		}
		if err := scanner.Err(); err != nil {
			return cfg, err
		}
	} else if !os.IsNotExist(err) {
		return cfg, err
	}

	if entries, err := os.ReadDir(presetDir); err == nil {
		for _, e := range entries {
			if !e.IsDir() && strings.HasSuffix(e.Name(), ".preset") {
				cfg.Presets = append(cfg.Presets, filepath.Base(e.Name()))
			}
		}
		sort.Strings(cfg.Presets)
	}
	return cfg, nil
}

// ExpandRepoURL substitutes $repo and $arch in a pacman Server URL template.
func ExpandRepoURL(serverTemplate, repo, arch string) string {
	s := strings.ReplaceAll(serverTemplate, "$repo", repo)
	s = strings.ReplaceAll(s, "$arch", arch)
	return strings.TrimRight(s, "/")
}

func splitOption(line string) (key, val string, ok bool) {
	idx := strings.IndexByte(line, '=')
	if idx < 0 {
		return strings.TrimSpace(line), "", false
	}
	return strings.TrimSpace(line[:idx]), strings.TrimSpace(line[idx+1:]), true
}

func unquote(s string) string {
	s = strings.TrimSpace(s)
	if len(s) >= 2 && ((s[0] == '"' && s[len(s)-1] == '"') || (s[0] == '\'' && s[len(s)-1] == '\'')) {
		return s[1 : len(s)-1]
	}
	return s
}

// stripInlineComment strips unquoted # comments from a config/shell line.
func stripInlineComment(line string) string {
	inSingle := false
	inDouble := false
	escaped := false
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
			return strings.TrimRight(line[:i], " \t")
		}
	}
	return line
}

// splitShellTokens splits a reflector.conf line honoring single/double quotes and # comments.
func splitShellTokens(line string) []string {
	var tokens []string
	var cur strings.Builder
	inSingle := false
	inDouble := false
	escaped := false
	hasToken := false

	for i := 0; i < len(line); i++ {
		c := line[i]
		if escaped {
			cur.WriteByte(c)
			escaped = false
			hasToken = true
			continue
		}
		if c == '\\' && !inSingle {
			escaped = true
			continue
		}
		if c == '\'' && !inDouble {
			inSingle = !inSingle
			hasToken = true
			continue
		}
		if c == '"' && !inSingle {
			inDouble = !inDouble
			hasToken = true
			continue
		}
		if c == '#' && !inSingle && !inDouble {
			break
		}
		if (c == ' ' || c == '\t') && !inSingle && !inDouble {
			if hasToken {
				tokens = append(tokens, cur.String())
				cur.Reset()
				hasToken = false
			}
			continue
		}
		cur.WriteByte(c)
		hasToken = true
	}
	if hasToken {
		tokens = append(tokens, cur.String())
	}
	return tokens
}
