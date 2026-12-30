use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::util::{
    clean_path, create_temp_file, ensure_private_dir, fsync_dir, io_err_string, join_paths,
    path_dir, Cancel,
};

const MAX_SRCINFO_BYTES: u64 = 1 << 20; // 1 MiB cap against DoS
const MAX_DEVEL_JSON_BYTES: u64 = 4 << 20; // 4 MiB cap
const MAX_GIT_STDOUT_BYTES: usize = 2 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcsRef {
    pub url: String,
    pub ref_spec: String, // e.g. "HEAD", "refs/heads/main", "refs/tags/v1"
    pub sha: String,
}

#[derive(Clone, Debug, Default)]
pub struct SrcInfo {
    pub valid_pgp_keys: Vec<String>,
    pub invalid_pgp_keys: Vec<String>,
    pub git_sources: Vec<(String, String)>, // (clean_url, ref_spec)
}

#[derive(Clone, Debug, Default)]
pub struct PgpCheckReport {
    pub missing: Vec<String>,
    pub subkey_only: Vec<String>,
    pub unusable: Vec<String>, // revoked / invalid / disabled
    pub expired: Vec<String>,
}

/// Strip ANSI escape sequences and non-printable control characters (except `\n` and `\t`)
/// so untrusted PKGBUILD / .SRCINFO content cannot spoof terminal output during review.
pub fn sanitize_terminal_text(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                i += 1;
                while i < bytes.len() && bytes[i] != 0x07 {
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == 0x07 {
                    i += 1;
                }
            }
            continue;
        }
        if b < 0x20 && b != b'\n' && b != b'\t' {
            i += 1;
            continue;
        }
        let s = &input[i..];
        let ch = s.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Validate a PGP fingerprint: require full 40-char (SHA-1 v4) or 64-char (SHA-256 v5) hex.
/// Rejects short 8/16/32-char key IDs (evil32 collision risk) and any non-hex/flag strings.
pub fn normalize_pgp_fingerprint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 && trimmed.len() != 64 {
        return None;
    }
    if !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
}

/// Parse a `.SRCINFO` file statically (zero bash execution!) from a repo directory.
/// Uses `O_NOFOLLOW`, regular-file check, and a 1 MiB size bound.
pub fn parse_srcinfo_dir(repo_dir: &str, arch: &str) -> Result<Option<SrcInfo>, String> {
    let path = join_paths(&[repo_dir, ".SRCINFO"]);
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open {}: {}", path, io_err_string(&e))),
    };
    let meta = file.metadata().map_err(|e| io_err_string(&e))?;
    if !meta.is_file() {
        return Err(format!("refusing non-regular .SRCINFO at {}", path));
    }
    if meta.len() > MAX_SRCINFO_BYTES {
        return Err(format!(
            "refusing oversized .SRCINFO ({} bytes > {} cap)",
            meta.len(),
            MAX_SRCINFO_BYTES
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_SRCINFO_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| io_err_string(&e))?;
    if buf.len() as u64 > MAX_SRCINFO_BYTES {
        return Err(format!("refusing oversized .SRCINFO at {}", path));
    }
    let text = String::from_utf8_lossy(&buf);
    Ok(Some(parse_srcinfo_str(&text, arch)))
}

pub fn parse_srcinfo_str(text: &str, arch: &str) -> SrcInfo {
    let mut info = SrcInfo::default();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut seen_git: HashSet<(String, String)> = HashSet::new();
    let arch_source_key = format!("source_{}", arch);

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        if key == "validpgpkeys" {
            match normalize_pgp_fingerprint(val) {
                Some(fpr) => {
                    if seen_keys.insert(fpr.clone()) {
                        info.valid_pgp_keys.push(fpr);
                    }
                }
                None => {
                    info.invalid_pgp_keys.push(val.to_string());
                }
            }
        } else if key == "source" || key == arch_source_key {
            if let Some((url, ref_spec)) = parse_git_source_entry(val) {
                if seen_git.insert((url.clone(), ref_spec.clone())) {
                    info.git_sources.push((url, ref_spec));
                }
            }
        }
    }
    info
}

