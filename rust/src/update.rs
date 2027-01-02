use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::ToSocketAddrs;
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::aur;
use crate::config::{self, PacmanConfig};
use crate::downloader::{self, BatchResult, Task};
use crate::metrics::{self, HookMetric, MirrorMetric, PacmanLogCursor, RunRecord};
use crate::tui::{self, Accent, LiveMirror, NodeStatus, UiConfig, UpdateUi};
use crate::ui_proto::UiMode;
use crate::util::{
    clean_path, create_dir_all_mode, create_temp_file, detect_arch, euid, exit_status_message,
    glob_expand, io_err_string, join_paths, mkdir_temp, num_cpus, round_100ms_string,
    user_cache_dir, which, Cancel, NS_PER_SEC,
};

#[derive(Clone, Debug)]
pub struct Options {
    pub sync: bool,
    pub dry_run: bool,
    pub no_install: bool,
    pub pacman_only: bool,
    pub aur_only: bool,
    pub aur_helper: bool,
    pub no_confirm_aur: bool,
    pub devel: bool,
    pub download_sig: bool,
    pub concurrency: i64,
    pub aur_jobs: i64,
    pub max_mirrors: i64,
    pub cache_dir: String,
    pub stall_sec: i64,
    pub plain: bool,
    pub renderer: crate::gfx::RendererMode,
    pub metrics_json: String,
    pub ui_mode: UiMode,
    pub ui_record: Option<std::path::PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            sync: true,
            dry_run: false,
            no_install: false,
            pacman_only: false,
            aur_only: false,
            aur_helper: false,
            no_confirm_aur: false,
            devel: false,
            download_sig: true,
            concurrency: 12,
            aur_jobs: 4,
            max_mirrors: 10,
            cache_dir: String::new(),
            stall_sec: 8,
            plain: false,
            renderer: crate::gfx::RendererMode::Auto,
            metrics_json: String::new(),
            ui_mode: UiMode::Builtin,
            ui_record: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub tasks: Vec<Task>,
    pub cached_count: usize,
}

fn parse_i64_or_zero(s: &str) -> i64 {
    let t = s.trim();
    if t.is_empty() {
        return 0;
    }
    let (neg, digits) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    match digits.parse::<u64>() {
        Ok(mag) => {
            if neg {
                if mag == (i64::MAX as u64) + 1 {
                    i64::MIN
                } else if mag <= i64::MAX as u64 {
                    -(mag as i64)
                } else {
                    0
                }
            } else if mag <= i64::MAX as u64 {
                mag as i64
            } else {
                0
            }
        }
        Err(_) => 0,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn go_path_base_str(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        if path.is_empty() {
            ".".to_string()
        } else {
            "/".to_string()
        }
    } else {
        match trimmed.rfind('/') {
            Some(i) => trimmed[i + 1..].to_string(),
            None => trimmed.to_string(),
        }
    }
}

pub fn extract_safe_url_file_name(raw: &str) -> Option<String> {
    let u = crate::net::parse_url(raw).ok()?;
    let scheme = u.scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if u.host.is_empty() {
        return None;
    }
    let decoded = percent_decode(&u.path);
    let fname = go_path_base_str(&decoded);
    if downloader::validate_file_name(&fname).is_err() {
        return None;
    }
    Some(fname)
}

fn package_in_dir(dir: &str, file_name: &str, expected_size: i64) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    let path = join_paths(&[dir, file_name]);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.is_file() {
            let size = meta.len() as i64;
            if expected_size <= 0 || size == expected_size {
                return Some(path);
            }
        }
    }
    None
}

fn sig_exists_non_empty(package_path: &str) -> bool {
    match fs::metadata(format!("{}.sig", package_path)) {
        Ok(meta) => meta.is_file() && meta.len() > 0,
        Err(_) => false,
    }
}

fn cached_package_available(
    cache_dir: &str,
    extra_dirs: &[String],
    file_name: &str,
    expected_size: i64,
    download_sig: bool,
) -> bool {
    if let Some(path) = package_in_dir(cache_dir, file_name, expected_size) {
        if !download_sig || sig_exists_non_empty(&path) {
            return true;
        }
        // The downloader would queue a SigJob for a target-cache package missing its .sig.
        return false;
    }
    for dir in extra_dirs {
        if package_in_dir(dir, file_name, expected_size).is_some() {
            return true;
        }
    }
    false
}

pub fn parse_upgrade_plan(
    output: &str,
    pc: &PacmanConfig,
    default_mirrors: &[String],
    arch: &str,
    max_mirrors: i64,
    download_sig: bool,
    cache_dir: &str,
) -> Plan {
    let mut parsed_inc: HashMap<String, Vec<String>> = HashMap::new();
    let mut load_include = |pattern: &str| -> Vec<String> {
        let mut matches = glob_expand(pattern);
        if matches.is_empty() {
            matches = vec![pattern.to_string()];
        }
        matches.sort();
        let mut out: Vec<String> = Vec::new();
        for m in matches {
            let clean = clean_path(&m);
            if clean == "/etc/pacman.d/mirrorlist" {
                out.extend(default_mirrors.iter().cloned());
                continue;
            }
            if let Some(cached) = parsed_inc.get(&clean) {
                out.extend(cached.iter().cloned());
                continue;
            }
            match config::parse_mirrorlist(&clean) {
                Ok(ml) => {
                    parsed_inc.insert(clean, ml.servers.clone());
                    out.extend(ml.servers);
                }
                Err(_) => {
                    parsed_inc.insert(clean, Vec::new());
                }
            }
        }
        out
    };

    let mut repo_mirrors: HashMap<String, Vec<String>> = HashMap::new();
    for r in &pc.repos {
        let mut list: Vec<String> = r.servers.clone();
        if !r.includes_resolved {
            for inc in &r.includes {
                list.extend(load_include(inc));
            }
        }
        if max_mirrors > 0 && list.len() as i64 > max_mirrors {
            list.truncate(max_mirrors as usize);
        }
        repo_mirrors.insert(r.name.clone(), list);
    }

    let mut extra_cache_dirs: Vec<String> = Vec::new();
    for d in std::iter::once(pc.cache_dir.as_str()).chain(pc.cache_dirs.iter().map(String::as_str))
    {
        if !d.is_empty() && d != cache_dir && !extra_cache_dirs.iter().any(|x| x == d) {
            extra_cache_dirs.push(d.to_string());
        }
    }

    let mut plan = Plan::default();
    for raw_line in output.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("::") || line.starts_with("warning:") {
            continue;
        }
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() >= 5 {
            let repo = parts[0].trim().to_string();
            let size = parse_i64_or_zero(parts[3].trim());
            let primary = parts[4].trim().to_string();
            if primary.starts_with("file://") {
                plan.cached_count += 1;
                continue;
            }
            if let Some(fname) = extract_safe_url_file_name(&primary) {
                if cached_package_available(
                    cache_dir,
                    &extra_cache_dirs,
                    &fname,
                    size,
                    download_sig,
                ) {
                    plan.cached_count += 1;
                    continue;
                }
                let custom_repo = if !config::is_official_repo(&repo) {
                    Some(repo.clone())
                } else {
                    None
                };
                plan.tasks.push(Task {
                    repo: repo.clone(),
                    custom_repo,
                    arch: arch.to_string(),
                    file_name: fname,
                    expected_size: size,
                    primary_url: primary,
                    mirrors: repo_mirrors.get(&repo).cloned().unwrap_or_default(),
                    download_sig,
                });
            }
            continue;
        }
        if line.starts_with("file://") {
            plan.cached_count += 1;
            continue;
        }
        if let Some(fname) = extract_safe_url_file_name(line) {
            if cached_package_available(cache_dir, &extra_cache_dirs, &fname, 0, download_sig) {
                plan.cached_count += 1;
                continue;
            }
            plan.tasks.push(Task {
                repo: String::new(),
                custom_repo: None,
                arch: arch.to_string(),
                file_name: fname,
                expected_size: 0,
                primary_url: line.to_string(),
                mirrors: Vec::new(),
                download_sig,
            });
        }
    }
    plan
}

#[derive(Default)]
struct AurPrefetch {
    outdated: Vec<aur::OutdatedPkg>,
    foreign: usize,
    synced: Option<aur::SyncResult>,
    err: Option<String>,
}

impl Clone for AurPrefetch {
    fn clone(&self) -> Self {
        AurPrefetch {
            outdated: self.outdated.clone(),
            foreign: self.foreign,
            synced: self.synced.clone(),
            err: self.err.clone(),
        }
    }
}

struct IsolatedDb {
    path: std::path::PathBuf,
}

impl Drop for IsolatedDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn copy_file(src: &str, dst: &str) -> std::io::Result<()> {
    let mut input = fs::File::open(src)?;
    let meta = input.metadata()?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dst)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
    }
    let times = fs::FileTimes::new()
        .set_accessed(meta.accessed()?)
        .set_modified(meta.modified()?);
    output.set_times(times)?;
    Ok(())
}

fn retrieval_failure_body(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix("error:")
        .or_else(|| trimmed.strip_prefix("warning:"))?
        .trim_start();
    if rest.starts_with("failed retrieving file '") || rest.starts_with("failed to retrieve file '")
    {
        Some(rest)
    } else {
        None
    }
}

