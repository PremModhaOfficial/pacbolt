use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};

use crate::util::{
    clean_path, glob_expand, io_err_string, join_paths, path_base, split_shell_tokens,
    strip_inline_comment, unquote,
};

#[derive(Clone, Debug, Default)]
pub struct Repo {
    pub name: String,
    pub servers: Vec<String>,
    pub includes: Vec<String>,
    pub includes_resolved: bool,
}

pub fn is_official_repo(name: &str) -> bool {
    matches!(name, "core" | "extra" | "multilib")
}

#[derive(Clone, Debug)]
pub struct PacmanConfig {
    pub parallel_downloads: i64,
    pub has_parallel_downloads: bool,
    pub disable_download_timeout: bool,
    pub color: bool,
    pub verbose_pkg_lists: bool,
    pub download_user: String,
    pub log_file: String,
    pub cache_dir: String,
    pub cache_dirs: Vec<String>,
    pub repos: Vec<Repo>,
}

impl Default for PacmanConfig {
    fn default() -> Self {
        PacmanConfig {
            parallel_downloads: 1,
            has_parallel_downloads: false,
            disable_download_timeout: false,
            color: false,
            verbose_pkg_lists: false,
            download_user: String::new(),
            log_file: String::new(),
            cache_dir: String::new(),
            cache_dirs: Vec::new(),
            repos: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Mirrorlist {
    pub servers: Vec<String>,
    pub reflector_cmd: String,
    pub generated_at: String,
}

#[derive(Clone, Debug, Default)]
pub struct MakepkgConfig {
    pub makeflags: String,
    pub has_makeflags: bool,
    pub build_dir: String,
    pub has_build_dir: bool,
    pub pkg_ext: String,
    pub compress_zst: String,
    pub ccache_enabled: bool,
    pub ccache_disabled: bool,
    pub debug_enabled: bool,
    pub lto_enabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ReflectorConfig {
    pub exists: bool,
    pub args: Vec<String>,
    pub country: String,
    pub sort: String,
    pub latest: String,
    pub save: String,
    pub proto: String,
}

#[derive(Clone, Debug, Default)]
pub struct MkinitcpioConfig {
    pub compression: String,
    pub hooks: Vec<String>,
    pub presets: Vec<String>,
}

pub fn split_option(line: &str) -> (&str, &str, bool) {
    match line.find('=') {
        Some(idx) => (line[..idx].trim(), line[idx + 1..].trim(), true),
        None => (line.trim(), "", false),
    }
}

fn read_lines(path: &str) -> Result<Vec<String>, String> {
    let file = File::open(path).map_err(|e| format!("open {}: {}", path, io_err_string(&e)))?;
    let mut reader = BufReader::new(file);
    let mut lines = Vec::new();
    loop {
        let mut buf = Vec::new();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("read {}: {}", path, io_err_string(&e)))?;
        if n == 0 {
            break;
        }
        if buf.ends_with(b"\n") {
            buf.pop();
            if buf.ends_with(b"\r") {
                buf.pop();
            }
        }
        lines.push(String::from_utf8_lossy(&buf).into_owned());
    }
    Ok(lines)
}

fn parse_i64_dec(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let (neg, digits) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mag = digits.parse::<u64>().ok()?;
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else if mag <= i64::MAX as u64 {
            Some(-(mag as i64))
        } else {
            None
        }
    } else if mag <= i64::MAX as u64 {
        Some(mag as i64)
    } else {
        None
    }
}

pub fn parse_pacman_conf(path: &str) -> Result<PacmanConfig, String> {
    let mut cfg = PacmanConfig {
        parallel_downloads: 1,
        ..Default::default()
    };
    let mut repo_index: HashMap<String, usize> = HashMap::new();
    let mut active_stack: Vec<String> = Vec::new();
    let mut section = String::new();
    parse_pacman_file(
        path,
        &mut cfg,
        &mut repo_index,
        &mut section,
        &mut active_stack,
    )?;
    if cfg.cache_dirs.is_empty() {
        cfg.cache_dirs.push("/var/cache/pacman/pkg".to_string());
    }
    cfg.cache_dir = cfg.cache_dirs[0].clone();
    if cfg.log_file.is_empty() {
        cfg.log_file = "/var/log/pacman.log".to_string();
    }
    Ok(cfg)
}

fn get_or_add_repo(
    cfg: &mut PacmanConfig,
    repo_index: &mut HashMap<String, usize>,
    name: &str,
) -> usize {
    if let Some(&idx) = repo_index.get(name) {
        return idx;
    }
    let idx = cfg.repos.len();
    repo_index.insert(name.to_string(), idx);
    cfg.repos.push(Repo {
        name: name.to_string(),
        ..Default::default()
    });
    idx
}

const MAX_INCLUDE_DEPTH: usize = 10;

fn parse_pacman_file(
    path: &str,
    cfg: &mut PacmanConfig,
    repo_index: &mut HashMap<String, usize>,
    section: &mut String,
    active_stack: &mut Vec<String>,
) -> Result<(), String> {
    let clean = clean_path(path);
    if active_stack.contains(&clean) || active_stack.len() > MAX_INCLUDE_DEPTH {
        return Ok(());
    }
    let lines = read_lines(&clean)?;
    active_stack.push(clean);
    parse_pacman_lines(&lines, cfg, repo_index, section, active_stack);
    active_stack.pop();
    Ok(())
}

fn parse_pacman_lines(
    lines: &[String],
    cfg: &mut PacmanConfig,
    repo_index: &mut HashMap<String, usize>,
    section: &mut String,
    active_stack: &mut Vec<String>,
) {
    for raw_line in lines {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim().to_string();
            *section = name.clone();
            if *section != "options" && !section.is_empty() {
                get_or_add_repo(cfg, repo_index, section);
            }
            continue;
        }
        let (key, val_raw, has_val) = split_option(line);
        let val = strip_inline_comment(val_raw);
        if *section == "options" {
            match key {
                "ParallelDownloads" => {
                    if has_val {
                        if let Some(n) = parse_i64_dec(val) {
                            if n > 0 {
                                cfg.parallel_downloads = n;
                                cfg.has_parallel_downloads = true;
                            }
                        }
                    }
                }
                "DisableDownloadTimeout" => cfg.disable_download_timeout = true,
                "Color" => cfg.color = true,
                "VerbosePkgLists" => cfg.verbose_pkg_lists = true,
                "DownloadUser" => {
                    if has_val && !val.is_empty() {
                        cfg.download_user = val.to_string();
                    }
                }
                "LogFile" => {
                    if has_val && !val.is_empty() {
                        cfg.log_file = clean_path(val);
                    }
                }
                "CacheDir" => {
                    if has_val {
                        for dir in val.split_whitespace() {
                            cfg.cache_dirs.push(clean_path(dir));
                        }
                    }
                }
                "Include" if has_val && !val.is_empty() => {
                    let mut matches = glob_expand(val);
                    matches.sort();
                    for m in matches {
                        let _ = parse_pacman_file(&m, cfg, repo_index, section, active_stack);
                    }
                }
                _ => {}
            }
        } else if !section.is_empty() {
            let idx = get_or_add_repo(cfg, repo_index, section);
            match key {
                "Server" => {
                    if has_val && !val.is_empty() {
                        cfg.repos[idx].servers.push(val.to_string());
                    }
                }
                "Include" if has_val && !val.is_empty() => {
                    cfg.repos[idx].includes.push(val.to_string());
                    cfg.repos[idx].includes_resolved = true;
                    let mut matches = glob_expand(val);
                    matches.sort();
                    for m in matches {
                        let _ = parse_pacman_file(&m, cfg, repo_index, section, active_stack);
                    }
                }
                _ => {}
            }
        }
    }
}

pub fn parse_mirrorlist(path: &str) -> Result<Mirrorlist, String> {
    let mut ml = Mirrorlist::default();
    let lines = read_lines(path)?;
    for raw_line in lines {
        let line = raw_line.trim();
        if line.starts_with('#') {
            let comment = line.strip_prefix('#').unwrap_or(line).trim();
            if let Some(rest) = comment.strip_prefix("With:") {
                ml.reflector_cmd = rest.trim().to_string();
            } else if let Some(rest) = comment.strip_prefix("When:") {
                ml.generated_at = rest.trim().to_string();
            }
            continue;
        }
        let (key, val_raw, ok) = split_option(line);
        if ok && key == "Server" {
            let val = strip_inline_comment(val_raw);
            if !val.is_empty() {
                ml.servers.push(val.to_string());
            }
        }
    }
    Ok(ml)
}

pub fn parse_makepkg_conf(path: &str) -> Result<MakepkgConfig, String> {
    let mut cfg = MakepkgConfig::default();
    parse_makepkg_file(path, &mut cfg)?;
    let drop_in_dir = format!("{}.d", path);
    if let Ok(entries) = fs::read_dir(&drop_in_dir) {
        let mut confs: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_dir && name.ends_with(".conf") {
                confs.push(join_paths(&[&drop_in_dir, &name]));
            }
        }
        confs.sort();
        for p in confs {
            let _ = parse_makepkg_file(&p, &mut cfg);
        }
    }
    Ok(cfg)
}