/// Parse a `.SRCINFO` `source =` entry into `(clean_git_url, ref_spec)` if it is a floating
/// git source (`git+https://` or `git+http://` or local `git+file://` when explicitly enabled).
/// Skips `#commit=` pinned sources (immutable) and rejects unsafe schemes (`ext::`, `ssh`, etc.)
/// or flag-like URLs.
pub fn parse_git_source_entry(raw: &str) -> Option<(String, String)> {
    let mut entry = raw.trim();
    if let Some((_, rhs)) = entry.split_once("::") {
        entry = rhs.trim();
    }
    let rest = entry.strip_prefix("git+")?;
    let (base_with_query, fragment) = match rest.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (rest, None),
    };
    let clean_url = base_with_query
        .split_once('?')
        .map(|(u, _)| u)
        .unwrap_or(base_with_query)
        .trim();
    if clean_url.is_empty()
        || clean_url.starts_with('-')
        || clean_url.contains(char::is_whitespace)
        || clean_url.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let lower = clean_url.to_ascii_lowercase();
    let allowed = lower.starts_with("https://")
        || lower.starts_with("http://")
        || (lower.starts_with("file://")
            && std::env::var("PACBOLT_AUR_GIT_BASE")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false));
    if !allowed {
        return None;
    }
    let ref_spec = match fragment {
        None | Some("") => "HEAD".to_string(),
        Some(frag) => {
            if let Some(branch) = frag.strip_prefix("branch=") {
                let b = branch.trim();
                if b.is_empty()
                    || b.starts_with('-')
                    || b.contains(char::is_whitespace)
                    || b.contains("..")
                {
                    return None;
                }
                format!("refs/heads/{}", b)
            } else if frag.starts_with("commit=") || frag.starts_with("tag=") {
                // Pinned commit or release tag — immutable, not a floating VCS branch.
                return None;
            } else {
                return None;
            }
        }
    };
    Some((clean_url.to_string(), ref_spec))
}

/// Spawn a command in its own process group with a hard wall-clock timeout and Cancel support.
/// On timeout or cancel, sends `SIGKILL` to the entire process group so no orphan curl/ssh lingers.
pub fn run_command_with_timeout(
    cancel: &Cancel,
    mut cmd: Command,
    timeout: Duration,
) -> Result<Output, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pid = child.id() as libc::pid_t;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let h_out = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(s) = stdout_pipe {
            let _ = s.take(MAX_GIT_STDOUT_BYTES as u64).read_to_end(&mut buf);
        }
        buf
    });
    let h_err = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(s) = stderr_pipe {
            let _ = s.take(MAX_GIT_STDOUT_BYTES as u64).read_to_end(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if cancel.is_cancelled() {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                        libc::kill(pid, libc::SIGKILL);
                    }
                    let _ = child.wait();
                    let _ = h_out.join();
                    let _ = h_err.join();
                    return Err("context canceled".to_string());
                }
                if start.elapsed() >= timeout {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                        libc::kill(pid, libc::SIGKILL);
                    }
                    let _ = child.wait();
                    let _ = h_out.join();
                    let _ = h_err.join();
                    return Err(format!("command timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                let _ = child.wait();
                let _ = h_out.join();
                let _ = h_err.join();
                return Err(e.to_string());
            }
        }
    };
    let stdout = h_out.join().unwrap_or_default();
    let stderr = h_err.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Hardened git runner with protocol allowlist, no hooks, no interactive prompt, and timeout.
pub fn run_git_hardened(
    cancel: &Cancel,
    args: &[String],
    timeout: Duration,
) -> Result<Output, String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/bin/false")
        .env("SSH_ASKPASS", "/bin/false")
        .env("GCM_INTERACTIVE", "never");
    run_command_with_timeout(cancel, cmd, timeout)
}