fn is_transient_retrieval_error(line: &str) -> bool {
    retrieval_failure_body(line).is_some()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncFailure {
    Canceled,
    OfflineDns(String),
    Fallback(String),
}

fn is_sync_dns_text(lower: &str) -> bool {
    lower.contains("dns")
        || lower.contains("could not resolve host")
        || lower.contains("failed to lookup")
        || lower.contains("lookup address")
        || lower.contains("no such host")
        || lower.contains("name or service not known")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("failed to resolve")
        || lower.contains("nodename nor servname")
}

fn dns_retrieval_errors(stderr: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stderr.lines() {
        let trimmed = line.trim();
        if let Some(rest) = retrieval_failure_body(trimmed) {
            if is_sync_dns_text(&rest.to_ascii_lowercase()) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

fn disqualifies_offline_dns(stderr: &str) -> bool {
    const MARKERS: &[&str] = &[
        "sandbox",
        "setuid",
        "landlock",
        "gpg",
        "gpgme",
        "fakeroot",
        "unrecognized option",
        "cancel",
        "unable to lock database",
    ];
    let has_marker = |s: &str| {
        let lower = s.to_ascii_lowercase();
        MARKERS.iter().any(|m| lower.contains(m))
    };
    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = retrieval_failure_body(trimmed) {
            let reason = rest.rsplit_once(" : ").map(|(_, r)| r).unwrap_or(rest);
            if has_marker(reason) {
                return true;
            }
        } else if has_marker(trimmed) {
            return true;
        }
    }
    false
}

fn has_non_dns_retrieval_error(stderr: &str) -> bool {
    for line in stderr.lines() {
        let trimmed = line.trim();
        if let Some(rest) = retrieval_failure_body(trimmed) {
            if !is_sync_dns_text(&rest.to_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

fn non_transient_sync_errors(stderr: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_transient_retrieval_error(trimmed) {
            continue;
        }
        if trimmed.starts_with("error:") {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn isolated_sync_exit0_error(stderr: &str) -> Option<SyncFailure> {
    let errors = non_transient_sync_errors(stderr);
    if errors.is_empty() {
        None
    } else {
        Some(SyncFailure::Fallback(errors.join("\n")))
    }
}

fn is_sync_wrapper_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("warning: fatal error from")
        || lower.starts_with("error: failed to synchronize all databases (invalid url for server)")
        || lower.starts_with(
            "error: failed to synchronize all databases (failed to retrieve some files)",
        )
        || lower == "error: failed to synchronize all databases"
}

fn configured_repo_hosts(pc: &PacmanConfig) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut hosts: Vec<String> = Vec::new();
    for repo in &pc.repos {
        for server in &repo.servers {
            let s = server.trim();
            if s.to_ascii_lowercase().starts_with("file://") {
                continue;
            }
            if let Ok(u) = crate::net::parse_url(s) {
                let host = u.host.to_ascii_lowercase();
                if !host.is_empty() && seen.insert(host.clone()) {
                    hosts.push(host);
                }
            }
        }
    }
    hosts
}

fn host_is_local_or_ip(host: &str) -> bool {
    let bare = host.trim_matches(|c| c == '[' || c == ']');
    if bare.eq_ignore_ascii_case("localhost") || bare.to_ascii_lowercase().ends_with(".localhost") {
        return true;
    }
    bare.parse::<std::net::IpAddr>().is_ok()
}

fn all_hosts_fail_dns_with<F: Fn(&str) -> bool>(pc: &PacmanConfig, resolver: F) -> bool {
    let hosts = configured_repo_hosts(pc);
    if hosts.is_empty() || hosts.len() > 32 {
        return false;
    }
    for h in &hosts {
        if host_is_local_or_ip(h) {
            // localhost and IP literals count as resolvable, so DNS cannot be the sole failure.
            return false;
        }
        if resolver(h) {
            return false;
        }
    }
    true
}

fn host_dns_resolves_bounded(host: &str) -> bool {
    let host_owned = host.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let ok = (host_owned.as_str(), 443u16)
            .to_socket_addrs()
            .map(|mut it| it.next().is_some())
            .unwrap_or(false);
        let _ = tx.send(ok);
    });
    // Timeout is uncertain, not confirmed failure; treat as resolvable to fail closed to Fallback.
    rx.recv_timeout(Duration::from_millis(600)).unwrap_or(true)
}

fn classify_sync_stderr<F: Fn(&str) -> bool>(
    stderr: &str,
    pc: &PacmanConfig,
    resolver: F,
) -> Option<SyncFailure> {
    let dns = dns_retrieval_errors(stderr);
    let non_dns_retrieval = has_non_dns_retrieval_error(stderr);
    let ignore_wrappers = !dns.is_empty() && !non_dns_retrieval;
    let mut errors: Vec<String> = Vec::new();
    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_transient_retrieval_error(trimmed) {
            continue;
        }
        if ignore_wrappers && is_sync_wrapper_line(trimmed) {
            continue;
        }
        if trimmed.starts_with("error:") {
            errors.push(trimmed.to_string());
        }
    }
    if disqualifies_offline_dns(stderr) {
        if !errors.is_empty() {
            return Some(SyncFailure::Fallback(errors.join("\n")));
        }
        if let Some(first) = stderr.lines().map(|l| l.trim()).find(|l| !l.is_empty()) {
            return Some(SyncFailure::Fallback(first.to_string()));
        }
        return None;
    }
    if errors.is_empty() && !dns.is_empty() && !non_dns_retrieval {
        if all_hosts_fail_dns_with(pc, resolver) {
            return Some(SyncFailure::OfflineDns(dns.join("\n")));
        }
        return None;
    }
    if errors.is_empty() {
        None
    } else {
        Some(SyncFailure::Fallback(errors.join("\n")))
    }
}

fn run_isolated_sync_cmd(
    cancel: &Cancel,
    cmd: Command,
) -> Result<std::process::Output, SyncFailure> {
    crate::util::run_command_output_cancelable(cancel, cmd).map_err(|e| match e {
        crate::util::CommandError::Canceled => SyncFailure::Canceled,
        crate::util::CommandError::Io(msg) => SyncFailure::Fallback(msg),
    })
}

fn create_isolated_sync_db(
    cancel: &Cancel,
    quiet: bool,
    pc: &PacmanConfig,
) -> Result<(String, IsolatedDb), SyncFailure> {
    if which("fakeroot").is_none() {
        return Err(SyncFailure::Fallback("fakeroot not found".to_string()));
    }
    let tmp_path =
        mkdir_temp("pacbolt-db-").map_err(|e| SyncFailure::Fallback(io_err_string(&e)))?;
    let guard = IsolatedDb {
        path: tmp_path.clone(),
    };
    let tmp_str = tmp_path.to_string_lossy().into_owned();
    crate::util::chmod_path(&tmp_path, 0o700)
        .map_err(|e| SyncFailure::Fallback(io_err_string(&e)))?;
    std::os::unix::fs::symlink("/var/lib/pacman/local", tmp_path.join("local"))
        .map_err(|e| SyncFailure::Fallback(io_err_string(&e)))?;
    let sync_dir = tmp_path.join("sync");
    create_dir_all_mode(&sync_dir, 0o700).map_err(|e| SyncFailure::Fallback(io_err_string(&e)))?;
    if let Ok(entries) = fs::read_dir("/var/lib/pacman/sync") {
        for entry in entries.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_dir && (name.ends_with(".db") || name.ends_with(".db.sig")) {
                let _ = copy_file(
                    &entry.path().to_string_lossy(),
                    &sync_dir.join(&name).to_string_lossy(),
                );
            }
        }
    }
    if cancel.is_cancelled() {
        return Err(SyncFailure::Canceled);
    }
    if !quiet {
        println!("==> [pacman] Syncing isolated database (safe checkupdates mode)...");
    }
    // pacman 7+ enables Landlock + DownloadUser=alpm sandboxing when it sees euid==0
    // (which fakeroot emulates), causing `setuid(alpm)` / Landlock to fail for non-root users.
    // Pass `--disable-sandbox` (falling back for pacman < 7 if unrecognized).
    let run_sync = |disable_sandbox: bool| -> Result<std::process::Output, SyncFailure> {
        let mut cmd = Command::new("fakeroot");
        cmd.arg("--").arg("pacman").arg("-Sy");
        if disable_sandbox {
            cmd.arg("--disable-sandbox");
        }
        cmd.arg("--dbpath")
            .arg(&tmp_str)
            .arg("--logfile")
            .arg("/dev/null");
        run_isolated_sync_cmd(cancel, cmd)
    };
    let mut output = run_sync(true)?;
    let mut stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() && stderr_text.contains("unrecognized option '--disable-sandbox'") {
        output = run_sync(false)?;
        stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
    }
    if cancel.is_cancelled() {
        return Err(SyncFailure::Canceled);
    }
    if !output.status.success() {
        if let Some(failure) = classify_sync_stderr(&stderr_text, pc, host_dns_resolves_bounded) {
            return Err(failure);
        }
        return Err(SyncFailure::Fallback(format!(
            "isolated sync failed: {}",
            exit_status_message(output.status)
        )));
    }
    if let Some(failure) = isolated_sync_exit0_error(&stderr_text) {
        return Err(failure);
    }
    Ok((tmp_str, guard))
}

pub fn resolve_pkg_cache_dir(
    override_dir: &str,
    pc: &PacmanConfig,
) -> Result<(String, bool), String> {
    if !override_dir.is_empty() {
        let clean = clean_path(override_dir);
        return Ok((clean.clone(), clean != clean_path(&pc.cache_dir)));
    }
    if euid() == 0 && is_dir_writable(&pc.cache_dir) {
        return Ok((pc.cache_dir.clone(), false));
    }
    let base = user_cache_dir().map_err(|e| format!("resolve user cache dir: {}", e))?;
    if base.trim().is_empty() {
        return Err("resolve user cache dir: empty cache dir".to_string());
    }
    Ok((join_paths(&[&base, "pacbolt", "pkg"]), true))
}

pub fn is_dir_writable(dir: &str) -> bool {
    match create_temp_file(std::path::Path::new(dir), ".pacbolt-writecheck-", 0o600) {
        Ok((file, path)) => {
            drop(file);
            let _ = fs::remove_file(path);
            true
        }
        Err(_) => false,
    }
}

fn stderr_stdio() -> Stdio {
    use std::os::unix::io::FromRawFd;
    let fd = unsafe { libc::dup(libc::STDERR_FILENO) };
    if fd < 0 {
        return Stdio::inherit();
    }
    Stdio::from(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn run_pacman_install(
    cancel: &Cancel,
    pc: &PacmanConfig,
    staging_cache: &str,
    using_custom_cache: bool,
    ui: &Arc<UpdateUi>,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    // Always -Syu: live DB sync and upgrade happen atomically inside pacman (no partial upgrades).
    let mut args: Vec<String> = vec!["-Syu".to_string(), "--needed".to_string()];
    if using_custom_cache && !staging_cache.is_empty() {
        for d in &pc.cache_dirs {
            args.push("--cachedir".to_string());
            args.push(d.clone());
        }
        args.push("--cachedir".to_string());
        args.push(staging_cache.to_string());
    }
    let stdout_stdio = || {
        if ui.is_ndjson() {
            stderr_stdio()
        } else {
            Stdio::inherit()
        }
    };
    let status = if euid() == 0 {
        Command::new("pacman")
            .args(&args)
            .stdin(Stdio::inherit())
            .stdout(stdout_stdio())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("pacman install failed: {}", e))?
    } else {
        Command::new("sudo")
            .arg("pacman")
            .args(&args)
            .stdin(Stdio::inherit())
            .stdout(stdout_stdio())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("pacman install failed: {}", e))?
    };
    if !status.success() {
        return Err(format!(
            "pacman install failed: {}",
            exit_status_message(status)
        ));
    }
    Ok(())
}

fn run_aur_helper(cancel: &Cancel, ui: Option<&Arc<UpdateUi>>) -> Result<(), String> {
    let _ = cancel;
    for helper in ["paru", "yay"] {
        if let Some(path) = which(helper) {
            let msg = format!("==> [AUR] Running upgrade with {}...", helper);
            if let Some(u) = ui {
                u.info("aur-helper", &msg);
            } else {
                println!("{}", msg);
            }
            let stdout = if ui.map(|u| u.is_ndjson()).unwrap_or(false) {
                stderr_stdio()
            } else {
                Stdio::inherit()
            };
            let status = Command::new(&path)
                .arg("-Sua")
                .stdin(Stdio::inherit())
                .stdout(stdout)
                .stderr(Stdio::inherit())
                .status()
                .map_err(|e| e.to_string())?;
            if !status.success() {
                return Err(exit_status_message(status));
            }
            return Ok(());
        }
    }
    let msg = "==> [AUR] No AUR helper (paru/yay) found.";
    if let Some(u) = ui {
        u.info("aur-helper", msg);
    } else {
        println!("{}", msg);
    }
    Ok(())
}

fn run_aur_phase(
    cancel: &Cancel,
    opts: &Options,
    prefetched: Option<&AurPrefetch>,
    pc: Option<&PacmanConfig>,
    ui: Option<Arc<UpdateUi>>,
    telem: &mut RunTelemetry,
) -> Result<aur::BuildResult, String> {
    if opts.aur_helper {
        let banner = "[AUR] Running upgrade with AUR helper...";
        if let Some(ref u) = ui {
            u.start_node("aur-helper", "delegating to paru/yay...");
            u.suspend(banner);
        } else {
            println!("==> {}", banner);
        }
        let res = run_aur_helper(cancel, ui.as_ref());
        if let Some(ref u) = ui {
            u.resume();
            match &res {
                Ok(()) => {
                    u.finish_node("aur-helper", NodeStatus::Done, "AUR helper complete");
                }
                Err(e) => {
                    u.push_log("aur-helper", e);
                    u.finish_node("aur-helper", NodeStatus::Failed, e);
                }
            }
        }
        res?;
        return Ok(aur::BuildResult::default());
    }
    let log_file = match pc {
        Some(pc) => pc.log_file.clone(),
        None => config::parse_pacman_conf("/etc/pacman.conf")
            .map(|c| c.log_file)
            .unwrap_or_default(),
    };
    let mut build_opts = aur::BuildOptions {
        concurrency: opts.aur_jobs,
        dry_run: opts.dry_run,
        no_install: opts.no_install,
        no_confirm_aur: opts.no_confirm_aur,
        devel: opts.devel,
        log_file,
        ui: ui.clone(),
        ..Default::default()
    };
    if let Some(ap) = prefetched {
        build_opts.has_prechecked = true;
        build_opts.prechecked_outdated = ap.outdated.clone();
        build_opts.pre_synced = ap.synced.clone();
    }
    let mut res = aur::run(cancel, build_opts)?;
    telem.pacman_pkg_ops = telem.pacman_pkg_ops.saturating_add(res.pacman_pkg_ops);
    telem.pacman_txn_ms = telem.pacman_txn_ms.saturating_add(res.pacman_txn_ms);
    telem.hooks.extend(res.hooks.clone());
    if let Some(ap) = prefetched {
        if res.foreign_count == 0 {
            res.foreign_count = ap.foreign;
        }
    }
    telem.aur_foreign = res.foreign_count;
    telem.aur_outdated = res.outdated.len();
    telem.aur_built = res
        .pkg_metrics
        .iter()
        .filter(|m| m.status == "built")
        .count();
    telem.aur_cached = res.cached_count;
    telem.aur_failed = res.failed.len();
    telem.aur_layers = res.layers_count;
    telem.aur_packages = res.pkg_metrics.clone();
    if !res.failed.is_empty() {
        if let Some(ref u) = ui {
            u.info(
                "aur-check",
                &format!("==> [AUR] {} failure(s):", res.failed.len()),
            );
            for f in &res.failed {
                u.info("aur-check", &format!("    - {}: {}", f.name, f.err));
            }
        } else {
            println!("==> [AUR] {} failure(s):", res.failed.len());
            for f in &res.failed {
                println!("    - {}: {}", f.name, f.err);
            }
        }
        return Err(format!("{} AUR package(s) failed", res.failed.len()));
    }
    if !res.outdated.is_empty() && !opts.dry_run {
        let msg = format!(
            "==> [AUR] Finished in {} ({} built)",
            round_100ms_string(res.elapsed_ns),
            res.built_pkgs.len()
        );
        if let Some(ref u) = ui {
            u.info("aur-check", &msg);
        } else {
            println!("{}", msg);
        }
    }
    Ok(res)
}

fn short_host(raw: &str) -> String {
    if let Ok(u) = crate::net::parse_url(raw) {
        return u.host_port();
    }
    let mut s = raw.strip_prefix("https://").unwrap_or(raw);
    s = s.strip_prefix("http://").unwrap_or(s);
    if let Some(idx) = s.find(['/', '?', '#']) {
        s = &s[..idx];
    }
    if let Some(idx) = s.rfind('@') {
        s = &s[idx + 1..];
    }
    s.to_string()
}

#[derive(Clone)]
struct AttemptUiMeta {
    mirror: String,
    speed_bps: u64,
    started: Instant,
}

fn bytes_to_mib(bytes: i64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn bps_to_mibs(bps: u64) -> f64 {
    bps as f64 / (1024.0 * 1024.0)
}

fn short_pkg_label(file_name: &str) -> String {
    let mut base = file_name;
    for suf in [
        ".pkg.tar.zst",
        ".pkg.tar.xz",
        ".pkg.tar.gz",
        ".pkg.tar.bz2",
        ".pkg.tar.lz4",
        ".pkg.tar.lrz",
        ".pkg.tar.lzo",
        ".pkg.tar.Z",
    ] {
        if let Some(s) = base.strip_suffix(suf) {
            base = s;
            break;
        }
    }
    if let Some(idx) = base.find(".pkg.tar") {
        base = &base[..idx];
    }
    let mut parts: Vec<&str> = base.split('-').collect();
    if parts.len() > 3 {
        parts.pop();
        if parts.len() > 1 {
            parts.pop();
        }
    }
    let label = parts.join("-");
    if label.is_empty() {
        file_name.to_string()
    } else {
        label
    }
}

fn short_transfer_err(err: &str) -> String {
    let s = err.trim();
    if let Some(pos) = s.rfind(": ") {
        if s[..pos].contains("://") {
            return s[pos + 2..].trim().to_string();
        }
    }
    s.to_string()
}

fn attempt_done_ok_detail(http_status: u16, speed_bps: u64, bytes: i64) -> String {
    let label = match http_status {
        206 => "206 resumed".to_string(),
        200 => "200 OK".to_string(),
        0 => "partial reused".to_string(),
        other => format!("HTTP {}", other),
    };
    if speed_bps > 0 {
        format!("{} · {:.1} MiB/s", label, bps_to_mibs(speed_bps))
    } else {
        format!("{} · {:.1} MiB", label, bytes_to_mib(bytes))
    }
}

fn sanitize_sig_detail(detail: &str) -> String {
    let base = short_transfer_err(detail);
    let mut out = String::with_capacity(base.len());
    let mut rest = base.as_str();
    while let Some(pos) = rest.find("://") {
        let scheme_start = rest[..pos]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map(|i| i + 1)
            .unwrap_or(0);
        let scheme = &rest[scheme_start..pos];
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            out.push_str(&rest[..scheme_start]);
            let url_rest = &rest[scheme_start..];
            let end = url_rest.find(char::is_whitespace).unwrap_or(url_rest.len());
            out.push_str(&short_host(&url_rest[..end]));
            rest = &url_rest[end..];
        } else {
            out.push_str(&rest[..pos + 3]);
            rest = &rest[pos + 3..];
        }
    }
    out.push_str(rest);
    out
}

#[derive(Default)]
struct RunTelemetry {
    official_downloaded: usize,
    official_cached: usize,
    official_failed: usize,
    bytes_downloaded: i64,
    avg_speed_mbs: f64,
    mirror_failovers: usize,
    mirrors: Vec<MirrorMetric>,
    aur_foreign: usize,
    aur_outdated: usize,
    aur_built: usize,
    aur_cached: usize,
    aur_failed: usize,
    aur_layers: usize,
    aur_packages: Vec<metrics::AurPkgMetric>,
    pacman_pkg_ops: usize,
    pacman_txn_ms: u64,
    hooks: Vec<HookMetric>,
}

#[allow(clippy::too_many_arguments)]
fn run_pacman_install_attributed(
    cancel: &Cancel,
    pc: &PacmanConfig,
    cache_dir: &str,
    using_custom_cache: bool,
    banner: &str,
    ok_default_detail: &str,
    ui: &Arc<UpdateUi>,
    telem: &mut RunTelemetry,
) -> Result<(), String> {
    let log_path = PacmanLogCursor::resolve_path(&pc.log_file);
    let cursor = PacmanLogCursor::capture(&log_path);
    let syu_start_ms = ui.elapsed_ms();
    if ui.is_interactive() {
        ui.suspend(banner);
    } else {
        println!("==> {}", banner);
        let _ = std::io::stdout().flush();
    }
    let syu_res = run_pacman_install(cancel, pc, cache_dir, using_custom_cache, ui);
    let syu_end_unix = metrics::now_unix_secs() as i64;
    let syu_end_ms = ui.elapsed_ms().max(syu_start_ms);
    ui.resume();
    let syu_dur_ms = syu_end_ms.saturating_sub(syu_start_ms);
    let mut delta = cursor.read_delta(syu_dur_ms, syu_end_unix);
    for h in &mut delta.hooks {
        if h.source.is_empty() {
            h.source = "syu".to_string();
        }
    }

    telem.pacman_pkg_ops = telem.pacman_pkg_ops.saturating_add(delta.pkg_ops);
    telem.pacman_txn_ms = telem.pacman_txn_ms.saturating_add(delta.txn_ms);
    telem.hooks.extend(delta.hooks.clone());

    if delta.pkg_ops > 0 || delta.txn_ms >= 500 {
        let st = syu_start_ms
            .saturating_add(delta.txn_start_offset_ms)
            .min(syu_end_ms);
        let en = st.saturating_add(delta.txn_ms).min(syu_end_ms);
        ui.add_child_span_after(
            "syu",
            "alpm:txn",
            "[alpm]",
            "ALPM unpack",
            Accent::Orange,
            NodeStatus::Done,
            st,
            en,
            &format!("{} pkg(s)", delta.pkg_ops),
        );
    }

    let mut slow_idxs: Vec<usize> = delta
        .hooks
        .iter()
        .enumerate()
        .filter(|(_, h)| h.duration_ms >= 1000)
        .map(|(i, _)| i)
        .collect();
    if slow_idxs.len() > 8 {
        slow_idxs.sort_by(|&a, &b| delta.hooks[b].duration_ms.cmp(&delta.hooks[a].duration_ms));
        slow_idxs.truncate(8);
        slow_idxs.sort_unstable();
    }
    for i in slow_idxs {
        let h = &delta.hooks[i];
        let st = syu_start_ms
            .saturating_add(h.start_offset_ms)
            .min(syu_end_ms);
        let en = st.saturating_add(h.duration_ms).min(syu_end_ms);
        ui.add_child_span_after(
            "syu",
            &format!("hook:{}:{}", i, h.name),
            "[hook]",
            &h.name,
            Accent::Amber,
            NodeStatus::Done,
            st,
            en,
            &format!("{} hook", h.phase),
        );
    }

    let detail = if delta.pkg_ops > 0 || !delta.hooks.is_empty() {
        if let Some(slowest) = delta
            .hooks
            .iter()
            .filter(|h| h.duration_ms >= 1000)
            .max_by_key(|h| h.duration_ms)
        {
            format!(
                "{} pkg(s) · {} hook(s) ({} {})",
                delta.pkg_ops,
                delta.hooks.len(),
                slowest.name,
                round_100ms_string((slowest.duration_ms as i64).saturating_mul(1_000_000))
            )
        } else {
            format!("{} pkg(s) · {} hook(s)", delta.pkg_ops, delta.hooks.len())
        }
    } else {
        ok_default_detail.to_string()
    };

    match syu_res {
        Ok(()) => {
            ui.finish_node("syu", NodeStatus::Done, &detail);
            Ok(())
        }
        Err(e) => {
            ui.push_log("syu", &e);
            ui.finish_node("syu", NodeStatus::Failed, &e);
            Err(e)
        }
    }
}

pub fn run(cancel: &Cancel, opts: Options) -> Result<(), String> {
    let mut opts = opts;
    if opts.concurrency <= 0 {
        opts.concurrency = 12;
    }
    if opts.aur_jobs <= 0 {
        opts.aur_jobs = 6;
    }
    if opts.max_mirrors <= 0 {
        opts.max_mirrors = 10;
    }
    if opts.stall_sec <= 0 {
        opts.stall_sec = 8;
    }

    let aur_cancel = cancel.child();
    let handle_slot: Mutex<Option<JoinHandle<AurPrefetch>>> = Mutex::new(None);
    let interactive_tui = tui::should_enable_tui(opts.plain, opts.dry_run);
    let title = if opts.aur_only {
        "pacbolt update --aur-only"
    } else if opts.pacman_only {
        "pacbolt update --pacman-only"
    } else {
        "pacbolt update"
    };
    let ui = UpdateUi::start_with_config(
        cancel,
        interactive_tui,
        title,
        UiConfig {
            renderer: opts.renderer,
            ui_mode: opts.ui_mode.clone(),
            record_path: opts.ui_record.clone(),
        },
    )?;
    let mut telem = RunTelemetry::default();
    let result = run_inner(cancel, &aur_cancel, &opts, &handle_slot, &ui, &mut telem);
    if result.is_err() {
        aur_cancel.cancel();
        // Drop the prefetch handle so an error path never blocks on in-flight HTTP.
    } else if let Some(h) = handle_slot.into_inner().unwrap() {
        let _ = h.join();
    }
    ui.set_aur_pkg_metrics(telem.aur_packages.clone());

    if !opts.dry_run {
        let mode = if opts.no_install {
            "no-install"
        } else if opts.aur_only {
            "aur-only"
        } else if opts.pacman_only {
            "pacman-only"
        } else {
            "full"
        };
        let rec = RunRecord {
            timestamp_unix: metrics::now_unix_secs(),
            version: crate::VERSION.to_string(),
            command: "update".to_string(),
            mode: mode.to_string(),
            success: result.is_ok(),
            error: result.as_ref().err().cloned().unwrap_or_default(),
            duration_ms: ui.elapsed_ms(),
            official_downloaded: telem.official_downloaded,
            official_cached: telem.official_cached,
            official_failed: telem.official_failed,
            bytes_downloaded: telem.bytes_downloaded,
            avg_speed_mbs: telem.avg_speed_mbs,
            peak_speed_mbs: ui.peak_speed_mbs(),
            mirror_failovers: telem.mirror_failovers,
            aur_foreign: telem.aur_foreign,
            aur_outdated: telem.aur_outdated,
            aur_built: telem.aur_built,
            aur_cached: telem.aur_cached,
            aur_failed: telem.aur_failed,
            aur_layers: telem.aur_layers,
            peak_rss_kib: ui.peak_rss_kib(),
            cpu_cores: num_cpus(),
            pacman_pkg_ops: telem.pacman_pkg_ops,
            pacman_txn_ms: telem.pacman_txn_ms,
            hooks: telem.hooks,
            mirrors: telem.mirrors,
            aur_packages: telem.aur_packages,
            spans: ui.snapshot_spans(),
        };
        if let Some(ledger) = metrics::record_run(&rec, &opts.metrics_json) {
            ui.set_ledger_note(&format!(
                "telemetry recorded ({}) · inspect with `pacbolt metrics`",
                ledger
            ));
        }
    }

    let up_to_date = result.is_ok()
        && !opts.aur_helper
        && telem.official_downloaded == 0
        && telem.official_cached == 0
        && telem.official_failed == 0
        && telem.pacman_pkg_ops == 0
        && telem.aur_outdated == 0
        && telem.aur_built == 0
        && telem.aur_cached == 0
        && telem.aur_failed == 0;
    let outcome = tui::FinishOutcome {
        success: result.is_ok(),
        up_to_date,
        error: result.as_ref().err().cloned().unwrap_or_default(),
        official_downloaded: telem.official_downloaded,
        official_cached: telem.official_cached,
        official_failed: telem.official_failed,
        bytes_downloaded: telem.bytes_downloaded,
        mirror_failovers: telem.mirror_failovers,
        pacman_pkg_ops: telem.pacman_pkg_ops,
        pacman_txn_ms: telem.pacman_txn_ms,
        aur_foreign: telem.aur_foreign,
        aur_outdated: telem.aur_outdated,
        aur_built: telem.aur_built,
        aur_cached: telem.aur_cached,
        aur_failed: telem.aur_failed,
        no_install: opts.no_install,
    };
    ui.finish_with_outcome(outcome);
    result
}

fn run_inner(
    cancel: &Cancel,
    aur_cancel: &Cancel,
    opts: &Options,
    handle_slot: &Mutex<Option<JoinHandle<AurPrefetch>>>,
    ui: &Arc<UpdateUi>,
    telem: &mut RunTelemetry,
) -> Result<(), String> {
    let run_aur = !opts.pacman_only;
    if (opts.aur_only || run_aur) && euid() == 0 && !opts.dry_run {
        return Err("do not run pacbolt update (with AUR) as root; use a normal user (pacbolt invokes sudo only for pacman) or pass --pacman-only".to_string());
    }

    if opts.aur_only {
        let res = run_aur_phase(cancel, opts, None, None, Some(ui.clone()), telem)?;
        telem.aur_foreign = res.foreign_count;
        telem.aur_outdated = res.outdated.len();
        telem.aur_built = res
            .pkg_metrics
            .iter()
            .filter(|m| m.status == "built")
            .count();
        telem.aur_cached = res.cached_count;
        telem.aur_failed = res.failed.len();
        telem.aur_layers = res.layers_count;
        telem.aur_packages = res.pkg_metrics;
        return Ok(());
    }

    let pc = config::parse_pacman_conf("/etc/pacman.conf")
        .map_err(|e| format!("read /etc/pacman.conf: {}", e))?;
    let ml = config::parse_mirrorlist("/etc/pacman.d/mirrorlist").unwrap_or_default();

    // Seed initial NOM tree + Waterfall timeline nodes
    if opts.sync {
        ui.add_node(
            "sync",
            "[sync]",
            "isolated DB sync",
            Accent::Cyan,
            NodeStatus::Queued,
        );
    }
    ui.add_node(
        "plan",
        "[plan]",
        "upgrade plan",
        Accent::Cyan,
        NodeStatus::Queued,
    );
    ui.add_node(
        "fetch",
        "[fetch]",
        &format!("multi-mirror ×{}", opts.concurrency),
        Accent::Green,
        NodeStatus::Queued,
    );
    if !opts.no_install {
        ui.add_node(
            "syu",
            "[syu]",
            "sudo pacman -Syu",
            Accent::Orange,
            NodeStatus::Queued,
        );
    }
    if run_aur && !opts.aur_helper {
        ui.add_node(
            "aur-check",
            "[aur:rpc]",
            "AUR RPC v5 + clone",
            Accent::Amber,
            NodeStatus::Queued,
        );
    } else if run_aur && opts.aur_helper {
        ui.add_node(
            "aur-helper",
            "[aur]",
            "AUR helper (paru/yay)",
            Accent::Amber,
            NodeStatus::Queued,
        );
    }

    if run_aur && !opts.aur_helper {
        if let Ok((aur_cache_dir, _)) = aur::default_cache_dirs() {
            let child = aur_cancel.clone();
            let dry_run = opts.dry_run;
            let devel = opts.devel;
            let aur_jobs = opts.aur_jobs;
            let ui_bg = ui.clone();
            let handle = std::thread::spawn(move || {
                ui_bg.start_node("aur-check", "querying foreign packages...");
                let mut ap = AurPrefetch::default();
                let foreign = match aur::list_foreign(&child) {
                    Ok(f) => f,
                    Err(e) => {
                        ui_bg.push_log("aur-check", &e);
                        ui_bg.finish_node("aur-check", NodeStatus::Failed, &e);
                        ap.err = Some(e);
                        return ap;
                    }
                };
                ap.foreign = foreign.len();
                if foreign.is_empty() {
                    ui_bg.finish_node("aur-check", NodeStatus::Done, "0 foreign pkgs");
                    return ap;
                }
                ui_bg.update_detail(
                    "aur-check",
                    &format!("RPC v5 check ({} foreign)...", foreign.len()),
                );
                let rpc_url = aur::default_rpc_url();
                let (outdated, info) =
                    match aur::check_outdated_with_vcs(&child, &foreign, &rpc_url, devel) {
                        Ok(v) => v,
                        Err(e) => {
                            ui_bg.push_log("aur-check", &e);
                            ui_bg.finish_node("aur-check", NodeStatus::Failed, &e);
                            ap.err = Some(e);
                            return ap;
                        }
                    };
                let outdated = if outdated.is_empty() {
                    outdated
                } else {
                    ui_bg.update_detail("aur-check", "resolving transitive AUR deps...");
                    match aur::resolve_transitive_aur_deps(&child, &outdated, &rpc_url, Some(&info))
                    {
                        Ok(expanded) => expanded,
                        Err(e) => {
                            ui_bg.push_log("aur-check", &e);
                            ui_bg.finish_node("aur-check", NodeStatus::Failed, &e);
                            ap.err = Some(e);
                            return ap;
                        }
                    }
                };
                ap.outdated = outdated;
                ui_bg.set_aur_outdated(ap.outdated.len());
                if !ap.outdated.is_empty() && !dry_run {
                    ui_bg.update_detail(
                        "aur-check",
                        &format!("cloning {} PKGBUILD(s)...", ap.outdated.len()),
                    );
                    let git_base = aur::default_git_base_url();
                    let sr =
                        aur::sync_repos(&child, &ap.outdated, &aur_cache_dir, &git_base, aur_jobs);
                    ap.synced = Some(sr);
                }
                ui_bg.finish_node(
                    "aur-check",
                    NodeStatus::Done,
                    &format!("{} foreign · {} outdated", ap.foreign, ap.outdated.len()),
                );
                ap
            });
            *handle_slot.lock().unwrap() = Some(handle);
        }
    }

    let mut db_guard: Option<IsolatedDb> = None;
    let mut db_path = String::new();
    let mut isolated_sync_failed = false;
    if opts.sync {
        ui.start_node("sync", "fakeroot pacman -Sy --disable-sandbox...");
        match create_isolated_sync_db(cancel, ui.is_interactive(), &pc) {
            Ok((path, guard)) => {
                db_path = path;
                db_guard = Some(guard);
                ui.finish_node(
                    "sync",
                    NodeStatus::Done,
                    &format!("{} repo(s) synced cleanly", pc.repos.len()),
                );
            }
            Err(SyncFailure::Canceled) => {
                ui.push_log("sync", "context canceled");
                ui.finish_node("sync", NodeStatus::Failed, "context canceled");
                return Err("context canceled".to_string());
            }
            Err(SyncFailure::OfflineDns(e)) => {
                let msg = format!("offline DNS failure: {}", e);
                ui.push_log("sync", &msg);
                ui.finish_node("sync", NodeStatus::Failed, &msg);
                return Err(msg);
            }
            Err(SyncFailure::Fallback(e)) => {
                ui.push_log("sync", &e);
                // Issue #2: never silently plan against a stale local DB for --no-install/--dry-run;
                // for live update, hand off directly to atomic `sudo pacman -Syu --needed`.
                if opts.no_install || opts.dry_run {
                    ui.finish_node("sync", NodeStatus::Failed, &e);
                    return Err(format!(
                        "isolated DB sync failed (refusing stale plan): {}",
                        e
                    ));
                }
                isolated_sync_failed = true;
                ui.finish_node(
                    "sync",
                    NodeStatus::Warn,
                    "sync unavailable — handing off to sudo pacman -Syu",
                );
                ui.info(
                    "sync",
                    &format!(
                        "==> [pacman] Note: isolated DB sync unavailable ({}); handing off directly to atomic sudo pacman -Syu --needed",
                        e
                    ),
                );
            }
        }
    }

    if isolated_sync_failed {
        ui.finish_node("plan", NodeStatus::Warn, "skipped (direct pacman -Syu)");
        ui.finish_node("fetch", NodeStatus::Warn, "skipped (direct pacman -Syu)");
        ui.finish_fetch_telemetry();
        ui.start_node("syu", "awaiting interactive sudo pacman -Syu...");
        run_pacman_install_attributed(
            cancel,
            &pc,
            "",
            false,
            "[pacman] Handing off directly to atomic: sudo pacman -Syu --needed",
            "atomic pacman -Syu complete",
            ui,
            telem,
        )?;
    } else {
        ui.start_node("plan", "pacman -Sup...");
        ui.info("plan", "==> [pacman] Computing upgrade plan...");
        let mut plan_args: Vec<String> = vec![
            "-Sup".to_string(),
            "--print-format".to_string(),
            "%r|%n|%v|%s|%l".to_string(),
        ];
        if !db_path.is_empty() {
            plan_args.push("--dbpath".to_string());
            plan_args.push(db_path.clone());
        }
        let mut plan_cmd = Command::new("pacman");
        plan_cmd.args(&plan_args);
        let plan_out = match crate::util::run_command_output_cancelable(cancel, plan_cmd) {
            Ok(out) => out,
            Err(crate::util::CommandError::Canceled) => {
                ui.push_log("plan", "context canceled");
                ui.finish_node("plan", NodeStatus::Failed, "context canceled");
                return Err("context canceled".to_string());
            }
            Err(crate::util::CommandError::Io(e)) => {
                return Err(format!("pacman -Sup failed: {}", e));
            }
        };
        if !plan_out.status.success() {
            let msg = String::from_utf8_lossy(&plan_out.stderr).trim().to_string();
            let err_s = if !msg.is_empty() {
                format!("pacman -Sup failed: {}", msg)
            } else {
                format!(
                    "pacman -Sup failed: {}",
                    exit_status_message(plan_out.status)
                )
            };
            ui.push_log("plan", &err_s);
            ui.finish_node("plan", NodeStatus::Failed, &err_s);
            return Err(err_s);
        }

        let arch = detect_arch();
        let (cache_dir, using_custom_cache) = match resolve_pkg_cache_dir(&opts.cache_dir, &pc) {
            Ok(v) => v,
            Err(e) => {
                if !opts.dry_run {
                    return Err(e);
                }
                ui.push_log("plan", &format!("cache dir resolution fallback: {}", e));
                ui.info(
                    "plan",
                    &format!(
                        "==> [pacman] Warning: {}; inspecting configured cache dirs only",
                        e
                    ),
                );
                (pc.cache_dir.clone(), false)
            }
        };
        let plan = parse_upgrade_plan(
            &String::from_utf8_lossy(&plan_out.stdout),
            &pc,
            &ml.servers,
            &arch,
            opts.max_mirrors,
            opts.download_sig,
            &cache_dir,
        );
        let has_official_upgrades = !plan.tasks.is_empty() || plan.cached_count > 0;
        let total_size: i64 = plan.tasks.iter().map(|t| t.expected_size).sum();
        ui.finish_node(
            "plan",
            NodeStatus::Done,
            &format!(
                "{} to fetch ({:.1} MiB) · {} cached",
                plan.tasks.len(),
                total_size as f64 / (1024.0 * 1024.0),
                plan.cached_count
            ),
        );

        if !has_official_upgrades {
            ui.finish_node("fetch", NodeStatus::Done, "up to date");
            ui.finish_fetch_telemetry();
            if !opts.no_install {
                ui.finish_node("syu", NodeStatus::Done, "up to date");
            }
            ui.info(
                "plan",
                "==> [pacman] Official repo packages are up to date.",
            );
        } else if plan.tasks.is_empty() && plan.cached_count > 0 {
            telem.official_cached = plan.cached_count;
            ui.finish_node(
                "fetch",
                NodeStatus::Done,
                &format!("{} cached (0 MiB net)", plan.cached_count),
            );
            ui.finish_fetch_telemetry();
            ui.info(
                "fetch",
                &format!(
                    "==> [pacman] {} official package(s) already cached; skipping download.",
                    plan.cached_count
                ),
            );
            if !opts.dry_run && !opts.no_install {
                ui.start_node("syu", "sudo pacman -Syu --needed");
                run_pacman_install_attributed(
                    cancel,
                    &pc,
                    &cache_dir,
                    using_custom_cache,
                    "[pacman] Running atomic: sudo pacman -Syu --needed",
                    "atomic install complete",
                    ui,
                    telem,
                )?;
            }
        } else {
            ui.info(
                "fetch",
                &format!(
                    "==> [pacman] {} package(s) to fetch ({:.1} MiB total, {} already cached) across up to {} mirrors (concurrency={})",
                    plan.tasks.len(),
                    total_size as f64 / (1024.0 * 1024.0),
                    plan.cached_count,
                    opts.max_mirrors,
                    opts.concurrency
                ),
            );
            if opts.dry_run {
                for t in &plan.tasks {
                    ui.info(
                        "fetch",
                        &format!(
                            "  [{}] {} ({:.2} MiB, {} mirrors)",
                            t.repo,
                            t.file_name,
                            t.expected_size as f64 / (1024.0 * 1024.0),
                            t.mirrors.len()
                        ),
                    );
                }
            } else {
                let extra_caches = if using_custom_cache {
                    pc.cache_dirs.clone()
                } else {
                    Vec::new()
                };
                ui.start_node(
                    "fetch",
                    &format!("0/{} pkgs · starting mirrors...", plan.tasks.len()),
                );
                // Keep large package sweeps compact; 1–12 package runs show real pkg spans immediately.
                ui.set_node_collapsed("fetch", plan.tasks.len() > 12);
                ui.info(
                    "fetch",
                    &format!("==> [pacman] Downloading into {}", cache_dir),
                );
                let print_mu = Arc::new(Mutex::new(None::<Instant>));
                let print_mu2 = print_mu.clone();
                let ui_dl = ui.clone();
                let ui_ev = ui.clone();
                let attempt_meta: Arc<Mutex<HashMap<(usize, usize), AttemptUiMeta>>> =
                    Arc::new(Mutex::new(HashMap::new()));
                let is_tui = ui.is_interactive();
                let progress_cb: Arc<dyn Fn(downloader::Progress) + Send + Sync> = Arc::new(
                    move |p: downloader::Progress| {
                        let pct = if p.bytes_total > 0 {
                            ((p.bytes_done as f64 / p.bytes_total as f64) * 100.0).min(100.0)
                        } else {
                            0.0
                        };
                        let live_mirrors: Vec<LiveMirror> = p
                            .top_mirrors
                            .iter()
                            .map(|m| LiveMirror {
                                host: short_host(&m.url),
                                custom_repo: m.custom_repo.clone(),
                                downloads: m.downloads,
                                failures: m.failures,
                                ewma_mbs: m.ewma_speed / (1024.0 * 1024.0),
                                cooldown: m.cooldown,
                            })
                            .collect();
                        ui_dl.set_download_telemetry(
                            p.done_packages,
                            p.total_packages,
                            p.skipped_cached,
                            p.bytes_done,
                            p.bytes_total,
                            p.speed_mbs,
                            p.failed,
                            p.active_workers,
                            p.mirror_failovers,
                            live_mirrors,
                        );
                        ui_dl.update_detail(
                            "fetch",
                            &format!(
                                "{}/{} pkgs ({:4.1}%) · {:.1}/{:.1} MiB · {:.2} MiB/s",
                                p.done_packages,
                                p.total_packages,
                                pct,
                                p.bytes_done as f64 / (1024.0 * 1024.0),
                                p.bytes_total as f64 / (1024.0 * 1024.0),
                                p.speed_mbs
                            ),
                        );
                        if is_tui {
                            return;
                        }
                        let mut last_guard = print_mu2.lock().unwrap();
                        let now = Instant::now();
                        if p.done_packages < p.total_packages {
                            if let Some(last) = *last_guard {
                                if now.duration_since(last) < Duration::from_millis(250) {
                                    return;
                                }
                            }
                        }
                        *last_guard = Some(now);
                        print!(
                            "\r    [{}/{} pkgs] {:5.1}% | {:.1}/{:.1} MiB | {:.2} MiB/s | cached={} fail={}   ",
                            p.done_packages,
                            p.total_packages,
                            pct,
                            p.bytes_done as f64 / (1024.0 * 1024.0),
                            p.bytes_total as f64 / (1024.0 * 1024.0),
                            p.speed_mbs,
                            p.skipped_cached,
                            p.failed
                        );
                        let _ = std::io::stdout().flush();
                    },
                );
                let event_cb: Arc<dyn Fn(downloader::TransferEvent) + Send + Sync> = {
                    let ui_ev = ui_ev.clone();
                    let meta = attempt_meta.clone();
                    Arc::new(move |ev: downloader::TransferEvent| {
                        use downloader::TransferEvent as E;
                        match ev {
                            E::PkgCached {
                                task_idx,
                                file_name,
                                bytes,
                                ..
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                let created = ui_ev.add_child_node(
                                    Some("fetch"),
                                    &pkg_id,
                                    "[cache]",
                                    &short_pkg_label(&file_name),
                                    Accent::Amber,
                                    NodeStatus::Done,
                                );
                                ui_ev.update_detail(
                                    &pkg_id,
                                    &format!("cached · {:.1} MiB", bytes_to_mib(bytes)),
                                );
                                if created {
                                    ui_ev.set_node_collapsed(&pkg_id, true);
                                }
                            }
                            E::PkgStart {
                                task_idx,
                                file_name,
                                expected_bytes,
                                ..
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                let created = ui_ev.add_child_node(
                                    Some("fetch"),
                                    &pkg_id,
                                    "[pkg]",
                                    &short_pkg_label(&file_name),
                                    Accent::Cyan,
                                    NodeStatus::Running,
                                );
                                let detail = if expected_bytes > 0 {
                                    format!("{:.1} MiB · connecting…", bytes_to_mib(expected_bytes))
                                } else {
                                    "connecting…".to_string()
                                };
                                ui_ev.update_detail(&pkg_id, &detail);
                                if created {
                                    ui_ev.set_node_collapsed(&pkg_id, true);
                                }
                            }
                            E::PkgAttemptStart {
                                task_idx,
                                attempt,
                                mirror,
                                resume_from,
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                let try_id = format!("fetch:try:{}:{}", task_idx, attempt);
                                let host_raw = short_host(&mirror);
                                let host = if host_raw.is_empty() {
                                    "mirror".to_string()
                                } else {
                                    host_raw
                                };
                                let accent = if attempt > 1 {
                                    Accent::Amber
                                } else {
                                    Accent::Cyan
                                };
                                ui_ev.add_child_node(
                                    Some(&pkg_id),
                                    &try_id,
                                    &format!("[try {}]", attempt),
                                    &host,
                                    accent,
                                    NodeStatus::Running,
                                );
                                let detail = if resume_from > 0 {
                                    format!("resume +{:.1} MiB", bytes_to_mib(resume_from))
                                } else {
                                    "connecting".to_string()
                                };
                                ui_ev.update_detail(&try_id, &detail);
                                if attempt > 1 {
                                    ui_ev.set_node_collapsed(&pkg_id, false);
                                }
                                meta.lock().unwrap().insert(
                                    (task_idx, attempt),
                                    AttemptUiMeta {
                                        mirror,
                                        speed_bps: 0,
                                        started: Instant::now(),
                                    },
                                );
                            }
                            E::PkgAttemptProgress {
                                task_idx,
                                attempt,
                                bytes_done,
                                expected_bytes,
                                speed_bps,
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                let try_id = format!("fetch:try:{}:{}", task_idx, attempt);
                                let expected = expected_bytes.max(bytes_done).max(1);
                                ui_ev.update_detail(
                                    &try_id,
                                    &format!(
                                        "{:.1}/{:.1} MiB · {:.1} MiB/s",
                                        bytes_to_mib(bytes_done),
                                        bytes_to_mib(expected),
                                        bps_to_mibs(speed_bps)
                                    ),
                                );
                                ui_ev.record_node_speed(&try_id, speed_bps);
                                let host = {
                                    let mut g = meta.lock().unwrap();
                                    let e = g.entry((task_idx, attempt)).or_insert_with(|| {
                                        AttemptUiMeta {
                                            mirror: String::new(),
                                            speed_bps: 0,
                                            started: Instant::now(),
                                        }
                                    });
                                    e.speed_bps = speed_bps;
                                    let h = short_host(&e.mirror);
                                    if h.is_empty() {
                                        "mirror".to_string()
                                    } else {
                                        h
                                    }
                                };
                                ui_ev.record_node_speed(&pkg_id, speed_bps);
                                ui_ev.update_detail(
                                    &pkg_id,
                                    &format!(
                                        "{:.1} MiB @ {} · {:.1} MiB/s",
                                        bytes_to_mib(bytes_done),
                                        host,
                                        bps_to_mibs(speed_bps)
                                    ),
                                );
                            }
                            E::PkgAttemptDone {
                                task_idx,
                                attempt,
                                mirror,
                                http_status,
                                ok,
                                bytes,
                                err,
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                let try_id = format!("fetch:try:{}:{}", task_idx, attempt);
                                let speed_bps = {
                                    let mut g = meta.lock().unwrap();
                                    let e = g.entry((task_idx, attempt)).or_insert_with(|| {
                                        AttemptUiMeta {
                                            mirror: mirror.clone(),
                                            speed_bps: 0,
                                            started: Instant::now(),
                                        }
                                    });
                                    if e.mirror.is_empty() {
                                        e.mirror = mirror.clone();
                                    }
                                    if ok && e.speed_bps == 0 && bytes > 0 {
                                        let secs = e.started.elapsed().as_secs_f64().max(0.001);
                                        e.speed_bps = (bytes as f64 / secs).round() as u64;
                                    }
                                    e.speed_bps
                                };
                                if ok {
                                    let detail =
                                        attempt_done_ok_detail(http_status, speed_bps, bytes);
                                    ui_ev.finish_node(&try_id, NodeStatus::Done, &detail);
                                } else {
                                    let edetail = short_transfer_err(&err);
                                    ui_ev.set_node_accent(&try_id, Accent::Red);
                                    ui_ev.finish_node(&try_id, NodeStatus::Warn, &edetail);
                                    ui_ev.set_node_collapsed(&pkg_id, false);
                                }
                            }
                            E::PkgSigStart {
                                task_idx,
                                file_name,
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                let sig_id = format!("fetch:sig:{}", task_idx);
                                ui_ev.add_child_node(
                                    Some(&pkg_id),
                                    &sig_id,
                                    "[sig]",
                                    ".sig",
                                    Accent::Cyan,
                                    NodeStatus::Running,
                                );
                                ui_ev.update_detail(
                                    &sig_id,
                                    &format!(".sig for {}", short_pkg_label(&file_name)),
                                );
                            }
                            E::PkgSigDone {
                                task_idx,
                                ok,
                                detail,
                                ..
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                let sig_id = format!("fetch:sig:{}", task_idx);
                                if ok {
                                    let d = if detail.is_empty() {
                                        "saved".to_string()
                                    } else {
                                        sanitize_sig_detail(&detail)
                                    };
                                    ui_ev.finish_node(&sig_id, NodeStatus::Done, &d);
                                } else {
                                    let d = sanitize_sig_detail(&detail);
                                    ui_ev.set_node_accent(&sig_id, Accent::Red);
                                    ui_ev.finish_node(&sig_id, NodeStatus::Warn, &d);
                                    ui_ev.set_node_collapsed(&pkg_id, false);
                                }
                            }
                            E::PkgDone {
                                task_idx,
                                file_name,
                                ok,
                                bytes,
                                mirror,
                                err,
                            } => {
                                let pkg_id = format!("fetch:pkg:{}", task_idx);
                                ui_ev.add_child_node(
                                    Some("fetch"),
                                    &pkg_id,
                                    "[pkg]",
                                    &short_pkg_label(&file_name),
                                    if ok { Accent::Cyan } else { Accent::Red },
                                    if ok {
                                        NodeStatus::Done
                                    } else {
                                        NodeStatus::Warn
                                    },
                                );
                                if ok {
                                    let host = short_host(&mirror);
                                    let host = if host.is_empty() {
                                        "mirror".to_string()
                                    } else {
                                        host
                                    };
                                    let speed = {
                                        let g = meta.lock().unwrap();
                                        g.iter()
                                            .filter(|((ti, _), _)| *ti == task_idx)
                                            .max_by_key(|((_, a), _)| *a)
                                            .map(|(_, m)| m.speed_bps)
                                            .unwrap_or(0)
                                    };
                                    let detail = if speed > 0 {
                                        format!(
                                            "{:.1} MiB @ {} · {:.1} MiB/s",
                                            bytes_to_mib(bytes),
                                            host,
                                            bps_to_mibs(speed)
                                        )
                                    } else {
                                        format!("{:.1} MiB @ {}", bytes_to_mib(bytes), host)
                                    };
                                    ui_ev.finish_node(&pkg_id, NodeStatus::Done, &detail);
                                } else {
                                    let edetail = if err.is_empty() {
                                        "download failed".to_string()
                                    } else {
                                        short_transfer_err(&err)
                                    };
                                    ui_ev.set_node_accent(&pkg_id, Accent::Red);
                                    ui_ev.finish_node(&pkg_id, NodeStatus::Warn, &edetail);
                                    ui_ev.set_node_collapsed(&pkg_id, false);
                                }
                            }
                        }
                    })
                };
                let dl_res: Result<BatchResult, String> = downloader::run(
                    cancel,
                    plan.tasks.clone(),
                    downloader::Options {
                        cache_dir: cache_dir.clone(),
                        extra_cache_dirs: extra_caches,
                        concurrency: opts.concurrency,
                        max_retries: 0,
                        stall_timeout_ns: opts.stall_sec.saturating_mul(NS_PER_SEC),
                        user_agent: String::new(),
                        on_progress: Some(progress_cb),
                        on_event: Some(event_cb),
                    },
                );
                if !ui.is_interactive() {
                    println!();
                }
                let dl_res = match dl_res {
                    Ok(r) => r,
                    Err(e) => {
                        ui.push_log("fetch", &e);
                        ui.finish_node("fetch", NodeStatus::Failed, &e);
                        ui.finish_fetch_telemetry();
                        return Err(e);
                    }
                };
                telem.official_downloaded = dl_res.downloaded;
                telem.official_cached = plan.cached_count + dl_res.skipped;
                telem.official_failed = dl_res.failed.len();
                telem.bytes_downloaded = dl_res.bytes;
                telem.avg_speed_mbs = if dl_res.elapsed_ns > 0 {
                    (dl_res.bytes as f64 / (1024.0 * 1024.0)) / (dl_res.elapsed_ns as f64 / 1e9)
                } else {
                    0.0
                };
                telem.mirror_failovers = dl_res.mirrors.iter().map(|m| m.failures).sum();
                telem.mirrors = dl_res
                    .mirrors
                    .iter()
                    .take(8)
                    .map(|m| MirrorMetric {
                        host: short_host(&m.url),
                        custom_repo: m.custom_repo.clone(),
                        downloads: m.downloads,
                        failures: m.failures,
                        bytes: m.bytes,
                        ewma_mbs: m.ewma_speed / (1024.0 * 1024.0),
                        cooldown: m.cooldown,
                        error_counts: m.error_counts.clone(),
                    })
                    .collect();
                let summary_line = format!(
                    "==> [pacman] Done in {}: {} downloaded, {} cached, {} failed ({:.1} MiB)",
                    round_100ms_string(dl_res.elapsed_ns),
                    dl_res.downloaded,
                    dl_res.skipped,
                    dl_res.failed.len(),
                    dl_res.bytes as f64 / (1024.0 * 1024.0)
                );
                ui.info("fetch", &summary_line);
                if !dl_res.mirrors.is_empty() {
                    ui.info("fetch", "==> [pacman] Mirror performance:");
                    for m in dl_res.mirrors.iter().take(5) {
                        let state = if m.cooldown { " [cooldown]" } else { "" };
                        ui.info(
                            "fetch",
                            &format!(
                                "    {:<42} {} ok / {} fail | {:.2} MiB/s{}",
                                short_host(&m.url),
                                m.downloads,
                                m.failures,
                                m.ewma_speed / (1024.0 * 1024.0),
                                state
                            ),
                        );
                    }
                }
                if !dl_res.failed.is_empty() {
                    ui.info(
                        "fetch",
                        &format!(
                            "==> [pacman] {} package(s) failed via pacbolt; pacman will fetch remaining files directly:",
                            dl_res.failed.len()
                        ),
                    );
                    for fe in &dl_res.failed {
                        ui.info("fetch", &format!("    - {}: {}", fe.task.file_name, fe.err));
                    }
                }
                ui.finish_node(
                    "fetch",
                    if dl_res.failed.is_empty() {
                        NodeStatus::Done
                    } else {
                        NodeStatus::Warn
                    },
                    &format!(
                        "{} dl · {} cached · {:.1} MiB",
                        dl_res.downloaded,
                        dl_res.skipped,
                        dl_res.bytes as f64 / (1024.0 * 1024.0)
                    ),
                );
                ui.finish_fetch_telemetry();
                if !opts.no_install {
                    ui.start_node("syu", "sudo pacman -Syu --needed");
                    run_pacman_install_attributed(
                        cancel,
                        &pc,
                        &cache_dir,
                        using_custom_cache,
                        "[pacman] Running atomic: sudo pacman -Syu --needed",
                        "atomic install complete",
                        ui,
                        telem,
                    )?;
                } else {
                    ui.info(
                        "fetch",
                        &format!(
                            "==> [pacman] Prefetch complete (--no-install). Live sync DB untouched; packages ready in {}",
                            cache_dir
                        ),
                    );
                }
            }
        }
    }
    drop(db_guard);

    if !run_aur {
        return Ok(());
    }
    if opts.aur_helper {
        if opts.dry_run {
            return Ok(());
        }
        ui.start_node("aur-helper", "delegating to paru/yay...");
        ui.suspend("[AUR] Running upgrade with AUR helper...");
        let res = run_aur_helper(cancel, Some(ui));
        ui.resume();
        match res {
            Ok(()) => {
                ui.finish_node("aur-helper", NodeStatus::Done, "AUR helper complete");
                return Ok(());
            }
            Err(e) => {
                ui.push_log("aur-helper", &e);
                ui.finish_node("aur-helper", NodeStatus::Failed, &e);
                return Err(e);
            }
        }
    }

    let handle = handle_slot.lock().unwrap().take();
    let ap = match handle {
        Some(h) => h.join().unwrap_or_else(|_| AurPrefetch {
            err: Some("AUR prefetch thread panicked".to_string()),
            ..Default::default()
        }),
        None => AurPrefetch::default(),
    };
    if let Some(e) = ap.err {
        return Err(format!("AUR check failed: {}", e));
    }
    if opts.dry_run {
        ui.info(
            "aur-check",
            &format!(
                "==> [AUR] Checked {} foreign packages: {} outdated",
                ap.foreign,
                ap.outdated.len()
            ),
        );
        for p in &ap.outdated {
            let tag = if p.is_bin {
                "bin"
            } else if p.is_vcs {
                "vcs"
            } else {
                "src"
            };
            ui.info(
                "aur-check",
                &format!(
                    "  {:<28} {:<18} -> {:<18} [{}]",
                    p.name, p.installed_version, p.aur_version, tag
                ),
            );
        }
        return Ok(());
    }
    telem.aur_foreign = ap.foreign;
    telem.aur_outdated = ap.outdated.len();
    if ap.outdated.is_empty() {
        ui.info(
            "aur-check",
            &format!(
                "==> [AUR] All {} foreign packages are up to date.",
                ap.foreign
            ),
        );
        return Ok(());
    }
    let res = run_aur_phase(cancel, opts, Some(&ap), Some(&pc), Some(ui.clone()), telem)?;
    telem.aur_built = res
        .pkg_metrics
        .iter()
        .filter(|m| m.status == "built")
        .count();
    telem.aur_cached = res.cached_count;
    telem.aur_failed = res.failed.len();
    telem.aur_layers = res.layers_count;
    telem.aur_packages = res.pkg_metrics;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Repo;

    #[test]
    fn upgrade_plan_file_urls_and_sanitization() {
        let pc = PacmanConfig {
            repos: vec![
                Repo {
                    name: "core".to_string(),
                    includes: vec!["/etc/pacman.d/mirrorlist".to_string()],
                    ..Default::default()
                },
                Repo {
                    name: "whiteboard".to_string(),
                    servers: vec!["https://install.dev.fast/repos/arch/$arch".to_string()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let default_mirrors = vec!["https://m1.example/$repo/os/$arch".to_string()];
        let out = [
            ":: Some header",
            "core|linux|6.12.1-1|0|file:///var/cache/pacman/pkg/linux-6.12.1-1-x86_64.pkg.tar.zst",
            "whiteboard|wb-app|1.2.3-1|5000000|https://install.dev.fast/repos/arch/x86_64/wb-app-1.2.3-1-x86_64.pkg.tar.zst?sig=abc",
            "core|evil|1.0-1|10|https://m1.example/..",
        ]
        .join("\n");
        let plan = parse_upgrade_plan(&out, &pc, &default_mirrors, "x86_64", 10, true, "");
        assert_eq!(plan.cached_count, 1);
        assert_eq!(plan.tasks.len(), 1);
        assert_eq!(plan.tasks[0].file_name, "wb-app-1.2.3-1-x86_64.pkg.tar.zst");
        assert_eq!(plan.tasks[0].mirrors.len(), 1);
        assert_eq!(
            plan.tasks[0].mirrors[0],
            "https://install.dev.fast/repos/arch/$arch"
        );
    }

    #[test]
    fn url_filename_extraction() {
        assert_eq!(
            extract_safe_url_file_name("https://host/a/b/pkg-1.0-1-x86_64.pkg.tar.zst?x=1"),
            Some("pkg-1.0-1-x86_64.pkg.tar.zst".to_string())
        );
        assert_eq!(extract_safe_url_file_name("https://host/.."), None);
        assert_eq!(extract_safe_url_file_name("ftp://host/x.pkg.tar"), None);
        assert_eq!(
            extract_safe_url_file_name("https://host/dir/my%20pkg.pkg.tar"),
            Some("my pkg.pkg.tar".to_string())
        );
    }

    #[test]
    fn cache_dir_resolution_override() {
        let pc = PacmanConfig {
            cache_dir: "/var/cache/pacman/pkg".to_string(),
            cache_dirs: vec!["/var/cache/pacman/pkg".to_string()],
            ..Default::default()
        };
        let (dir, custom) = resolve_pkg_cache_dir("/tmp/mycache/", &pc).unwrap();
        assert_eq!(dir, "/tmp/mycache");
        assert!(custom);
        let (dir, custom) = resolve_pkg_cache_dir("/var/cache/pacman/pkg", &pc).unwrap();
        assert_eq!(dir, "/var/cache/pacman/pkg");
        assert!(!custom);
    }

    #[test]
    fn upgrade_plan_uses_resolved_cache_dir_and_skips_all_cached_downloads() {
        let dir = crate::testutil::temp_dir("update-plan-cache");
        let file_name = "alpha-1.0-1-x86_64.pkg.tar.zst";
        fs::write(dir.join(file_name), vec![0u8; 1024]).unwrap();
        fs::write(dir.join(format!("{}.sig", file_name)), b"sig").unwrap();
        let pc = PacmanConfig::default();
        let default_mirrors = vec!["https://m1.example/$repo/os/$arch".to_string()];
        let out = format!(
            "core|alpha|1.0-1|1024|https://m1.example/core/os/x86_64/{}",
            file_name
        );
        let cache_dir = dir.to_str().unwrap();
        let plan = parse_upgrade_plan(&out, &pc, &default_mirrors, "x86_64", 10, true, cache_dir);
        assert_eq!(plan.cached_count, 1);
        assert!(plan.tasks.is_empty());

        let mismatch = format!(
            "core|alpha|1.0-1|999|https://m1.example/core/os/x86_64/{}",
            file_name
        );
        let plan = parse_upgrade_plan(
            &mismatch,
            &pc,
            &default_mirrors,
            "x86_64",
            10,
            true,
            cache_dir,
        );
        assert_eq!(plan.cached_count, 0);
        assert_eq!(plan.tasks.len(), 1);

        let other = dir.join("other-empty");
        let plan = parse_upgrade_plan(
            &out,
            &pc,
            &default_mirrors,
            "x86_64",
            10,
            true,
            other.to_str().unwrap(),
        );
        assert_eq!(plan.cached_count, 0);
        assert_eq!(plan.tasks.len(), 1);

        let configured_pc = PacmanConfig {
            cache_dir: cache_dir.to_string(),
            cache_dirs: vec![cache_dir.to_string()],
            ..Default::default()
        };
        let plan = parse_upgrade_plan(
            &out,
            &configured_pc,
            &default_mirrors,
            "x86_64",
            10,
            true,
            "",
        );
        assert_eq!(plan.cached_count, 1);
        assert!(plan.tasks.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_plan_requires_nonempty_sig_for_target_cached_package_when_download_sig() {
        let dir = crate::testutil::temp_dir("update-plan-cache-sig");
        let file_name = "beta-1.0-1-x86_64.pkg.tar.zst";
        fs::write(dir.join(file_name), vec![0u8; 2048]).unwrap();
        let pc = PacmanConfig::default();
        let default_mirrors = vec!["https://m1.example/$repo/os/$arch".to_string()];
        let out = format!(
            "core|beta|1.0-1|2048|https://m1.example/core/os/x86_64/{}",
            file_name
        );
        let cache_dir = dir.to_str().unwrap();
        let plan = parse_upgrade_plan(&out, &pc, &default_mirrors, "x86_64", 10, true, cache_dir);
        assert_eq!(plan.cached_count, 0);
        assert_eq!(plan.tasks.len(), 1);

        let plan = parse_upgrade_plan(&out, &pc, &default_mirrors, "x86_64", 10, false, cache_dir);
        assert_eq!(plan.cached_count, 1);
        assert!(plan.tasks.is_empty());

        let sig_path = dir.join(format!("{}.sig", file_name));
        fs::write(&sig_path, b"").unwrap();
        let plan = parse_upgrade_plan(&out, &pc, &default_mirrors, "x86_64", 10, true, cache_dir);
        assert_eq!(plan.cached_count, 0);
        assert_eq!(plan.tasks.len(), 1);

        fs::write(&sig_path, b"nonempty").unwrap();
        let plan = parse_upgrade_plan(&out, &pc, &default_mirrors, "x86_64", 10, true, cache_dir);
        assert_eq!(plan.cached_count, 1);
        assert!(plan.tasks.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_plan_multiple_lines_and_warnings() {
        let pc = PacmanConfig {
            repos: vec![Repo {
                name: "core".to_string(),
                includes: vec!["/etc/pacman.d/mirrorlist".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let default_mirrors = vec![
            "https://m1.example/$repo/os/$arch".to_string(),
            "https://m2.example/$repo/os/$arch".to_string(),
        ];
        let out = [
            "warning: something",
            ":: Starting full system upgrade...",
            "core|alpha|1.0-1|1048576|https://m1.example/core/os/x86_64/alpha-1.0-1-x86_64.pkg.tar.zst",
            "core|beta|2.0-1|0|file:///var/cache/pacman/pkg/beta-2.0-1-x86_64.pkg.tar.zst",
            "https://direct.example/gamma-3.0-1-x86_64.pkg.tar.zst",
        ]
        .join("\n");
        let plan = parse_upgrade_plan(&out, &pc, &default_mirrors, "x86_64", 1, true, "");
        assert_eq!(plan.cached_count, 1);
        assert_eq!(plan.tasks.len(), 2);
        assert_eq!(plan.tasks[0].file_name, "alpha-1.0-1-x86_64.pkg.tar.zst");
        assert_eq!(
            plan.tasks[0].mirrors,
            vec!["https://m1.example/$repo/os/$arch"]
        );
        assert_eq!(plan.tasks[1].file_name, "gamma-3.0-1-x86_64.pkg.tar.zst");
        assert!(plan.tasks[1].mirrors.is_empty());
        assert!(plan.tasks[0].download_sig);
    }

    #[test]
    fn percent_decode_base_and_plan_edge_lines() {
        assert_eq!(percent_decode("%20a%2Fb"), " a/b");
        assert_eq!(percent_decode("a%zz%2"), "a%zz%2");
        assert_eq!(go_path_base_str(""), ".");
        assert_eq!(go_path_base_str("/"), "/");
        assert_eq!(go_path_base_str("a/b/"), "b");
        assert_eq!(go_path_base_str("abc"), "abc");

        let pc = PacmanConfig::default();
        let out = [
            ":: header",
            "warning: skip me",
            "unknownrepo|pkg|1|notanumber|https://x.example/dir/pkg-1-1-x86_64.pkg.tar.zst?tok=1",
            "core|neg|1|-5|ftp://x.example/pkg.tar.zst",
        ]
        .join("\n");
        let plan = parse_upgrade_plan(&out, &pc, &[], "x86_64", 10, false, "");
        assert_eq!(plan.tasks.len(), 1);
        assert_eq!(plan.tasks[0].repo, "unknownrepo");
        assert_eq!(plan.tasks[0].expected_size, 0);
        assert!(plan.tasks[0].mirrors.is_empty());
        assert_eq!(plan.tasks[0].file_name, "pkg-1-1-x86_64.pkg.tar.zst");
        assert!(!plan.tasks[0].download_sig);
        assert_eq!(plan.cached_count, 0);
    }

    #[test]
    fn writable_probe_and_short_host() {
        let dir = crate::testutil::temp_dir("update-writable");
        assert!(is_dir_writable(dir.to_str().unwrap()));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("writecheck"))
            .collect();
        assert!(leftovers.is_empty());
        assert!(!is_dir_writable(
            dir.join("does-not-exist").to_str().unwrap()
        ));
        assert_eq!(short_host("https://a.example/x/y"), "a.example");
        assert_eq!(short_host("http://b.example"), "b.example");
        assert_eq!(short_host("plain.example/path"), "plain.example");
        assert_eq!(
            short_host("https://user:pass@mirror.example:8443/x?token=abc"),
            "mirror.example:8443"
        );
        assert_eq!(short_host("http://u:p@b.example"), "b.example");
    }

    #[test]
    fn copy_file_preserves_exact_mtime_for_db_and_sig() {
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, SystemTime};
        let dir = crate::testutil::temp_dir("copy-mtime");
        let src_db = dir.join("extra.db");
        let src_sig = dir.join("extra.db.sig");
        fs::write(&src_db, b"dbdata").unwrap();
        fs::write(&src_sig, b"sigdata").unwrap();
        let target = SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600);
        for p in [&src_db, &src_sig] {
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(p)
                .unwrap();
            f.set_times(
                fs::FileTimes::new()
                    .set_modified(target)
                    .set_accessed(target),
            )
            .unwrap();
        }
        for (src, dst_name) in [(&src_db, "copy.db"), (&src_sig, "copy.db.sig")] {
            let dst = dir.join(dst_name);
            copy_file(src.to_str().unwrap(), dst.to_str().unwrap()).unwrap();
            let sm = fs::metadata(src).unwrap();
            let dm = fs::metadata(&dst).unwrap();
            assert_eq!(sm.mtime(), 1_735_689_600);
            assert_eq!(dm.mtime(), sm.mtime());
            assert_eq!(dm.mtime_nsec(), sm.mtime_nsec());
            assert_eq!(fs::read(&dst).unwrap(), fs::read(src).unwrap());
        }
    }

    #[test]
    fn isolated_sync_transient_mirror_errors_ignored_real_errors_fail_closed() {
        let pc = PacmanConfig::default();
        let transient = "error: failed retrieving file 'extra.db' from 127.0.0.1:18083 : The requested URL returned error: 503\nwarning: failed retrieving file 'extra.db.sig' from 127.0.0.1:18083 : 503\n";
        assert!(classify_sync_stderr(transient, &pc, |_| false).is_none());

        let mixed = "error: failed retrieving file 'extra.db' from 127.0.0.1:18083 : The requested URL returned error: 503\nerror: GPGME error: No data\n";
        assert_eq!(
            classify_sync_stderr(mixed, &pc, |_| false),
            Some(SyncFailure::Fallback(
                "error: GPGME error: No data".to_string()
            ))
        );

        let dberr = "error: failed retrieving file 'extra.db' from m1 : 503\nerror: failed to synchronize all databases (invalid or corrupted database)\n";
        assert_eq!(
            classify_sync_stderr(dberr, &pc, |_| false),
            Some(SyncFailure::Fallback(
                "error: failed to synchronize all databases (invalid or corrupted database)"
                    .to_string()
            ))
        );
    }

    #[test]
    fn upgrade_plan_honors_includes_resolved_fallback_only_when_unresolved() {
        let pc = PacmanConfig {
            repos: vec![Repo {
                name: "core".to_string(),
                servers: vec!["https://resolved.example/$repo/os/$arch".to_string()],
                includes: vec!["/etc/pacman.d/mirrorlist".to_string()],
                includes_resolved: true,
            }],
            ..Default::default()
        };
        let default_mirrors = vec!["https://fallback.example/$repo/os/$arch".to_string()];
        let out = "core|alpha|1.0-1|1048576|https://resolved.example/core/os/x86_64/alpha-1.0-1-x86_64.pkg.tar.zst";
        let plan = parse_upgrade_plan(out, &pc, &default_mirrors, "x86_64", 10, true, "");
        assert_eq!(plan.tasks.len(), 1);
        assert_eq!(
            plan.tasks[0].mirrors,
            vec!["https://resolved.example/$repo/os/$arch"]
        );
        assert_eq!(plan.tasks[0].custom_repo, None);
    }

    #[test]
    fn sync_failure_dns_classification_ignores_wrappers_and_mixed_repos_not_offline() {
        let pc_bad = PacmanConfig {
            repos: vec![Repo {
                name: "core".to_string(),
                servers: vec!["https://bad.example/$repo/os/$arch".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let stderr = "error: failed retrieving file 'core.db' from bad.example : Could not resolve host: bad.example\nwarning: fatal error from bad.example: failed to sync\nerror: failed to synchronize all databases (invalid url for server)\n";
        let res = classify_sync_stderr(stderr, &pc_bad, |_| false);
        match res {
            Some(SyncFailure::OfflineDns(msg)) => {
                assert!(msg.contains("failed retrieving file 'core.db'"));
            }
            other => panic!("expected OfflineDns, got {:?}", other),
        }

        let pc_mixed = PacmanConfig {
            repos: vec![
                Repo {
                    name: "core".to_string(),
                    servers: vec!["https://bad.example/$repo/os/$arch".to_string()],
                    ..Default::default()
                },
                Repo {
                    name: "custom".to_string(),
                    servers: vec!["https://good.example/$repo/os/$arch".to_string()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mixed = classify_sync_stderr(stderr, &pc_mixed, |h| h == "good.example");
        assert!(
            !matches!(mixed, Some(SyncFailure::OfflineDns(_))),
            "mixed= {:?}",
            mixed
        );

        let pc_ip = PacmanConfig {
            repos: vec![Repo {
                name: "local".to_string(),
                servers: vec!["https://127.0.0.1/$repo/os/$arch".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let ip_res = classify_sync_stderr(stderr, &pc_ip, |_| false);
        assert!(!matches!(ip_res, Some(SyncFailure::OfflineDns(_))));

        let gpg = format!("{}error: GPGME error: No data\n", stderr);
        let gpg_res = classify_sync_stderr(&gpg, &pc_bad, |_| false);
        assert!(
            matches!(gpg_res, Some(SyncFailure::Fallback(ref m)) if m.contains("GPGME")),
            "gpg_res={:?}",
            gpg_res
        );

        let wrapper_only = "error: failed to synchronize all databases (invalid url for server)\n";
        let wrapper_res = classify_sync_stderr(wrapper_only, &pc_bad, |_| false);
        assert!(matches!(wrapper_res, Some(SyncFailure::Fallback(_))));

        // Exact real-world WezTerm offline snippet with "(failed to retrieve some files)".
        let wezterm_offline = concat!(
            "error: failed retrieving file 'extra.db' from mirror.osbeck.com : Could not resolve host: mirror.osbeck.com\n",
            "warning: fatal error from mirror.osbeck.com, skipping for the remainder of this transaction\n",
            "error: failed retrieving file 'whiteboard.db' from install.dev.fast : Could not resolve host: install.dev.fast\n",
            "warning: fatal error from install.dev.fast, skipping for the remainder of this transaction\n",
            "error: failed to synchronize all databases (failed to retrieve some files)\n",
        );
        let offline_res = classify_sync_stderr(wezterm_offline, &pc_bad, |_| false);
        assert!(
            matches!(offline_res, Some(SyncFailure::OfflineDns(ref m)) if m.contains("mirror.osbeck.com")),
            "offline_res={:?}",
            offline_res
        );

        // Mixed DNS + HTTP 500 retrieval error must NOT be classified as OfflineDns.
        let mixed_dns_500 = concat!(
            "error: failed retrieving file 'extra.db' from mirror.osbeck.com : Could not resolve host: mirror.osbeck.com\n",
            "error: failed retrieving file 'core.db' from mirror.lcarilla.de : The requested URL returned error: 500\n",
            "error: failed to synchronize all databases (failed to retrieve some files)\n",
        );
        let mixed_res = classify_sync_stderr(mixed_dns_500, &pc_bad, |_| false);
        assert!(
            matches!(mixed_res, Some(SyncFailure::Fallback(ref m)) if m.contains("failed to retrieve some files")),
            "mixed_res={:?}",
            mixed_res
        );

        // Exit-0 transient single-mirror DNS error must succeed without invoking DNS probes.
        let exit0_transient = "error: failed retrieving file 'extra.db' from mirror.osbeck.com : Could not resolve host: mirror.osbeck.com\n";
        assert!(isolated_sync_exit0_error(exit0_transient).is_none());
        let exit0_gpg = format!("{}error: GPGME error: No data\n", exit0_transient);
        assert!(matches!(
            isolated_sync_exit0_error(&exit0_gpg),
            Some(SyncFailure::Fallback(ref m)) if m.contains("GPGME")
        ));
    }

    #[test]
    fn isolated_sync_cancel_maps_to_canceled_never_fallback() {
        let cancel = Cancel::new();
        cancel.cancel();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 0"]);
        match run_isolated_sync_cmd(&cancel, cmd) {
            Err(SyncFailure::Canceled) => {}
            Err(other) => panic!("expected Canceled, got {:?}", other),
            Ok(_) => panic!("expected Canceled, got Ok"),
        }

        let cancel = Cancel::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf ok; exit 0"]);
        let out = run_isolated_sync_cmd(&cancel, cmd).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"ok");
    }

    #[test]
    fn transfer_event_labels_and_mirror_shortening() {
        assert_eq!(
            short_pkg_label("linux-6.12.1-1-x86_64.pkg.tar.zst"),
            "linux-6.12.1"
        );
        assert_eq!(
            short_pkg_label("pkg-0-1.0-1-x86_64.pkg.tar.zst"),
            "pkg-0-1.0"
        );
        assert_eq!(
            short_pkg_label("mesa-24.3.4-1-x86_64.pkg.tar.xz"),
            "mesa-24.3.4"
        );
        assert_eq!(short_transfer_err("HTTP 503"), "HTTP 503");
        assert_eq!(
            short_transfer_err("http://127.0.0.1:8080/core/os/x86_64/x.pkg.tar.zst: HTTP 503"),
            "HTTP 503"
        );
        assert_eq!(
            short_transfer_err("slow mirror (1.2 KiB/s)"),
            "slow mirror (1.2 KiB/s)"
        );
        assert_eq!(
            short_host("http://geo.mirror.pkgbuild.com:8080/x"),
            "geo.mirror.pkgbuild.com:8080"
        );
        assert_eq!(
            attempt_done_ok_detail(200, 0, 1024 * 1024),
            "200 OK · 1.0 MiB"
        );
        assert_eq!(
            attempt_done_ok_detail(206, 1024 * 1024, 1024 * 1024),
            "206 resumed · 1.0 MiB/s"
        );
        assert_eq!(attempt_done_ok_detail(0, 0, 0), "partial reused · 0.0 MiB");
        let sig_err = sanitize_sig_detail(
            "sig HTTP 404 for https://mirror.example/extra/os/x86_64/pkg-1.0-1-x86_64.pkg.tar.zst.sig",
        );
        assert_eq!(sig_err, "sig HTTP 404 for mirror.example");
        assert!(!sig_err.contains("extra/os"));
        assert_eq!(
            sanitize_sig_detail(
                "invalid sig size 0 from https://mirror.example/extra/os/x86_64/pkg-1.0-1-x86_64.pkg.tar.zst.sig"
            ),
            "invalid sig size 0 from mirror.example"
        );
        assert_eq!(
            sanitize_sig_detail("sig HTTP 404 for HTTPS://mirror.example/core/os/x86_64/a.sig"),
            "sig HTTP 404 for mirror.example"
        );
    }
}