fn apply_makepkg_array(cfg: &mut MakepkgConfig, key: &str, is_append: bool, content: &str) {
    let tokens: Vec<&str> = content.split_whitespace().collect();
    match key {
        "BUILDENV" => {
            if !is_append {
                cfg.ccache_enabled = false;
                cfg.ccache_disabled = false;
            }
            for tok in tokens {
                match tok {
                    "ccache" => {
                        cfg.ccache_enabled = true;
                        cfg.ccache_disabled = false;
                    }
                    "!ccache" => {
                        cfg.ccache_enabled = false;
                        cfg.ccache_disabled = true;
                    }
                    _ => {}
                }
            }
        }
        "OPTIONS" => {
            if !is_append {
                cfg.debug_enabled = false;
                cfg.lto_enabled = false;
            }
            for tok in tokens {
                match tok {
                    "debug" => cfg.debug_enabled = true,
                    "!debug" => cfg.debug_enabled = false,
                    "lto" => cfg.lto_enabled = true,
                    "!lto" => cfg.lto_enabled = false,
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn parse_makepkg_file(path: &str, cfg: &mut MakepkgConfig) -> Result<(), String> {
    let lines = read_lines(path)?;
    let mut array_key: Option<String> = None;
    let mut array_append = false;
    let mut array_buf = String::new();

    for raw in lines {
        let stripped = strip_inline_comment(&raw);
        let line = stripped.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(ref key) = array_key {
            if let Some(end_idx) = line.find(')') {
                array_buf.push(' ');
                array_buf.push_str(&line[..end_idx]);
                apply_makepkg_array(cfg, key, array_append, &array_buf);
                array_key = None;
                array_append = false;
                array_buf.clear();
            } else {
                array_buf.push(' ');
                array_buf.push_str(line);
            }
            continue;
        }
        let (key_raw, val, ok) = split_option(line);
        if !ok {
            continue;
        }
        let mut key = key_raw.to_string();
        let mut is_append = false;
        if let Some(without) = key.strip_suffix('+') {
            is_append = true;
            key = without.trim().to_string();
        }
        if (key == "BUILDENV" || key == "OPTIONS") && val.starts_with('(') {
            let rest = &val[1..];
            if let Some(end_idx) = rest.find(')') {
                apply_makepkg_array(cfg, &key, is_append, &rest[..end_idx]);
            } else {
                array_key = Some(key);
                array_append = is_append;
                array_buf.clear();
                array_buf.push_str(rest);
            }
            continue;
        }
        let unquoted = unquote(val);
        match key.as_str() {
            "MAKEFLAGS" => {
                cfg.makeflags = unquoted;
                cfg.has_makeflags = true;
            }
            "BUILDDIR" => {
                cfg.build_dir = unquoted;
                cfg.has_build_dir = true;
            }
            "PKGEXT" => cfg.pkg_ext = unquoted,
            "COMPRESSZST" => cfg.compress_zst = val.to_string(),
            _ => {}
        }
    }
    Ok(())
}

pub fn parse_reflector_conf(path: &str) -> Result<ReflectorConfig, String> {
    let mut cfg = ReflectorConfig::default();
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cfg),
        Err(e) => return Err(format!("open {}: {}", path, io_err_string(&e))),
    };
    drop(file);
    cfg.exists = true;
    let lines = read_lines(path)?;
    for line in lines {
        let tokens = split_shell_tokens(&line);
        cfg.args.extend(tokens);
    }

    let args = cfg.args.clone();
    let mut countries: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        let (flag_name, inline_val, has_inline) = match arg.find('=') {
            Some(idx) => (&arg[..idx], &arg[idx + 1..], true),
            None => (arg.as_str(), "", false),
        };
        let mut next_val = || -> String {
            if has_inline {
                return inline_val.to_string();
            }
            if i + 1 < args.len() {
                i += 1;
                return args[i].clone();
            }
            String::new()
        };
        match flag_name {
            "--country" | "-c" => {
                let v = next_val();
                if !v.is_empty() {
                    countries.push(v);
                }
            }
            "--sort" => cfg.sort = next_val(),
            "--latest" | "-l" => cfg.latest = next_val(),
            "--save" => cfg.save = next_val(),
            "--protocol" | "-p" => cfg.proto = next_val(),
            _ => {}
        }
        i += 1;
    }
    if !countries.is_empty() {
        cfg.country = countries.join(",");
    }
    Ok(cfg)
}

pub fn parse_mkinitcpio_conf(
    conf_path: &str,
    preset_dir: &str,
) -> Result<MkinitcpioConfig, String> {
    let mut cfg = MkinitcpioConfig::default();
    match File::open(conf_path) {
        Ok(_) => {
            let lines = read_lines(conf_path)?;
            let mut in_hooks = false;
            let mut hooks_buf = String::new();
            for raw in lines {
                let stripped = strip_inline_comment(&raw);
                let line = stripped.trim();
                if line.is_empty() {
                    continue;
                }
                if in_hooks {
                    if let Some(end_idx) = line.find(')') {
                        hooks_buf.push(' ');
                        hooks_buf.push_str(&line[..end_idx]);
                        cfg.hooks = hooks_buf
                            .split_whitespace()
                            .map(|s| s.to_string())
                            .collect();
                        in_hooks = false;
                        hooks_buf.clear();
                    } else {
                        hooks_buf.push(' ');
                        hooks_buf.push_str(line);
                    }
                    continue;
                }
                let (key, val, ok) = split_option(line);
                if !ok {
                    continue;
                }
                match key {
                    "COMPRESSION" => cfg.compression = unquote(val),
                    "HOOKS" if let Some(rest) = val.strip_prefix('(') => {
                        if let Some(end_idx) = rest.find(')') {
                            cfg.hooks = rest[..end_idx]
                                .split_whitespace()
                                .map(|s| s.to_string())
                                .collect();
                        } else {
                            in_hooks = true;
                            hooks_buf.clear();
                            hooks_buf.push_str(rest);
                        }
                    }
                    _ => {}
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("open {}: {}", conf_path, io_err_string(&e))),
    }

    if let Ok(entries) = fs::read_dir(preset_dir) {
        for entry in entries.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_dir && name.ends_with(".preset") {
                cfg.presets.push(path_base(&name));
            }
        }
        cfg.presets.sort();
    }
    Ok(cfg)
}

pub fn split_url_query_fragment(raw: &str) -> (&str, &str) {
    match raw.find(['?', '#']) {
        Some(i) => (&raw[..i], &raw[i..]),
        None => (raw, ""),
    }
}

pub fn append_url_path(base: &str, segment: &str) -> String {
    let (main, suffix) = split_url_query_fragment(base);
    let trimmed = main.trim_end_matches('/');
    if segment.is_empty() {
        format!("{}{}", trimmed, suffix)
    } else if segment.starts_with('/') {
        format!("{}{}{}", trimmed, segment, suffix)
    } else {
        format!("{}/{}{}", trimmed, segment, suffix)
    }
}

pub fn append_before_query_fragment(raw: &str, suffix: &str) -> String {
    let (main, tail) = split_url_query_fragment(raw);
    format!("{}{}{}", main, suffix, tail)
}

pub fn expand_repo_url(server_template: &str, repo: &str, arch: &str) -> String {
    let s = server_template
        .replace("$repo", repo)
        .replace("$arch", arch);
    let (main, suffix) = split_url_query_fragment(&s);
    format!("{}{}", main.trim_end_matches('/'), suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "pacbolt-config-test-{}-{}-{}",
            tag,
            std::process::id(),
            crate::util::now_unix_duration().as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn config_parsers_edge_cases() {
        let dir = temp_dir("edge");
        let mk_path = dir.join("makepkg.conf");
        let mk_drop_dir = dir.join("makepkg.conf.d");
        fs::create_dir_all(&mk_drop_dir).unwrap();
        let mk_body = [
            "#MAKEFLAGS=\"-j2\"",
            "PKGEXT='.pkg.tar.zst' # default zstd",
            "BUILDENV=(!distcc color",
            "  !ccache check !sign) # inline comment",
            "OPTIONS=(strip docs",
            "  debug lto)",
        ]
        .join("\n");
        fs::write(&mk_path, mk_body).unwrap();
        let drop_body =
            "MAKEFLAGS=\"-j16\"\nOPTIONS+=(!debug)\nBUILDENV+=(ccache)\nPKGEXT='.pkg.tar'\n";
        fs::write(mk_drop_dir.join("99-pacbolt.conf"), drop_body).unwrap();
        let mk = parse_makepkg_conf(mk_path.to_str().unwrap()).unwrap();
        assert!(mk.has_makeflags && mk.makeflags == "-j16");
        assert_eq!(mk.pkg_ext, ".pkg.tar");
        assert!(!mk.debug_enabled && mk.lto_enabled && mk.ccache_enabled);

        let pc_path = dir.join("pacman.conf");
        let pc_body = [
            "[options]",
            "ParallelDownloads = 8 # tuned",
            "CacheDir = /var/cache/pacman/pkg /mnt/lan-cache",
            "[core]",
            "Server = https://m1.example/$repo/os/$arch",
            "[core]",
            "Server = https://m2.example/$repo/os/$arch",
        ]
        .join("\n");
        fs::write(&pc_path, pc_body).unwrap();
        let pc = parse_pacman_conf(pc_path.to_str().unwrap()).unwrap();
        assert_eq!(pc.parallel_downloads, 8);
        assert_eq!(pc.cache_dirs.len(), 2);
        assert_eq!(pc.cache_dir, "/var/cache/pacman/pkg");
        assert_eq!(pc.repos.len(), 1);
        assert_eq!(pc.repos[0].servers.len(), 2);

        let rf_path = dir.join("reflector.conf");
        fs::write(
            &rf_path,
            "-c 'United States,Germany' # comment\n--sort=rate\n-p https\n",
        )
        .unwrap();
        let rf = parse_reflector_conf(rf_path.to_str().unwrap()).unwrap();
        assert_eq!(rf.country, "United States,Germany");
        assert_eq!(rf.sort, "rate");
        assert_eq!(rf.proto, "https");

        let mki_path = dir.join("mkinitcpio.conf");
        fs::write(
            &mki_path,
            "COMPRESSION=\"zstd\"\nHOOKS=(base systemd\n  autodetect filesystems)\n",
        )
        .unwrap();
        fs::write(dir.join("linux.preset"), "").unwrap();
        let mki = parse_mkinitcpio_conf(mki_path.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        assert_eq!(mki.compression, "zstd");
        assert_eq!(mki.hooks.len(), 4);
        assert_eq!(mki.presets, vec!["linux.preset"]);
    }

    #[test]
    fn pacman_include_and_mirrorlist_parsing() {
        let dir = temp_dir("include");
        let inc = dir.join("mirrorlist");
        fs::write(&inc, "# With: reflector --sort rate\n# When: 2026\nServer = https://a.example/$repo/os/$arch # x\nServer = https://b.example/$repo/os/$arch\n").unwrap();
        let pc_path = dir.join("pacman.conf");
        let mut f = File::create(&pc_path).unwrap();
        writeln!(f, "[options]").unwrap();
        writeln!(f, "Include = {}", inc.to_str().unwrap()).unwrap();
        writeln!(f, "[core]").unwrap();
        writeln!(f, "Include = {}", inc.to_str().unwrap()).unwrap();
        let pc = parse_pacman_conf(pc_path.to_str().unwrap()).unwrap();
        // options Include globs into a mirrorlist file with Server lines: no repo gets servers from it
        assert_eq!(pc.repos.len(), 1);
        let ml = parse_mirrorlist(inc.to_str().unwrap()).unwrap();
        assert_eq!(ml.reflector_cmd, "reflector --sort rate");
        assert_eq!(ml.servers.len(), 2);
        assert_eq!(ml.servers[0], "https://a.example/$repo/os/$arch");
    }

    #[test]
    fn reflector_missing_file_is_ok() {
        let rf = parse_reflector_conf("/nonexistent/reflector.conf").unwrap();
        assert!(!rf.exists);
    }

    #[test]
    fn repo_url_expansion() {
        assert_eq!(
            expand_repo_url("https://m.example/$repo/os/$arch/", "extra", "x86_64"),
            "https://m.example/extra/os/x86_64"
        );
    }

    #[test]
    fn missing_include_mkinitcpio_and_multiline_arrays() {
        let dir = temp_dir("missing");
        let pc_path = dir.join("pacman.conf");
        fs::write(
            &pc_path,
            "[options]\nInclude = /nonexistent/definitely-missing.conf\n[core]\nInclude = /etc/pacman.d/mirrorlist\n",
        )
        .unwrap();
        let pc = parse_pacman_conf(pc_path.to_str().unwrap()).unwrap();
        assert_eq!(pc.repos.len(), 1);
        assert_eq!(pc.repos[0].includes, vec!["/etc/pacman.d/mirrorlist"]);

        let mki = parse_mkinitcpio_conf(
            dir.join("missing-mkinitcpio.conf").to_str().unwrap(),
            dir.join("no-presets").to_str().unwrap(),
        )
        .unwrap();
        assert!(mki.compression.is_empty());
        assert!(mki.hooks.is_empty());
        assert!(mki.presets.is_empty());

        let mk_path = dir.join("mk.conf");
        fs::write(
            &mk_path,
            "BUILDENV=(distcc color ccache)\nOPTIONS=(!debug !lto)\nMAKEFLAGS=\"-j8\"\nCOMPRESSZST=(zstd -c -T0 --auto-threads=logical -)\n",
        )
        .unwrap();
        let mk = parse_makepkg_conf(mk_path.to_str().unwrap()).unwrap();
        assert!(mk.ccache_enabled && !mk.ccache_disabled);
        assert!(!mk.debug_enabled && !mk.lto_enabled);
        assert_eq!(mk.makeflags, "-j8");
        assert!(mk.compress_zst.starts_with("(zstd"));
    }

    #[test]
    fn pacman_self_include_terminates_and_defaults() {
        let dir = temp_dir("selfinc");
        let pc_path = dir.join("pacman.conf");
        let body = format!(
            "[options]\nInclude = {}\n[core]\nServer = https://a.example\n[core]\nServer = https://b.example\n",
            pc_path.to_string_lossy()
        );
        fs::write(&pc_path, body).unwrap();
        let pc = parse_pacman_conf(pc_path.to_str().unwrap()).unwrap();
        assert_eq!(pc.parallel_downloads, 1);
        assert!(!pc.has_parallel_downloads);
        assert_eq!(pc.cache_dirs, vec!["/var/cache/pacman/pkg"]);
        assert_eq!(pc.log_file, "/var/log/pacman.log");
        assert_eq!(pc.repos.len(), 1);
        assert_eq!(pc.repos[0].servers.len(), 2);

        let custom_path = dir.join("pacman-custom.conf");
        fs::write(
            &custom_path,
            "[options]\nLogFile = /tmp//custom-pacman.log\n",
        )
        .unwrap();
        let custom = parse_pacman_conf(custom_path.to_str().unwrap()).unwrap();
        assert_eq!(custom.log_file, "/tmp/custom-pacman.log");
    }

    #[test]
    fn reflector_multiple_countries_flags_and_missing_values() {
        let dir = temp_dir("reflector2");
        let rf_path = dir.join("reflector.conf");
        fs::write(
            &rf_path,
            "--country=IN --country SG\n-c JP\n--sort=rate\n--save=/x\n--protocol=any\n-l 10\n-p http\n--sort\n",
        )
        .unwrap();
        let rf = parse_reflector_conf(rf_path.to_str().unwrap()).unwrap();
        assert_eq!(rf.country, "IN,SG,JP");
        assert_eq!(rf.sort, "");
        assert_eq!(rf.save, "/x");
        assert_eq!(rf.proto, "http");
        assert_eq!(rf.latest, "10");
        assert!(rf.exists);
    }

    #[test]
    fn mkinitcpio_presets_sorted_and_multiline_hooks() {
        let dir = temp_dir("mki2");
        let mki_path = dir.join("mkinitcpio.conf");
        fs::write(
            &mki_path,
            "COMPRESSION='zstd'\nHOOKS=(base udev\n  autodetect # comment\n  filesystems)\n",
        )
        .unwrap();
        let preset_dir = dir.join("presets");
        fs::create_dir_all(&preset_dir).unwrap();
        fs::write(preset_dir.join("zeta.preset"), "").unwrap();
        fs::write(preset_dir.join("alpha.preset"), "").unwrap();
        fs::write(preset_dir.join("ignore.txt"), "").unwrap();
        fs::create_dir_all(preset_dir.join("dir.preset")).unwrap();
        let mki = parse_mkinitcpio_conf(mki_path.to_str().unwrap(), preset_dir.to_str().unwrap())
            .unwrap();
        assert_eq!(mki.compression, "zstd");
        assert_eq!(mki.hooks, vec!["base", "udev", "autodetect", "filesystems"]);
        assert_eq!(mki.presets, vec!["alpha.preset", "zeta.preset"]);
    }

    #[test]
    fn makepkg_missing_main_and_reset_vs_append_semantics() {
        let dir = temp_dir("mk2");
        let missing = dir.join("nope.conf");
        assert!(parse_makepkg_conf(missing.to_str().unwrap()).is_err());

        let mk_path = dir.join("makepkg.conf");
        fs::write(
            &mk_path,
            "OPTIONS=(debug lto)\nBUILDENV=(ccache)\nOPTIONS=(!debug)\nBUILDENV+=(!ccache)\n",
        )
        .unwrap();
        let mk = parse_makepkg_conf(mk_path.to_str().unwrap()).unwrap();
        // Non-append OPTIONS=(!debug) resets debug/lto first, then disables debug.
        assert!(!mk.debug_enabled);
        assert!(!mk.lto_enabled);
        // BUILDENV+=(!ccache) appends without resetting, disables ccache.
        assert!(!mk.ccache_enabled);
        assert!(mk.ccache_disabled);
    }

    #[test]
    fn include_rex_section_propagates_and_preheader_inherits() {
        let dir = temp_dir("rex");
        let child = dir.join("child.conf");
        fs::write(
            &child,
            "Server = https://pre.example/$repo/os/$arch\n[rex]\nServer = https://rex.example/$repo/os/$arch\n",
        )
        .unwrap();
        let pc_path = dir.join("pacman.conf");
        fs::write(
            &pc_path,
            format!(
                "[core]\nServer = https://core.example/$repo/os/$arch\nInclude = {}\nServer = https://after.example/$repo/os/$arch\n",
                child.to_string_lossy()
            ),
        )
        .unwrap();
        let pc = parse_pacman_conf(pc_path.to_str().unwrap()).unwrap();
        assert_eq!(pc.repos.len(), 2);
        let core = pc.repos.iter().find(|r| r.name == "core").unwrap();
        let rex = pc.repos.iter().find(|r| r.name == "rex").unwrap();
        assert_eq!(
            core.servers,
            vec![
                "https://core.example/$repo/os/$arch",
                "https://pre.example/$repo/os/$arch"
            ]
        );
        assert_eq!(
            rex.servers,
            vec![
                "https://rex.example/$repo/os/$arch",
                "https://after.example/$repo/os/$arch"
            ]
        );
        assert_eq!(core.includes, vec![child.to_string_lossy().to_string()]);
        assert!(core.includes_resolved);
    }

    #[test]
    fn multi_repo_can_reuse_mirrorlist_and_raw_includes_retained() {
        let dir = temp_dir("multirepo");
        let ml = dir.join("mirrorlist");
        fs::write(
            &ml,
            "Server = https://a.example/$repo/os/$arch\nServer = https://b.example/$repo/os/$arch\n",
        )
        .unwrap();
        let pc_path = dir.join("pacman.conf");
        fs::write(
            &pc_path,
            format!(
                "[core]\nInclude = {m}\n[extra]\nInclude = {m}\n[multilib]\nInclude = {m}\n",
                m = ml.to_string_lossy()
            ),
        )
        .unwrap();
        let pc = parse_pacman_conf(pc_path.to_str().unwrap()).unwrap();
        assert_eq!(pc.repos.len(), 3);
        for name in ["core", "extra", "multilib"] {
            let r = pc.repos.iter().find(|r| r.name == name).unwrap();
            assert_eq!(r.servers.len(), 2, "repo {} servers={:?}", name, r.servers);
            assert_eq!(r.includes, vec![ml.to_string_lossy().to_string()]);
            assert!(r.includes_resolved);
        }
        assert!(
            is_official_repo("core") && is_official_repo("extra") && is_official_repo("multilib")
        );
        assert!(!is_official_repo("rex"));
    }

    #[test]
    fn include_depth_cap_is_ten_nested_levels() {
        let dir = temp_dir("depth");
        let total = 13usize;
        for i in 0..total {
            let body = if i == 0 {
                format!(
                    "[core]\nInclude = {}\nServer = https://d{}.example/$repo/os/$arch\n",
                    dir.join(format!("f{}.conf", i + 1)).to_string_lossy(),
                    i
                )
            } else if i + 1 < total {
                format!(
                    "Include = {}\nServer = https://d{}.example/$repo/os/$arch\n",
                    dir.join(format!("f{}.conf", i + 1)).to_string_lossy(),
                    i
                )
            } else {
                format!("Server = https://d{}.example/$repo/os/$arch\n", i)
            };
            fs::write(dir.join(format!("f{}.conf", i)), body).unwrap();
        }
        let pc = parse_pacman_conf(dir.join("f0.conf").to_str().unwrap()).unwrap();
        let core = pc.repos.iter().find(|r| r.name == "core").unwrap();
        assert_eq!(core.servers.len(), 11, "servers={:?}", core.servers);
        assert!(core.servers.iter().any(|s| s.contains("d10.example")));
        assert!(!core.servers.iter().any(|s| s.contains("d11.example")));
        assert!(!core.servers.iter().any(|s| s.contains("d12.example")));
    }
}