/// Parse `gpg --batch --no-tty --with-colons --fixed-list-mode --fingerprint --list-keys` output.
/// Tracks `pub` vs `sub` state so ONLY primary key `fpr` lines immediately following `pub`
/// satisfy `validpgpkeys` (matching makepkg's `verify_signature.sh` primary-key check).
pub fn parse_gpg_colon_list(stdout: &str, requested: &[String]) -> PgpCheckReport {
    let mut primary_status: HashMap<String, char> = HashMap::new();
    let mut subkey_fprs: HashSet<String> = HashSet::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RecCtx {
        None,
        Pub(char),
        Sub,
    }
    let mut ctx = RecCtx::None;

    for line in stdout.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.is_empty() {
            continue;
        }
        match fields[0] {
            "pub" => {
                let validity = fields.get(1).and_then(|s| s.chars().next()).unwrap_or('-');
                ctx = RecCtx::Pub(validity);
            }
            "sub" => {
                ctx = RecCtx::Sub;
            }
            "fpr" => {
                if let Some(raw_fpr) = fields.get(9) {
                    if let Some(fpr) = normalize_pgp_fingerprint(raw_fpr) {
                        match ctx {
                            RecCtx::Pub(v) => {
                                primary_status.insert(fpr, v);
                                ctx = RecCtx::None;
                            }
                            RecCtx::Sub => {
                                subkey_fprs.insert(fpr);
                                ctx = RecCtx::None;
                            }
                            RecCtx::None => {}
                        }
                    }
                }
            }
            "uid" | "uat" | "sig" | "rev" | "tru" => {}
            _ => {
                ctx = RecCtx::None;
            }
        }
    }

    let mut report = PgpCheckReport::default();
    for fpr in requested {
        if let Some(&validity) = primary_status.get(fpr) {
            match validity {
                'r' | 'i' | 'd' => report.unusable.push(fpr.clone()),
                'e' => report.expired.push(fpr.clone()),
                _ => {}
            }
        } else if subkey_fprs.contains(fpr) {
            report.subkey_only.push(fpr.clone());
        } else {
            report.missing.push(fpr.clone());
        }
    }
    report
}

/// Check which validated primary PGP fingerprints are missing/unusable in the local GPG keyring.
/// Note: on gpg 2.4+, `--list-keys K1 MISSING K2` exits 0 when at least one key exists, so
/// presence is ALWAYS computed by set difference on parsed `pub`→`fpr` stdout, never exit status.
pub fn check_pgp_keys(cancel: &Cancel, fprs: &[String]) -> Result<PgpCheckReport, String> {
    if fprs.is_empty() {
        return Ok(PgpCheckReport::default());
    }
    let mut cmd = Command::new("gpg");
    cmd.args([
        "--batch",
        "--no-tty",
        "--with-colons",
        "--fixed-list-mode",
        "--fingerprint",
        "--list-keys",
        "--",
    ])
    .args(fprs)
    .env("LC_ALL", "C");
    let out = run_command_with_timeout(cancel, cmd, Duration::from_secs(15))
        .map_err(|e| format!("gpg --list-keys failed: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Exit 2 with "No public key" is normal when ALL queried keys are absent.
    if !out.status.success() && out.status.code() != Some(2) && !stderr.contains("No public key") {
        return Err(format!(
            "gpg --list-keys error (exit {:?}): {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    Ok(parse_gpg_colon_list(&stdout, fprs))
}

/// Import explicitly user-approved full PGP fingerprints and verify they are present and usable.
pub fn recv_and_verify_pgp_keys(
    cancel: &Cancel,
    fprs: &[String],
) -> Result<PgpCheckReport, String> {
    if fprs.is_empty() {
        return Ok(PgpCheckReport::default());
    }
    let mut cmd = Command::new("gpg");
    cmd.args([
        "--batch",
        "--no-tty",
        "--keyserver-options",
        "timeout=15",
        "--recv-keys",
        "--",
    ])
    .args(fprs)
    .env("LC_ALL", "C");
    let out = run_command_with_timeout(cancel, cmd, Duration::from_secs(45))
        .map_err(|e| format!("gpg --recv-keys failed: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("gpg --recv-keys failed: {}", stderr.trim()));
    }
    // Verify the exact requested primary fingerprints were actually imported and usable.
    check_pgp_keys(cancel, fprs)
}

/// Extract an unknown public key fingerprint from raw `makepkg` output for actionable error hints.
pub fn extract_unknown_pgp_key(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(idx) = line.find("unknown public key ") {
            let rest = &line[idx + "unknown public key ".len()..];
            let tok: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            if tok.len() >= 16 {
                return Some(tok.to_ascii_uppercase());
            }
        }
    }
    None
}

/// Query a single git remote ref with hardened protocol allowlist, no credential prompt, and 15s timeout.
pub fn git_ls_remote_sha(cancel: &Cancel, url: &str, ref_spec: &str) -> Result<String, String> {
    let lower = url.to_ascii_lowercase();
    let proto_allow = if lower.starts_with("https://") {
        "protocol.https.allow=always"
    } else if lower.starts_with("http://") {
        "protocol.http.allow=always"
    } else if lower.starts_with("file://") {
        "protocol.file.allow=always"
    } else {
        return Err(format!("unsupported git scheme for {}", url));
    };
    let args: Vec<String> = vec![
        "-c".to_string(),
        "protocol.allow=never".to_string(),
        "-c".to_string(),
        proto_allow.to_string(),
        "-c".to_string(),
        "core.hooksPath=/dev/null".to_string(),
        "-c".to_string(),
        "credential.helper=".to_string(),
        "ls-remote".to_string(),
        "--".to_string(),
        url.to_string(),
        ref_spec.to_string(),
    ];
    let out = run_git_hardened(cancel, &args, Duration::from_secs(15))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git ls-remote {}: {}", url, err.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        if let Some(sha) = parts.next() {
            if (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(sha.to_ascii_lowercase());
            }
        }
    }
    Err(format!(
        "git ls-remote {} {}: no matching ref",
        url, ref_spec
    ))
}

/// Probe multiple `(base, url, ref_spec)` VCS targets concurrently with bounded workers.
/// Returns `(resolved_refs_by_base, probe_errors_by_base)` so callers never fail open on errors.
pub fn probe_vcs_remotes(
    cancel: &Cancel,
    targets: &[(String, String, String)],
    concurrency: usize,
) -> (HashMap<String, Vec<VcsRef>>, HashMap<String, Vec<String>>) {
    if targets.is_empty() {
        return (HashMap::new(), HashMap::new());
    }
    let workers = concurrency.clamp(1, 12).min(targets.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<HashMap<String, Vec<VcsRef>>> = Mutex::new(HashMap::new());
    let errors: Mutex<HashMap<String, Vec<String>>> = Mutex::new(HashMap::new());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let results = &results;
            let errors = &errors;
            scope.spawn(move || loop {
                if cancel.is_cancelled() {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= targets.len() {
                    break;
                }
                let (base, url, ref_spec) = &targets[idx];
                match git_ls_remote_sha(cancel, url, ref_spec) {
                    Ok(sha) => {
                        results
                            .lock()
                            .unwrap()
                            .entry(base.clone())
                            .or_default()
                            .push(VcsRef {
                                url: url.clone(),
                                ref_spec: ref_spec.clone(),
                                sha,
                            });
                    }
                    Err(e) => {
                        errors
                            .lock()
                            .unwrap()
                            .entry(base.clone())
                            .or_default()
                            .push(e);
                    }
                }
            });
        }
    });

    let mut out = results.into_inner().unwrap();
    for v in out.values_mut() {
        v.sort_by(|a, b| a.url.cmp(&b.url).then_with(|| a.ref_spec.cmp(&b.ref_spec)));
    }
    (out, errors.into_inner().unwrap())
}

pub fn default_devel_path() -> Result<String, String> {
    if let Ok(v) = std::env::var("PACBOLT_DEVEL_PATH") {
        let t = v.trim();
        if !t.is_empty() {
            return Ok(clean_path(t));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return Ok(join_paths(&[t, "pacbolt", "devel.json"]));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let t = home.trim();
        if !t.is_empty() {
            return Ok(join_paths(&[t, ".local", "share", "pacbolt", "devel.json"]));
        }
    }
    Err("could not resolve devel.json path (HOME unset)".to_string())
}

pub type DevelState = HashMap<String, Vec<VcsRef>>;

pub fn load_devel_state(path: &str) -> DevelState {
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let Ok(file) = opts.open(path) else {
        return HashMap::new();
    };
    let Ok(meta) = file.metadata() else {
        return HashMap::new();
    };
    if !meta.is_file() || meta.len() > MAX_DEVEL_JSON_BYTES {
        return HashMap::new();
    }
    let mut data = Vec::new();
    if file
        .take(MAX_DEVEL_JSON_BYTES + 1)
        .read_to_end(&mut data)
        .is_err()
        || data.len() as u64 > MAX_DEVEL_JSON_BYTES
    {
        return HashMap::new();
    }
    serde_json::from_slice::<DevelState>(&data).unwrap_or_default()
}

/// Atomically merge & persist updated VCS SHAs into `devel.json` (`0o600`) under an advisory `flock`.
pub fn update_devel_state(path: &str, updates: &DevelState) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }
    let parent = path_dir(path);
    ensure_private_dir(&parent, "devel state dir")?;
    let lock_path = format!("{}.lock", path);
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|e| format!("open devel lock {}: {}", lock_path, io_err_string(&e)))?;
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err("flock devel.json.lock failed".to_string());
    }

    let mut merged = load_devel_state(path);
    for (k, v) in updates {
        merged.insert(k.clone(), v.clone());
    }
    let json = serde_json::to_string_pretty(&merged).map_err(|e| e.to_string())?;
    let (mut tmp, tmp_path) = create_temp_file(Path::new(&parent), ".devel-", 0o600)
        .map_err(|e| format!("create temp devel.json: {}", io_err_string(&e)))?;
    if let Err(e) = tmp
        .write_all(json.as_bytes())
        .and_then(|_| tmp.write_all(b"\n"))
    {
        drop(tmp);
        let _ = fs::remove_file(&tmp_path);
        return Err(io_err_string(&e));
    }
    if let Err(e) = tmp.sync_all() {
        drop(tmp);
        let _ = fs::remove_file(&tmp_path);
        return Err(io_err_string(&e));
    }
    drop(tmp);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(io_err_string(&e));
    }
    fsync_dir(Path::new(&parent));
    drop(lock_file);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srcinfo_parses_full_pgp_fingerprints_and_floating_git_sources_only() {
        let sample = "\
pkgbase = demo-git
\tpkgver = 1.0
\tvalidpgpkeys = 0123456789abcdef0123456789abcdef01234567
\tvalidpgpkeys = DEADBEEF
\tvalidpgpkeys = --evil-flag
\tsource = myrepo::git+https://example.com/demo.git#branch=develop
\tsource = git+https://example.com/pinned.git#commit=abcdef1234567890
\tsource = git+https://example.com/tagged.git#tag=v1.2.3
\tsource = git+ext::sh -c evil
\tsource_x86_64 = git+https://example.com/main.git
";
        let si = parse_srcinfo_str(sample, "x86_64");
        assert_eq!(
            si.valid_pgp_keys,
            vec!["0123456789ABCDEF0123456789ABCDEF01234567".to_string()]
        );
        assert_eq!(si.invalid_pgp_keys, vec!["DEADBEEF", "--evil-flag"]);
        assert_eq!(
            si.git_sources,
            vec![
                (
                    "https://example.com/demo.git".to_string(),
                    "refs/heads/develop".to_string()
                ),
                (
                    "https://example.com/main.git".to_string(),
                    "HEAD".to_string()
                ),
            ]
        );
    }

    #[test]
    fn gpg_colon_parser_distinguishes_primary_subkey_missing_revoked_expired() {
        let k_ok = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let k_sub = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let k_rev = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
        let k_exp = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD";
        let k_miss = "EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE";
        let colons = format!(
            "\
pub:u:4096:1:1111111111111111:1700000000:::u:::scESC::::::23::0:
fpr:::::::::{k_ok}:
sub:u:4096:1:2222222222222222:1700000000:::u:::s::::::23:
fpr:::::::::{k_sub}:
pub:r:4096:1:3333333333333333:1700000000:::r:::scESC::::::23::0:
fpr:::::::::{k_rev}:
pub:e:4096:1:4444444444444444:1700000000:::e:::scESC::::::23::0:
fpr:::::::::{k_exp}:
"
        );
        let req: Vec<String> = [k_ok, k_sub, k_rev, k_exp, k_miss]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let rep = parse_gpg_colon_list(&colons, &req);
        assert_eq!(rep.missing, vec![k_miss.to_string()]);
        assert_eq!(rep.subkey_only, vec![k_sub.to_string()]);
        assert_eq!(rep.unusable, vec![k_rev.to_string()]);
        assert_eq!(rep.expired, vec![k_exp.to_string()]);
    }

    #[test]
    fn devel_state_atomic_roundtrip_and_sanitize_ansi() {
        let dir = crate::testutil::temp_dir("devel-state");
        let path = dir.join("devel.json");
        let mut up = DevelState::new();
        up.insert(
            "foo-git".to_string(),
            vec![VcsRef {
                url: "https://example.com/foo.git".to_string(),
                ref_spec: "HEAD".to_string(),
                sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
            }],
        );
        update_devel_state(path.to_str().unwrap(), &up).unwrap();
        let loaded = load_devel_state(path.to_str().unwrap());
        assert_eq!(loaded.get("foo-git").unwrap()[0].sha, up["foo-git"][0].sha);

        let dirty = "hello \x1b[31mred\x1b[0m \x1b]0;title\x07world\x07\n\tok";
        assert_eq!(sanitize_terminal_text(dirty), "hello red world\n\tok");
        assert_eq!(
            extract_unknown_pgp_key("foo.tar.gz ... FAILED (unknown public key 0123456789ABCDEF)"),
            Some("0123456789ABCDEF".to_string())
        );
    }
}
