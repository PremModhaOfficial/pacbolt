use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use flate2::read::MultiGzDecoder;
use serde::Deserialize;

use crate::aur_meta::{
    check_pgp_keys, default_devel_path, extract_unknown_pgp_key, load_devel_state,
    parse_srcinfo_dir, probe_vcs_remotes, recv_and_verify_pgp_keys, run_git_hardened,
    sanitize_terminal_text, update_devel_state, DevelState, VcsRef,
};
use crate::metrics::{self, AurPkgMetric, HookMetric, PacmanLogCursor};
use crate::net::{read_limited, status_line, status_u16, HttpClient, RequestOptions};
use crate::tui::{Accent, NodeStatus, UpdateUi};
use crate::util::{
    clean_path, configure_process_group, detect_arch, euid, exit_status_message, go_query_escape,
    join_paths, kill_process_group, num_cpus, path_base, path_dir, run_command_output_cancelable,
    user_cache_dir, wait_child_cancelable, Cancel, CommandError,
};

pub const RPC_URL: &str = "https://aur.archlinux.org/rpc/v5/info";
pub const GIT_BASE_URL: &str = "https://aur.archlinux.org";
const MAX_RPC_BYTES: u64 = 16 << 20;

/// AUR RPC v5 endpoint, overridable via `PACBOLT_AUR_RPC_URL` (e.g. offline E2E mock server).
pub fn default_rpc_url() -> String {
    match std::env::var("PACBOLT_AUR_RPC_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => RPC_URL.to_string(),
    }
}

/// AUR git base URL or local bare-repo directory, overridable via `PACBOLT_AUR_GIT_BASE`.
pub fn default_git_base_url() -> String {
    match std::env::var("PACBOLT_AUR_GIT_BASE") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => GIT_BASE_URL.to_string(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct Package {
    pub name: String,
    pub package_base: String,
    pub version: String,
    pub num_votes: i64,
    pub depends: Vec<String>,
    pub make_depends: Vec<String>,
    pub check_depends: Vec<String>,
    pub provides: Vec<String>,
}

#[derive(Deserialize, Default)]
struct RawPackage {
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "PackageBase")]
    package_base: Option<String>,
    #[serde(rename = "Version")]
    version: Option<String>,
    #[serde(rename = "NumVotes")]
    num_votes: Option<i64>,
    #[serde(rename = "Depends")]
    depends: Option<Vec<Option<String>>>,
    #[serde(rename = "MakeDepends")]
    make_depends: Option<Vec<Option<String>>>,
    #[serde(rename = "CheckDepends")]
    check_depends: Option<Vec<Option<String>>>,
    #[serde(rename = "Provides")]
    provides: Option<Vec<Option<String>>>,
}

impl RawPackage {
    fn into_package(self) -> Package {
        let map_deps = |v: Option<Vec<Option<String>>>| -> Vec<String> {
            v.unwrap_or_default()
                .into_iter()
                .map(|x| x.unwrap_or_default())
                .collect()
        };
        Package {
            name: self.name.unwrap_or_default(),
            package_base: self.package_base.unwrap_or_default(),
            version: self.version.unwrap_or_default(),
            num_votes: self.num_votes.unwrap_or(0),
            depends: map_deps(self.depends),
            make_depends: map_deps(self.make_depends),
            check_depends: map_deps(self.check_depends),
            provides: map_deps(self.provides),
        }
    }
}

#[derive(Deserialize, Default)]
struct RawRpcResponse {
    #[serde(rename = "type", default)]
    type_: Option<String>,
    #[serde(default)]
    results: Option<Vec<RawPackage>>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ForeignPkg {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Default)]
pub struct OutdatedPkg {
    pub name: String,
    pub installed_version: String,
    pub aur_version: String,
    pub package_base: String,
    pub depends: Vec<String>,
    pub make_depends: Vec<String>,
    pub check_deps: Vec<String>,
    pub provides: Vec<String>,
    pub is_vcs: bool,
    pub is_bin: bool,
    pub is_dep: bool,
    pub required_by: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct BinAlternative {
    pub installed_name: String,
    pub bin_name: String,
    pub bin_version: String,
    pub bin_votes: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SyncResult {
    pub paths: HashMap<String, String>,
    pub prev_commits: HashMap<String, String>,
    pub errors: HashMap<String, String>,
}

#[derive(Clone, Default)]
pub struct BuildOptions {
    pub cache_dir: String,
    pub pkg_dest: String,
    pub concurrency: i64,
    pub dry_run: bool,
    pub no_install: bool,
    pub no_confirm_aur: bool,
    pub devel: bool,
    pub rpc_url: String,
    pub git_base_url: String,
    pub prechecked_outdated: Vec<OutdatedPkg>,
    pub has_prechecked: bool,
    pub pre_synced: Option<SyncResult>,
    pub log_file: String,
    pub ui: Option<Arc<UpdateUi>>,
}

#[derive(Clone, Debug, Default)]
pub struct BuildResult {
    pub foreign_count: usize,
    pub outdated: Vec<OutdatedPkg>,
    pub built_pkgs: Vec<String>,
    pub failed: Vec<BuildFailure>,
    pub cloned_repos: usize,
    pub cached_count: usize,
    pub layers_count: usize,
    pub pkg_metrics: Vec<AurPkgMetric>,
    pub pacman_pkg_ops: usize,
    pub pacman_txn_ms: u64,
    pub hooks: Vec<HookMetric>,
    pub elapsed_ns: i64,
}

#[derive(Clone, Debug, Default)]
pub struct BuildFailure {
    pub name: String,
    pub package_base: String,
    pub err: String,
}

pub fn validate_pkg_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 128 {
        return Err(format!("invalid package name \"{}\"", name));
    }
    let bytes = name.as_bytes();
    if bytes[0] == b'-' || bytes[0] == b'.' {
        return Err(format!(
            "package name \"{}\" cannot start with '{}'",
            name, bytes[0] as char
        ));
    }
    if name.contains("..") {
        return Err(format!("package name \"{}\" cannot contain '..'", name));
    }
    for &b in bytes {
        let ok = b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || b == b'@'
            || b == b'.'
            || b == b'_'
            || b == b'+'
            || b == b'-';
        if !ok {
            return Err(format!(
                "package name \"{}\" contains disallowed char '{}'",
                name, b as char
            ));
        }
    }
    Ok(())
}

fn parse_desc_fields(data: &str) -> Option<(String, String)> {
    let mut lines = data.split('\n');
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    while let Some(line) = lines.next() {
        match line.trim_end_matches('\r') {
            "%NAME%" => {
                if let Some(v) = lines.next() {
                    name = Some(v.trim().to_string());
                }
            }
            "%VERSION%" => {
                if let Some(v) = lines.next() {
                    version = Some(v.trim().to_string());
                }
            }
            _ => {}
        }
    }
    match (name, version) {
        (Some(n), Some(v)) if !n.is_empty() && !v.is_empty() => Some((n, v)),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepOp {
    Ge,
    Le,
    Eq,
    Gt,
    Lt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedDep {
    pub raw: String,
    pub name: String,
    pub constraint: Option<(DepOp, String)>,
}

/// Strictly validate an Arch pacman dependency spec (`name`, `name>=ver`, `name=ver`, etc.).
/// Rejects option-like leading `-`, whitespace, path separators, control chars, or malformed operators
/// so attacker-controlled AUR metadata can never inject unexpected tokens into `pacman -T`/`-S`.
pub fn validate_dep_spec(raw: &str) -> Result<ParsedDep, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err(format!("invalid dep spec \"{}\"", raw));
    }
    if trimmed.contains(['/', '\\', '\0', '#'])
        || trimmed.contains(char::is_whitespace)
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("disallowed characters in dep spec \"{}\"", raw));
    }
    // Strip optional `: description` shouldn't appear in depends/makedepends (only optdepends),
    // so reject `:` unless it is an epoch inside the version part (after an operator).
    let (name_part, constraint) = if let Some(idx) = trimmed.find(">=") {
        (&trimmed[..idx], Some((DepOp::Ge, &trimmed[idx + 2..])))
    } else if let Some(idx) = trimmed.find("<=") {
        (&trimmed[..idx], Some((DepOp::Le, &trimmed[idx + 2..])))
    } else if let Some(idx) = trimmed.find('=') {
        (&trimmed[..idx], Some((DepOp::Eq, &trimmed[idx + 1..])))
    } else if let Some(idx) = trimmed.find('>') {
        (&trimmed[..idx], Some((DepOp::Gt, &trimmed[idx + 1..])))
    } else if let Some(idx) = trimmed.find('<') {
        (&trimmed[..idx], Some((DepOp::Lt, &trimmed[idx + 1..])))
    } else {
        (trimmed, None)
    };
    validate_pkg_name(name_part)?;
    let parsed_c = match constraint {
        None => None,
        Some((op, ver)) => {
            if ver.is_empty()
                || ver.starts_with('-')
                || !ver.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'.' | b'+' | b'_' | b':' | b'~' | b'-')
                })
            {
                return Err(format!(
                    "invalid version constraint in dep spec \"{}\"",
                    raw
                ));
            }
            Some((op, ver.to_string()))
        }
    };
    Ok(ParsedDep {
        raw: trimmed.to_string(),
        name: name_part.to_string(),
        constraint: parsed_c,
    })
}

pub fn dep_satisfied_by_version(version: &str, constraint: &Option<(DepOp, String)>) -> bool {
    let Some((op, want)) = constraint else {
        return true;
    };
    if version.trim().is_empty() {
        return false;
    }
    let cmp = compare_versions(version, want);
    match op {
        DepOp::Ge => cmp >= 0,
        DepOp::Le => cmp <= 0,
        DepOp::Eq => cmp == 0,
        DepOp::Gt => cmp > 0,
        DepOp::Lt => cmp < 0,
    }
}

fn is_soname_dep(name: &str) -> bool {
    name.ends_with(".so") || name.contains(".so.")
}

fn parse_provide_entry(entry: &str) -> Option<(String, Option<String>)> {
    let t = entry.trim();
    if t.is_empty() {
        return None;
    }
    match t.split_once('=') {
        Some((n, v)) => {
            let n = n.trim();
            let v = v.trim();
            if n.is_empty() {
                None
            } else {
                Some((
                    n.to_string(),
                    if v.is_empty() {
                        None
                    } else {
                        Some(v.to_string())
                    },
                ))
            }
        }
        None => Some((t.to_string(), None)),
    }
}

#[derive(Clone, Debug, Default)]
struct KnownRepos {
    names: HashSet<String>,
    provides: HashMap<String, Vec<Option<String>>>,
}

impl KnownRepos {
    fn contains_name_or_provide(
        &self,
        dep_name: &str,
        constraint: &Option<(DepOp, String)>,
    ) -> bool {
        if self.names.contains(dep_name) {
            return true;
        }
        if let Some(vers) = self.provides.get(dep_name) {
            if constraint.is_none() {
                return true;
            }
            for v in vers {
                if let Some(ver_str) = v {
                    if dep_satisfied_by_version(ver_str, constraint) {
                        return true;
                    }
                } else {
                    // Unversioned repo provide might satisfy or be resolved by pacman; keep conservative
                    // only when exact match is unversioned.
                }
            }
        }
        false
    }
}

fn parse_name_and_provides_from_desc_bytes(data: &[u8]) -> Option<(String, Vec<String>)> {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.split('\n');
    let mut name: Option<String> = None;
    let mut provides: Vec<String> = Vec::new();
    let mut in_provides = false;
    while let Some(raw) = lines.next() {
        let line = raw.trim_end_matches('\r');
        if line == "%NAME%" {
            in_provides = false;
            if let Some(v) = lines.next() {
                let n = v.trim();
                if !n.is_empty() {
                    name = Some(n.to_string());
                }
            }
        } else if line == "%PROVIDES%" {
            in_provides = true;
        } else if line.is_empty() || (line.starts_with('%') && line.ends_with('%')) {
            in_provides = false;
        } else if in_provides {
            let p = line.trim();
            if !p.is_empty() {
                provides.push(p.to_string());
            }
        }
    }
    name.map(|n| (n, provides))
}

fn tar_field_str(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn parse_tar_octal(bytes: &[u8]) -> Result<u64, String> {
    if bytes.first().map(|&b| b & 0x80 != 0).unwrap_or(false) {
        return Err("base-256 tar size unsupported".to_string());
    }
    let s = String::from_utf8_lossy(bytes);
    let t = s.trim_matches(|c: char| c == '\0' || c == ' ');
    if t.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(t, 8).map_err(|_| "invalid tar size".to_string())
}

fn tar_header_checksum_ok(header: &[u8; 512]) -> bool {
    let stored = match parse_tar_octal(&header[148..156]) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mut sum: u64 = 0;
    for (i, &b) in header.iter().enumerate() {
        sum += if (148..156).contains(&i) {
            b' ' as u64
        } else {
            b as u64
        };
    }
    sum == stored
}

fn read_exact_or_eof<R: std::io::Read>(r: &mut R, buf: &mut [u8]) -> Result<usize, String> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(filled)
}

fn skip_tar_bytes<R: std::io::Read>(r: &mut R, mut remaining: u64) -> Result<(), String> {
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = read_exact_or_eof(r, &mut buf[..want])?;
        if n < want {
            return Err("truncated tar entry".to_string());
        }
        remaining -= want as u64;
    }
    Ok(())
}

const MAX_SYNC_DB_UNCOMPRESSED_BYTES: u64 = 256 << 20;
const MAX_SYNC_DB_ENTRIES: usize = 200_000;
const MAX_DESC_FILE_BYTES: u64 = 256 << 10;

struct BoundedReader<R> {
    inner: R,
    consumed: u64,
    limit: u64,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.consumed >= self.limit {
            let mut probe = [0u8; 1];
            let n = self.inner.read(&mut probe)?;
            if n == 0 {
                return Ok(0);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "sync db exceeds uncompressed size limit",
            ));
        }
        let remaining = (self.limit - self.consumed) as usize;
        let want = remaining.min(buf.len());
        let n = self.inner.read(&mut buf[..want])?;
        self.consumed += n as u64;
        Ok(n)
    }
}

fn scan_sync_db_catalog_tar<R: Read>(
    reader: R,
    cancel: Option<&Cancel>,
) -> Result<KnownRepos, String> {
    let mut reader = BoundedReader {
        inner: reader,
        consumed: 0,
        limit: MAX_SYNC_DB_UNCOMPRESSED_BYTES,
    };
    let mut catalog = KnownRepos::default();
    let mut pending_longname: Option<String> = None;
    let mut header = [0u8; 512];
    let mut entries = 0usize;
    loop {
        if let Some(c) = cancel {
            if c.is_cancelled() {
                return Err("context canceled".to_string());
            }
        }
        let n = read_exact_or_eof(&mut reader, &mut header)?;
        if n == 0 {
            break;
        }
        if n < 512 {
            return Err("truncated tar header".to_string());
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        entries += 1;
        if entries > MAX_SYNC_DB_ENTRIES {
            return Err("too many tar entries in sync db".to_string());
        }
        if !tar_header_checksum_ok(&header) {
            return Err("bad tar header checksum".to_string());
        }
        let size = parse_tar_octal(&header[124..136])?;
        if size > MAX_SYNC_DB_UNCOMPRESSED_BYTES {
            return Err("tar entry exceeds sync db size limit".to_string());
        }
        let typeflag = header[156];
        let padded = size
            .checked_add((512 - (size % 512)) % 512)
            .ok_or_else(|| "tar entry size overflow".to_string())?;
        if typeflag == b'L' {
            if size > 4096 {
                return Err("oversized GNU longname".to_string());
            }
            let mut buf = vec![0u8; size as usize];
            let got = read_exact_or_eof(&mut reader, &mut buf)?;
            if got < buf.len() {
                return Err("truncated longname".to_string());
            }
            pending_longname = Some(tar_field_str(&buf));
            skip_tar_bytes(&mut reader, padded - size)?;
            continue;
        }
        let name = tar_field_str(&header[0..100]);
        let prefix = tar_field_str(&header[345..500]);
        let full = if let Some(long) = pending_longname.take() {
            long
        } else if !prefix.is_empty() && !name.starts_with('/') {
            format!("{}/{}", prefix, name)
        } else {
            name
        };
        let is_regular = typeflag == 0 || typeflag == b'0';
        let is_desc = full == "desc" || full.ends_with("/desc");
        if is_regular && is_desc {
            if size > MAX_DESC_FILE_BYTES {
                return Err(format!("oversized desc entry ({} bytes)", size));
            }
            let mut buf = vec![0u8; size as usize];
            let got = read_exact_or_eof(&mut reader, &mut buf)?;
            if got < buf.len() {
                return Err("truncated desc entry".to_string());
            }
            if let Some((pkg_name, provides)) = parse_name_and_provides_from_desc_bytes(&buf) {
                catalog.names.insert(pkg_name);
                for p in provides {
                    if let Some((pn, pv)) = parse_provide_entry(&p) {
                        catalog.provides.entry(pn).or_default().push(pv);
                    }
                }
            }
            skip_tar_bytes(&mut reader, padded - size)?;
        } else {
            skip_tar_bytes(&mut reader, padded)?;
        }
    }
    Ok(catalog)
}

fn scan_sync_db_catalog_file(path: &str, cancel: Option<&Cancel>) -> Result<KnownRepos, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("open {}: {}", path, e))?;
    let mut magic = [0u8; 2];
    let n = read_exact_or_eof(&mut f, &mut magic)?;
    if n < 2 {
        return Err("short sync db".to_string());
    }
    if magic == [0x1f, 0x8b] {
        let f = fs::File::open(path).map_err(|e| format!("open {}: {}", path, e))?;
        scan_sync_db_catalog_tar(MultiGzDecoder::new(f), cancel)
    } else {
        let f = fs::File::open(path).map_err(|e| format!("open {}: {}", path, e))?;
        scan_sync_db_catalog_tar(f, cancel)
    }
}

fn load_repo_catalog(cancel: &Cancel, sync_dir: &str) -> Result<KnownRepos, String> {
    let mut combined = KnownRepos::default();
    let direct_ok = (|| -> Result<(), String> {
        let entries = fs::read_dir(sync_dir).map_err(|e| e.to_string())?;
        let mut saw_any = false;
        for entry in entries {
            if cancel.is_cancelled() {
                return Err("context canceled".to_string());
            }
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".db") {
                continue;
            }
            saw_any = true;
            let cat = scan_sync_db_catalog_file(&entry.path().to_string_lossy(), Some(cancel))?;
            combined.names.extend(cat.names);
            for (k, v) in cat.provides {
                combined.provides.entry(k).or_default().extend(v);
            }
        }
        if !saw_any {
            return Err("no .db files".to_string());
        }
        Ok(())
    })();
    if direct_ok.is_ok() {
        return Ok(combined);
    }
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    // Fail-closed fallback via `pacman -Ssq` when sync DBs use non-gzip compression (e.g. zstd).
    let mut cmd = Command::new("pacman");
    cmd.arg("-Ssq");
    let out = run_command_output_cancelable(cancel, cmd).map_err(CommandError::into_message)?;
    if !out.status.success() {
        return Err(format!(
            "pacman -Ssq failed: {}",
            exit_status_message(out.status)
        ));
    }
    let mut fallback = KnownRepos::default();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let n = line.trim();
        if !n.is_empty() {
            fallback.names.insert(n.to_string());
        }
    }
    Ok(fallback)
}

fn scan_sync_db_file(path: &str, cancel: Option<&Cancel>) -> Result<HashSet<String>, String> {
    scan_sync_db_catalog_file(path, cancel).map(|c| c.names)
}

fn read_local_desc_bounded(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let f = fs::File::open(path).map_err(|e| format!("read {}: {}", path.display(), e))?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if meta.len() > MAX_DESC_FILE_BYTES {
        return Err(format!(
            "oversized local desc {} ({} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let mut data = Vec::new();
    f.take(MAX_DESC_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("read {}: {}", path.display(), e))?;
    if data.len() as u64 > MAX_DESC_FILE_BYTES {
        return Err(format!("oversized local desc {}", path.display()));
    }
    Ok(data)
}

fn scan_local_packages(
    local_dir: &str,
    cancel: Option<&Cancel>,
) -> Result<Vec<ForeignPkg>, String> {
    let entries = fs::read_dir(local_dir).map_err(|e| format!("read {}: {}", local_dir, e))?;
    let mut out: Vec<ForeignPkg> = Vec::new();
    for (idx, entry) in entries.enumerate() {
        if let Some(c) = cancel {
            if idx % 1024 == 0 && c.is_cancelled() {
                return Err("context canceled".to_string());
            }
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if !ft.is_dir() {
            continue;
        }
        let desc_path = entry.path().join("desc");
        if !desc_path.exists() {
            continue;
        }
        let data = read_local_desc_bounded(&desc_path)?;
        let text = String::from_utf8_lossy(&data);
        let (name, version) = parse_desc_fields(&text)
            .ok_or_else(|| format!("malformed desc {}", desc_path.display()))?;
        out.push(ForeignPkg { name, version });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn scan_foreign_from_cancel(
    local_dir: &str,
    sync_dir: &str,
    cancel: Option<&Cancel>,
) -> Result<Vec<ForeignPkg>, String> {
    let entries = fs::read_dir(sync_dir).map_err(|e| format!("read {}: {}", sync_dir, e))?;
    let mut repo_names: HashSet<String> = HashSet::new();
    for entry in entries {
        if let Some(c) = cancel {
            if c.is_cancelled() {
                return Err("context canceled".to_string());
            }
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".db") {
            continue;
        }
        let names = scan_sync_db_file(&entry.path().to_string_lossy(), cancel)?;
        repo_names.extend(names);
    }
    let local = scan_local_packages(local_dir, cancel)?;
    Ok(local
        .into_iter()
        .filter(|p| !repo_names.contains(&p.name))
        .collect())
}

/// Directly scan the pacman local and sync databases (gzip tar) to emulate `pacman -Qm`
/// without spawning a subprocess. Returns Err on anything unexpected so callers can fall
/// back to the authoritative `pacman -Qm` command.
#[cfg(test)]
pub fn scan_foreign_from(local_dir: &str, sync_dir: &str) -> Result<Vec<ForeignPkg>, String> {
    scan_foreign_from_cancel(local_dir, sync_dir, None)
}

pub fn list_foreign(cancel: &Cancel) -> Result<Vec<ForeignPkg>, String> {
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    match scan_foreign_from_cancel(
        "/var/lib/pacman/local",
        "/var/lib/pacman/sync",
        Some(cancel),
    ) {
        Ok(foreign) => {
            if cancel.is_cancelled() {
                return Err("context canceled".to_string());
            }
            return Ok(foreign);
        }
        Err(_) => {
            if cancel.is_cancelled() {
                return Err("context canceled".to_string());
            }
        }
    }
    let mut cmd = Command::new("pacman");
    cmd.arg("-Qm");
    let output = run_command_output_cancelable(cancel, cmd).map_err(CommandError::into_message)?;
    if output.status.success() {
        return Ok(parse_foreign_list(&String::from_utf8_lossy(&output.stdout)));
    }
    let trimmed_stdout = output.stdout.trim_ascii();
    if output.status.code() == Some(1) && trimmed_stdout.is_empty() {
        return Ok(Vec::new());
    }
    Err(exit_status_message(output.status))
}

pub fn parse_foreign_list(output: &str) -> Vec<ForeignPkg> {
    let mut out = Vec::new();
    for line in output.split('\n') {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 2 {
            out.push(ForeignPkg {
                name: fields[0].to_string(),
                version: fields[1].to_string(),
            });
        }
    }
    out
}

fn context_error(cancel: &Cancel) -> String {
    if cancel.is_cancelled() {
        match cancel.remaining() {
            Some(r) if r.is_zero() => "context deadline exceeded".to_string(),
            _ => "context canceled".to_string(),
        }
    } else {
        String::new()
    }
}

pub fn fetch_info(
    cancel: &Cancel,
    rpc_url: &str,
    names: &[String],
) -> Result<HashMap<String, Package>, String> {
    let rpc_url = if rpc_url.is_empty() {
        default_rpc_url()
    } else {
        rpc_url.to_string()
    };
    let mut res: HashMap<String, Package> = HashMap::with_capacity(names.len());
    if names.is_empty() {
        return Ok(res);
    }
    let client = HttpClient::new();
    const BATCH_SIZE: usize = 150;
    let mut start = 0usize;
    while start < names.len() {
        if let Some(err) = {
            let e = context_error(cancel);
            if e.is_empty() {
                None
            } else {
                Some(e)
            }
        } {
            return Err(err);
        }
        let end = (start + BATCH_SIZE).min(names.len());
        let mut query = String::new();
        for (idx, n) in names[start..end].iter().enumerate() {
            if idx > 0 {
                query.push('&');
            }
            query.push_str("arg%5B%5D=");
            query.push_str(&go_query_escape(n));
        }
        let sep = if rpc_url.contains('?') { '&' } else { '?' };
        let url = format!("{}{}{}", rpc_url, sep, query);
        let timeout = cancel
            .remaining()
            .map(|r| r.min(Duration::from_secs(12)))
            .unwrap_or(Duration::from_secs(12));
        if timeout.is_zero() {
            return Err("context deadline exceeded".to_string());
        }
        let opts = RequestOptions::total(timeout);
        let mut resp = client.get(&url, &[], &opts).map_err(|e| e.to_string())?;
        let code = status_u16(&resp);
        let body_res: Result<Vec<u8>, std::io::Error> = {
            let mut reader = resp.body_mut().as_reader();
            read_limited(&mut reader, MAX_RPC_BYTES).map(|(b, _)| b)
        };
        if code != 200 {
            return Err(format!("AUR RPC returned HTTP {}", status_line(code)));
        }
        let body = body_res.map_err(|e| format!("decode AUR RPC response: {}", e))?;
        let parsed: RawRpcResponse =
            serde_json::from_slice(&body).map_err(|e| format!("decode AUR RPC response: {}", e))?;
        if parsed.type_.as_deref() == Some("error")
            && parsed
                .error
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
        {
            return Err(format!(
                "AUR RPC error: {}",
                parsed.error.unwrap_or_default()
            ));
        }
        for raw in parsed.results.unwrap_or_default() {
            let p = raw.into_package();
            if validate_pkg_name(&p.name).is_err() {
                continue;
            }
            if !p.package_base.is_empty() && validate_pkg_name(&p.package_base).is_err() {
                continue;
            }
            res.insert(p.name.clone(), p);
        }
        start = end;
    }
    Ok(res)
}

#[cfg(test)]
pub fn check_outdated(
    cancel: &Cancel,
    foreign: &[ForeignPkg],
    rpc_url: &str,
) -> Result<(Vec<OutdatedPkg>, HashMap<String, Package>), String> {
    check_outdated_with_vcs(cancel, foreign, rpc_url, false)
}

pub fn check_outdated_with_vcs(
    cancel: &Cancel,
    foreign: &[ForeignPkg],
    rpc_url: &str,
    include_vcs: bool,
) -> Result<(Vec<OutdatedPkg>, HashMap<String, Package>), String> {
    let names: Vec<String> = foreign
        .iter()
        .filter(|f| !f.name.ends_with("-debug"))
        .map(|f| f.name.clone())
        .collect();
    let info = fetch_info(cancel, rpc_url, &names)?;
    let mut outdated: Vec<OutdatedPkg> = Vec::new();
    for f in foreign {
        if f.name.ends_with("-debug") {
            continue;
        }
        let pkg = match info.get(&f.name) {
            Some(p) => p,
            None => continue,
        };
        if pkg.version.trim().is_empty() || pkg.version.starts_with('-') {
            continue;
        }
        let base = if pkg.package_base.is_empty() {
            f.name.clone()
        } else {
            pkg.package_base.clone()
        };
        if validate_pkg_name(&base).is_err() {
            continue;
        }
        let vcs = is_vcs_package(&f.name) || is_vcs_package(&base);
        if compare_versions(&pkg.version, &f.version) > 0 || (include_vcs && vcs) {
            outdated.push(OutdatedPkg {
                name: f.name.clone(),
                installed_version: f.version.clone(),
                aur_version: pkg.version.clone(),
                package_base: base,
                depends: pkg.depends.clone(),
                make_depends: pkg.make_depends.clone(),
                check_deps: pkg.check_depends.clone(),
                provides: pkg.provides.clone(),
                is_vcs: vcs,
                is_bin: is_bin_package(&f.name),
                is_dep: false,
                required_by: Vec::new(),
            });
        }
    }
    outdated.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((outdated, info))
}

/// Authoritative `pacman -T -- <specs>` check.
/// Exit 0 with empty stdout => all satisfied.
/// Exit 127 => returns strictly validated missing specs from stdout.
/// Any other exit status or spawn error => fails closed.
fn pacman_t_missing(cancel: &Cancel, specs: &[String]) -> Result<Vec<String>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = Command::new("pacman");
    cmd.arg("-T").arg("--").args(specs);
    let out = run_command_output_cancelable(cancel, cmd).map_err(CommandError::into_message)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() && stdout.trim().is_empty() {
        return Ok(Vec::new());
    }
    if out.status.code() == Some(127) {
        let mut missing = Vec::new();
        for line in stdout.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if let Ok(parsed) = validate_dep_spec(t) {
                missing.push(parsed.raw);
            }
        }
        return Ok(unique_strings(&missing));
    }
    Err(format!(
        "pacman -T failed ({}): {}",
        exit_status_message(out.status),
        stderr.trim()
    ))
}

fn derive_search_url(rpc_url: &str, dep_name: &str) -> Option<String> {
    let base = if rpc_url.is_empty() {
        default_rpc_url()
    } else {
        rpc_url.to_string()
    };
    let clean = base.split('?').next().unwrap_or(&base);
    let prefix = clean.strip_suffix("/info")?;
    Some(format!(
        "{}/search/{}?by=provides",
        prefix,
        go_query_escape(dep_name)
    ))
}

fn search_aur_by_provides(
    cancel: &Cancel,
    rpc_url: &str,
    dep: &ParsedDep,
) -> Result<Option<Package>, String> {
    let Some(url) = derive_search_url(rpc_url, &dep.name) else {
        return Ok(None);
    };
    let timeout = cancel
        .remaining()
        .map(|r| r.min(Duration::from_secs(12)))
        .unwrap_or(Duration::from_secs(12));
    if timeout.is_zero() {
        return Err("context deadline exceeded".to_string());
    }
    let client = HttpClient::new();
    let opts = RequestOptions::total(timeout);
    let mut resp = client.get(&url, &[], &opts).map_err(|e| e.to_string())?;
    let code = status_u16(&resp);
    if code != 200 {
        return Ok(None);
    }
    let body = {
        let mut reader = resp.body_mut().as_reader();
        read_limited(&mut reader, MAX_RPC_BYTES)
            .map(|(b, _)| b)
            .map_err(|e| format!("decode AUR search response: {}", e))?
    };
    let parsed: RawRpcResponse =
        serde_json::from_slice(&body).map_err(|e| format!("decode AUR search response: {}", e))?;
    let mut candidates: Vec<String> = Vec::new();
    for raw in parsed.results.unwrap_or_default() {
        let p = raw.into_package();
        if validate_pkg_name(&p.name).is_err() {
            continue;
        }
        if !p.package_base.is_empty() && validate_pkg_name(&p.package_base).is_err() {
            continue;
        }
        candidates.push(p.name);
    }
    candidates.sort();
    candidates.dedup();
    if candidates.is_empty() {
        return Ok(None);
    }
    // Fetch full info for search hits (search endpoint omits Depends/Provides) and verify exact match!
    candidates.truncate(25);
    let infos = fetch_info(cancel, rpc_url, &candidates)?;
    let mut matching: Vec<Package> = Vec::new();
    for pkg in infos.into_values() {
        if package_satisfies_dep(&pkg, dep) {
            matching.push(pkg);
        }
    }
    matching.sort_by(|a, b| {
        let a_exact = a.name == dep.name;
        let b_exact = b.name == dep.name;
        b_exact
            .cmp(&a_exact)
            .then_with(|| is_vcs_package(&a.name).cmp(&is_vcs_package(&b.name)))
            .then_with(|| b.num_votes.cmp(&a.num_votes))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(matching.into_iter().next())
}

fn package_satisfies_dep(pkg: &Package, dep: &ParsedDep) -> bool {
    if pkg.name == dep.name && dep_satisfied_by_version(&pkg.version, &dep.constraint) {
        return true;
    }
    for prov in &pkg.provides {
        if let Some((pn, pv)) = parse_provide_entry(prov) {
            if pn == dep.name {
                match (&dep.constraint, pv) {
                    (None, _) => return true,
                    (Some(_), Some(ver)) if dep_satisfied_by_version(&ver, &dep.constraint) => {
                        return true;
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

fn outdated_satisfies_dep(pkg: &OutdatedPkg, dep: &ParsedDep) -> bool {
    if pkg.name == dep.name && dep_satisfied_by_version(&pkg.aur_version, &dep.constraint) {
        return true;
    }
    for prov in &pkg.provides {
        if let Some((pn, pv)) = parse_provide_entry(prov) {
            if pn == dep.name {
                match (&dep.constraint, pv) {
                    (None, _) => return true,
                    (Some(_), Some(ver)) if dep_satisfied_by_version(&ver, &dep.constraint) => {
                        return true;
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

const MAX_TRANSITIVE_DEPTH: usize = 16;
const MAX_TRANSITIVE_PKGS: usize = 128;
const MAX_PROVIDES_SEARCHES: usize = 10;

/// Recursively resolve uninstalled transitive AUR dependencies (BFS) using `pacman -T`,
/// official sync-DB `%NAME%`/`%PROVIDES%`, batched AUR RPC v5 `info`, and bounded `search?by=provides`.
pub fn resolve_transitive_aur_deps(
    cancel: &Cancel,
    initial: &[OutdatedPkg],
    rpc_url: &str,
    known_info: Option<&HashMap<String, Package>>,
) -> Result<Vec<OutdatedPkg>, String> {
    if initial.is_empty() {
        return Ok(Vec::new());
    }
    let repos = load_repo_catalog(cancel, "/var/lib/pacman/sync")?;
    resolve_transitive_with_checker(cancel, initial, rpc_url, known_info, &repos, |specs| {
        pacman_t_missing(cancel, specs)
    })
}

fn resolve_transitive_with_checker<F>(
    cancel: &Cancel,
    initial: &[OutdatedPkg],
    rpc_url: &str,
    known_info: Option<&HashMap<String, Package>>,
    repos: &KnownRepos,
    check_missing: F,
) -> Result<Vec<OutdatedPkg>, String>
where
    F: Fn(&[String]) -> Result<Vec<String>, String>,
{
    let mut by_name: HashMap<String, OutdatedPkg> = HashMap::new();
    let mut frontier: Vec<OutdatedPkg> = Vec::new();
    for p in initial {
        if let Some(existing) = by_name.get_mut(&p.name) {
            if !p.is_dep {
                existing.is_dep = false;
                existing.installed_version = p.installed_version.clone();
            }
        } else {
            by_name.insert(p.name.clone(), p.clone());
            frontier.push(p.clone());
        }
    }

    let mut info_cache: HashMap<String, Package> = known_info.cloned().unwrap_or_default();
    let mut transitive_added = 0usize;
    let mut provides_searches = 0usize;

    for depth in 0..MAX_TRANSITIVE_DEPTH {
        if frontier.is_empty() {
            break;
        }
        if cancel.is_cancelled() {
            return Err("context canceled".to_string());
        }

        // Collect all unique validated dependency specs from the current frontier.
        let mut dep_parents: HashMap<String, Vec<String>> = HashMap::new();
        let mut parsed_by_raw: HashMap<String, ParsedDep> = HashMap::new();
        let mut candidate_specs: Vec<String> = Vec::new();

        for pkg in &frontier {
            for list in [&pkg.depends, &pkg.make_depends, &pkg.check_deps] {
                for raw in list {
                    let parsed = match validate_dep_spec(raw) {
                        Ok(d) => d,
                        Err(_) => continue,
                    };
                    if is_soname_dep(&parsed.name) {
                        continue;
                    }
                    // Already satisfied by a package scheduled in our AUR build set?
                    if by_name
                        .values()
                        .any(|scheduled| outdated_satisfies_dep(scheduled, &parsed))
                    {
                        continue;
                    }
                    if !parsed_by_raw.contains_key(&parsed.raw) {
                        candidate_specs.push(parsed.raw.clone());
                        parsed_by_raw.insert(parsed.raw.clone(), parsed.clone());
                    }
                    let parents = dep_parents.entry(parsed.raw.clone()).or_default();
                    if !parents.contains(&pkg.name) {
                        parents.push(pkg.name.clone());
                    }
                }
            }
        }

        if candidate_specs.is_empty() {
            break;
        }
        candidate_specs.sort();
        let missing_raws = check_missing(&candidate_specs)?;
        if missing_raws.is_empty() {
            break;
        }

        // Separate missing deps that exist in official repos vs those needing AUR lookup.
        let mut need_aur: Vec<ParsedDep> = Vec::new();
        for raw in missing_raws {
            let Some(dep) = parsed_by_raw.get(&raw) else {
                continue;
            };
            if repos.contains_name_or_provide(&dep.name, &dep.constraint) {
                continue;
            }
            if by_name
                .values()
                .any(|scheduled| outdated_satisfies_dep(scheduled, dep))
            {
                continue;
            }
            need_aur.push(dep.clone());
        }
        if need_aur.is_empty() {
            break;
        }

        // Batch-fetch missing AUR names not already in info_cache.
        let mut to_fetch: Vec<String> = need_aur
            .iter()
            .map(|d| d.name.clone())
            .filter(|n| !info_cache.contains_key(n))
            .collect();
        to_fetch.sort();
        to_fetch.dedup();
        if !to_fetch.is_empty() {
            let fetched = fetch_info(cancel, rpc_url, &to_fetch)?;
            info_cache.extend(fetched);
        }

        let mut next_frontier: Vec<OutdatedPkg> = Vec::new();
        for dep in &need_aur {
            let resolved: Option<Package> = match info_cache.get(&dep.name) {
                Some(p) if package_satisfies_dep(p, dep) => Some(p.clone()),
                _ => {
                    if provides_searches < MAX_PROVIDES_SEARCHES {
                        provides_searches += 1;
                        search_aur_by_provides(cancel, rpc_url, dep)?
                    } else {
                        None
                    }
                }
            };
            let Some(pkg) = resolved else {
                let parents = dep_parents
                    .get(&dep.raw)
                    .map(|v| v.join(", "))
                    .unwrap_or_default();
                return Err(format!(
                    "unresolved dependency \"{}\" required by [{}] (not found in official repos or AUR)",
                    dep.raw, parents
                ));
            };
            let base = if pkg.package_base.is_empty() {
                pkg.name.clone()
            } else {
                pkg.package_base.clone()
            };
            if validate_pkg_name(&base).is_err() {
                continue;
            }
            let parents = dep_parents.get(&dep.raw).cloned().unwrap_or_default();
            if let Some(existing) = by_name.get_mut(&pkg.name) {
                for par in parents {
                    if !existing.required_by.contains(&par) {
                        existing.required_by.push(par);
                    }
                }
                continue;
            }
            transitive_added += 1;
            if transitive_added > MAX_TRANSITIVE_PKGS {
                return Err(format!(
                    "transitive AUR dependency resolution exceeded {} packages (possible cycle or explosion)",
                    MAX_TRANSITIVE_PKGS
                ));
            }
            let new_pkg = OutdatedPkg {
                name: pkg.name.clone(),
                installed_version: "(new dep)".to_string(),
                aur_version: pkg.version.clone(),
                package_base: base,
                depends: pkg.depends.clone(),
                make_depends: pkg.make_depends.clone(),
                check_deps: pkg.check_depends.clone(),
                provides: pkg.provides.clone(),
                is_vcs: is_vcs_package(&pkg.name),
                is_bin: is_bin_package(&pkg.name),
                is_dep: true,
                required_by: parents,
            };
            by_name.insert(new_pkg.name.clone(), new_pkg.clone());
            next_frontier.push(new_pkg);
        }

        if depth + 1 == MAX_TRANSITIVE_DEPTH && !next_frontier.is_empty() {
            return Err(format!(
                "transitive AUR dependency depth exceeded {} layers",
                MAX_TRANSITIVE_DEPTH
            ));
        }
        frontier = next_frontier;
    }

    let mut out: Vec<OutdatedPkg> = by_name.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn find_bin_alternatives(
    cancel: &Cancel,
    foreign: &[ForeignPkg],
    rpc_url: &str,
) -> Result<Vec<BinAlternative>, String> {
    let mut installed: HashSet<String> = HashSet::with_capacity(foreign.len());
    for f in foreign {
        installed.insert(f.name.clone());
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut mapping: HashMap<String, String> = HashMap::new();
    for f in foreign {
        if is_bin_package(&f.name) || f.name.ends_with("-debug") || f.name.ends_with("-dkms") {
            continue;
        }
        let base = strip_vcs_suffix(&f.name);
        if base.is_empty() {
            continue;
        }
        let bin_name = format!("{}-bin", base);
        if installed.contains(&bin_name) {
            continue;
        }
        if mapping.contains_key(&bin_name) {
            continue;
        }
        candidates.push(bin_name.clone());
        mapping.insert(bin_name, f.name.clone());
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let info = fetch_info(cancel, rpc_url, &candidates)?;
    let mut alts: Vec<BinAlternative> = Vec::new();
    for (bin_name, pkg) in info {
        if pkg.num_votes < 5 {
            continue;
        }
        if let Some(orig) = mapping.get(&bin_name) {
            alts.push(BinAlternative {
                installed_name: orig.clone(),
                bin_name: pkg.name.clone(),
                bin_version: pkg.version.clone(),
                bin_votes: pkg.num_votes,
            });
        }
    }
    alts.sort_by(|a, b| {
        if a.bin_votes != b.bin_votes {
            b.bin_votes.cmp(&a.bin_votes)
        } else {
            a.installed_name.cmp(&b.installed_name)
        }
    });
    Ok(alts)
}

/// Group packages into topological build layers collapsed by `package_base` and aware of
/// virtual `provides` (so split siblings always land together and virtual-provide deps build first).
pub fn group_by_layers(pkgs: &[OutdatedPkg]) -> Vec<Vec<OutdatedPkg>> {
    // Dedupe by package name (explicit wins over is_dep).
    let mut by_name: HashMap<String, OutdatedPkg> = HashMap::new();
    for p in pkgs {
        if let Some(existing) = by_name.get_mut(&p.name) {
            if !p.is_dep {
                existing.is_dep = false;
                existing.installed_version = p.installed_version.clone();
            }
            for r in &p.required_by {
                if !existing.required_by.contains(r) {
                    existing.required_by.push(r.clone());
                }
            }
        } else {
            by_name.insert(p.name.clone(), p.clone());
        }
    }

    // Group packages into base units.
    let mut base_pkgs: HashMap<String, Vec<OutdatedPkg>> = HashMap::new();
    for p in by_name.values() {
        let base = if p.package_base.is_empty() {
            p.name.clone()
        } else {
            p.package_base.clone()
        };
        base_pkgs.entry(base).or_default().push(p.clone());
    }
    for v in base_pkgs.values_mut() {
        v.sort_by(|a, b| a.name.cmp(&b.name));
    }

    // Map every package name AND every stripped `provides` entry -> set of providing bases.
    let mut token_to_bases: HashMap<String, Vec<String>> = HashMap::new();
    let mut sorted_bases: Vec<String> = base_pkgs.keys().cloned().collect();
    sorted_bases.sort();
    for base in &sorted_bases {
        for p in &base_pkgs[base] {
            let entry = token_to_bases.entry(p.name.clone()).or_default();
            if !entry.contains(base) {
                entry.push(base.clone());
            }
            for prov in &p.provides {
                if let Some((pn, _)) = parse_provide_entry(prov) {
                    let e = token_to_bases.entry(pn).or_default();
                    if !e.contains(base) {
                        e.push(base.clone());
                    }
                }
            }
        }
    }

    let mut remaining_bases: HashSet<String> = sorted_bases.iter().cloned().collect();
    let base_has_remaining_dep = |base: &str, remaining: &HashSet<String>| -> bool {
        let Some(members) = base_pkgs.get(base) else {
            return false;
        };
        for p in members {
            for list in [&p.depends, &p.make_depends, &p.check_deps] {
                for dep in list {
                    let dep_name = strip_version_constraint(dep);
                    if let Some(prov_bases) = token_to_bases.get(&dep_name) {
                        // Ignore intra-base sibling dependencies.
                        if prov_bases
                            .iter()
                            .any(|pb| pb != base && remaining.contains(pb))
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    };

    let mut layers: Vec<Vec<OutdatedPkg>> = Vec::new();
    while !remaining_bases.is_empty() {
        let mut ready_bases: Vec<String> = remaining_bases
            .iter()
            .filter(|b| !base_has_remaining_dep(b, &remaining_bases))
            .cloned()
            .collect();
        if ready_bases.is_empty() {
            ready_bases = remaining_bases.iter().cloned().collect();
        }
        ready_bases.sort();
        let mut layer: Vec<OutdatedPkg> = Vec::new();
        for b in &ready_bases {
            remaining_bases.remove(b);
            if let Some(members) = base_pkgs.get(b) {
                layer.extend(members.iter().cloned());
            }
        }
        layer.sort_by(|a, b| a.name.cmp(&b.name));
        layers.push(layer);
    }
    layers
}

fn remove_all_path(dir: &str) {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let _ = fs::remove_file(dir);
        } else {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn combined_output(out: &std::process::Output) -> String {
    let mut v = out.stdout.clone();
    v.extend_from_slice(&out.stderr);
    String::from_utf8_lossy(&v).into_owned()
}

fn run_git(cancel: &Cancel, args: &[String]) -> Result<std::process::Output, String> {
    run_git_hardened(cancel, args, Duration::from_secs(60))
}

fn sync_one_repo(
    cancel: &Cancel,
    proto_flags: &[String],
    repo_url: &str,
    dir: &str,
) -> Result<String, String> {
    let mut prev_commit = String::new();
    let git_dir = join_paths(&[dir, ".git"]);
    if fs::metadata(&git_dir).is_ok() {
        let rev_args: Vec<String> = vec![
            "-C".to_string(),
            dir.to_string(),
            "rev-parse".to_string(),
            "HEAD".to_string(),
        ];
        if let Ok(out) = run_git(cancel, &rev_args) {
            if out.status.success() {
                prev_commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
            }
        }
        let mut fetch_args: Vec<String> = proto_flags.to_vec();
        fetch_args.extend(
            [
                "-C",
                dir,
                "fetch",
                "--depth=1",
                "--quiet",
                "--",
                repo_url,
                "HEAD",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        let fetch_ok = match run_git(cancel, &fetch_args) {
            Ok(out) => out.status.success(),
            Err(_) => false,
        };
        if fetch_ok {
            let mut reset_args: Vec<String> = proto_flags.to_vec();
            reset_args.extend(
                ["-C", dir, "reset", "--hard", "--quiet", "FETCH_HEAD"]
                    .iter()
                    .map(|s| s.to_string()),
            );
            if let Ok(out) = run_git(cancel, &reset_args) {
                if out.status.success() {
                    return Ok(prev_commit);
                }
            }
        }
        remove_all_path(dir);
        prev_commit.clear();
    } else {
        remove_all_path(dir);
    }

    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    let mut clone_args: Vec<String> = proto_flags.to_vec();
    clone_args.extend(
        ["clone", "--depth=1", "--quiet", "--", repo_url, dir]
            .iter()
            .map(|s| s.to_string()),
    );
    let out = run_git(cancel, &clone_args)?;
    if !out.status.success() {
        return Err(format!(
            "git clone {}: {} ({})",
            repo_url,
            exit_status_message(out.status),
            combined_output(&out).trim()
        ));
    }
    Ok(prev_commit)
}

pub fn sync_repos(
    cancel: &Cancel,
    pkgs: &[OutdatedPkg],
    cache_dir: &str,
    git_base_url: &str,
    concurrency: i64,
) -> SyncResult {
    let mut res = SyncResult::default();
    let git_base_url = if git_base_url.is_empty() {
        default_git_base_url()
    } else {
        git_base_url.to_string()
    };
    let concurrency = if concurrency <= 0 {
        8
    } else {
        concurrency as usize
    };
    let clean_cache = clean_path(cache_dir);
    if let Err(e) = crate::util::ensure_private_dir(&clean_cache, "AUR cache dir") {
        res.errors.insert(
            "_cache".to_string(),
            format!("create AUR cache dir {}: {}", clean_cache, e),
        );
        return res;
    }

    let mut bases: HashSet<String> = HashSet::new();
    let mut base_list: Vec<String> = Vec::new();
    for p in pkgs {
        let base = if p.package_base.is_empty() {
            p.name.clone()
        } else {
            p.package_base.clone()
        };
        if bases.insert(base.clone()) {
            base_list.push(base);
        }
    }

    let mut proto_flags: Vec<String> = vec![
        "-c".to_string(),
        "protocol.allow=never".to_string(),
        "-c".to_string(),
        "core.hooksPath=/dev/null".to_string(),
    ];
    if git_base_url.starts_with("https://") {
        proto_flags.push("-c".to_string());
        proto_flags.push("protocol.https.allow=always".to_string());
    } else if git_base_url.starts_with("http://") {
        proto_flags.push("-c".to_string());
        proto_flags.push("protocol.http.allow=always".to_string());
    } else {
        proto_flags.push("-c".to_string());
        proto_flags.push("protocol.file.allow=always".to_string());
    }

    let workers = concurrency.min(base_list.len());
    let next = AtomicUsize::new(0);
    let result_mutex: Mutex<SyncResult> = Mutex::new(SyncResult::default());
    let base_ref = &base_list;
    let proto_ref = &proto_flags;
    let cache_ref = &clean_cache;
    let git_base_ref = &git_base_url;
    let cancel_ref = cancel;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let result_mutex = &result_mutex;
            scope.spawn(move || loop {
                if cancel_ref.is_cancelled() {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= base_ref.len() {
                    break;
                }
                let base = &base_ref[idx];
                if let Err(e) = validate_pkg_name(base) {
                    result_mutex.lock().unwrap().errors.insert(base.clone(), e);
                    continue;
                }
                let dir = join_paths(&[cache_ref, base]);
                let rel_ok =
                    path_dir(&dir) == *cache_ref && path_base(&dir) == *base && !base.contains('/');
                if !rel_ok {
                    result_mutex.lock().unwrap().errors.insert(
                        base.clone(),
                        format!("unsafe repo path \"{}\" for \"{}\"", dir, base),
                    );
                    continue;
                }
                let repo_url = format!("{}/{}.git", git_base_ref.trim_end_matches('/'), base);
                match sync_one_repo(cancel_ref, proto_ref, &repo_url, &dir) {
                    Ok(prev) => {
                        let mut guard = result_mutex.lock().unwrap();
                        guard.paths.insert(base.clone(), dir.clone());
                        if !prev.is_empty() {
                            guard.prev_commits.insert(base.clone(), prev);
                        }
                    }
                    Err(e) => {
                        result_mutex.lock().unwrap().errors.insert(base.clone(), e);
                    }
                }
            });
        }
    });
    result_mutex.into_inner().unwrap()
}

pub fn default_cache_dirs() -> Result<(String, String), String> {
    let base = user_cache_dir().map_err(|e| format!("resolve user cache dir: {}", e))?;
    if base.trim().is_empty() {
        return Err("resolve user cache dir: empty cache dir".to_string());
    }
    Ok((
        join_paths(&[&base, "pacbolt", "aur"]),
        join_paths(&[&base, "pacbolt", "aur-pkgs"]),
    ))
}

fn emit_ui(ui: Option<&Arc<UpdateUi>>, node_id: &str, msg: &str) {
    if let Some(u) = ui {
        u.info(node_id, msg);
    } else {
        println!("{}", msg);
    }
}

fn ui_is_ndjson(ui: Option<&Arc<UpdateUi>>) -> bool {
    ui.map(|u| u.is_ndjson()).unwrap_or(false)
}

fn stderr_stdio() -> Stdio {
    use std::os::unix::io::FromRawFd;
    let fd = unsafe { libc::dup(libc::STDERR_FILENO) };
    if fd < 0 {
        return Stdio::inherit();
    }
    Stdio::from(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn println_prompt_out(to_stderr: bool, text: &str) {
    if to_stderr {
        eprintln!("{}", text);
    } else {
        println!("{}", text);
    }
}

fn print_prompt_out(to_stderr: bool, text: &str) {
    if to_stderr {
        eprint!("{}", text);
        let _ = std::io::stderr().flush();
    } else {
        print!("{}", text);
        let _ = std::io::stdout().flush();
    }
}

fn finish_canceled_node(ui: Option<&Arc<UpdateUi>>, node_id: &str) -> String {
    let err_s = "context canceled".to_string();
    if let Some(u) = ui {
        u.finish_node(node_id, NodeStatus::Failed, &err_s);
        u.resume();
    }
    err_s
}

fn aur_node_id(base: &str) -> String {
    format!("aur-pkg:{}", base)
}

fn aur_pkg_kind(p: &OutdatedPkg) -> &'static str {
    if p.is_bin {
        "bin"
    } else if p.is_vcs {
        "vcs"
    } else {
        "src"
    }
}

pub fn parse_makepkg_phase(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    let body = trimmed.strip_prefix("==>").map(|s| s.trim())?;
    if body.starts_with("Retrieving sources") {
        Some("retrieving sources")
    } else if body.starts_with("Validating source") {
        Some("validating checksums")
    } else if body.starts_with("Extracting sources") {
        Some("extracting sources")
    } else if body.starts_with("Starting prepare()") {
        Some("prepare()")
    } else if body.starts_with("Starting pkgver()") {
        Some("pkgver()")
    } else if body.starts_with("Starting build()") {
        Some("build()")
    } else if body.starts_with("Starting check()") {
        Some("check()")
    } else if body.starts_with("Entering fakeroot") {
        Some("fakeroot")
    } else if body.starts_with("Starting package") {
        Some("package()")
    } else if body.starts_with("Tidying install") {
        Some("tidying install")
    } else if body.starts_with("Creating package") {
        Some("creating .pkg.tar")
    } else if body.starts_with("Finished making:") {
        Some("finished making")
    } else {
        None
    }
}

fn drop_sudo_ticket() -> Result<(), String> {
    if euid() == 0 {
        return Ok(());
    }
    let status = Command::new("sudo")
        .arg("-k")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| {
            format!(
                "sudo -k failed (refusing untrusted makepkg with possible warm ticket): {}",
                e
            )
        })?;
    if !status.success() {
        return Err(format!(
            "sudo -k failed with {} (refusing untrusted makepkg)",
            exit_status_message(status)
        ));
    }
    Ok(())
}

fn list_explicit_pkg_names(cancel: &Cancel) -> Result<HashSet<String>, String> {
    let mut cmd = Command::new("pacman");
    cmd.arg("-Qqe");
    let out = run_command_output_cancelable(cancel, cmd).map_err(CommandError::into_message)?;
    if !out.status.success() {
        return Err(format!(
            "pacman -Qqe failed: {}",
            exit_status_message(out.status)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

fn list_installed_pkg_names(cancel: &Cancel) -> Result<HashSet<String>, String> {
    let mut cmd = Command::new("pacman");
    cmd.arg("-Qq");
    let out = run_command_output_cancelable(cancel, cmd).map_err(CommandError::into_message)?;
    if !out.status.success() {
        return Err(format!(
            "pacman -Qq failed: {}",
            exit_status_message(out.status)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

fn mark_base_failed_tokens(base: &str, pkgs: &[OutdatedPkg], failed_tokens: &mut HashSet<String>) {
    failed_tokens.insert(base.to_string());
    for p in pkgs {
        if p.package_base == base || p.name == base {
            failed_tokens.insert(p.name.clone());
            for prov in &p.provides {
                if let Some((pn, _)) = parse_provide_entry(prov) {
                    failed_tokens.insert(pn);
                }
            }
        }
    }
}

fn check_and_prompt_pgp_keys(
    cancel: &Cancel,
    approved_bases: &[String],
    repo_paths: &HashMap<String, String>,
    arch: &str,
    no_confirm_aur: bool,
    ui: Option<&Arc<UpdateUi>>,
) -> Result<(), String> {
    let mut key_to_bases: HashMap<String, Vec<String>> = HashMap::new();
    let mut all_keys: Vec<String> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for base in approved_bases {
        let Some(dir) = repo_paths.get(base) else {
            continue;
        };
        let Ok(Some(si)) = parse_srcinfo_dir(dir, arch) else {
            continue;
        };
        if !si.invalid_pgp_keys.is_empty() {
            emit_ui(
                ui,
                &aur_node_id(base),
                &format!(
                    "==> [AUR] Warning: {} .SRCINFO contains non-full PGP key ID(s) {:?} (only full 40/64-char fingerprints are accepted for auto-check)",
                    base, si.invalid_pgp_keys
                ),
            );
        }
        for fpr in si.valid_pgp_keys {
            key_to_bases
                .entry(fpr.clone())
                .or_default()
                .push(base.clone());
            if seen_keys.insert(fpr.clone()) {
                all_keys.push(fpr);
            }
        }
    }
    if all_keys.is_empty() {
        return Ok(());
    }
    let report = match check_pgp_keys(cancel, &all_keys) {
        Ok(r) => r,
        Err(e) => {
            emit_ui(
                ui,
                "aur-check",
                &format!("==> [AUR] Warning: PGP preflight skipped ({})", e),
            );
            return Ok(());
        }
    };
    for fpr in &report.subkey_only {
        emit_ui(
            ui,
            "aur-check",
            &format!(
                "==> [AUR] Warning: PGP key {} matches only a subkey (makepkg requires primary key fingerprint)",
                fpr
            ),
        );
    }
    for fpr in &report.unusable {
        emit_ui(
            ui,
            "aur-check",
            &format!(
                "==> [AUR] Warning: PGP key {} is revoked/invalid/disabled in your keyring",
                fpr
            ),
        );
    }
    for fpr in &report.expired {
        emit_ui(
            ui,
            "aur-check",
            &format!(
                "==> [AUR] Warning: PGP key {} is expired in your keyring",
                fpr
            ),
        );
    }
    if report.missing.is_empty() {
        return Ok(());
    }

    let stdin_is_tty = unsafe { libc::isatty(0) } == 1;
    if no_confirm_aur || !stdin_is_tty {
        emit_ui(
            ui,
            "aur-check",
            &format!(
                "==> [AUR] Warning: {} missing PGP signing key(s) from .SRCINFO (not auto-importing in non-interactive mode): gpg --recv-keys {}",
                report.missing.len(),
                report.missing.join(" ")
            ),
        );
        return Ok(());
    }

    let to_stderr = ui_is_ndjson(ui);
    if let Some(u) = ui {
        u.suspend(&format!(
            "[AUR] {} missing PGP signing key(s) required by .SRCINFO",
            report.missing.len()
        ));
    }
    println_prompt_out(
        to_stderr,
        "\n==> [AUR] Missing PGP signing key(s) in your GPG keyring:",
    );
    for fpr in &report.missing {
        let pkgs = key_to_bases
            .get(fpr)
            .map(|v| v.join(", "))
            .unwrap_or_default();
        println_prompt_out(to_stderr, &format!("    {}  (required by: {})", fpr, pkgs));
    }
    print_prompt_out(
        to_stderr,
        "Import these key(s) via `gpg --recv-keys` now? [y/N]: ",
    );
    let mut line_buf = Vec::new();
    let read_res = std::io::stdin().lock().read_until(b'\n', &mut line_buf);
    let mut import_msg = String::new();
    if let Ok(n) = read_res {
        if n > 0 {
            let ans = String::from_utf8_lossy(&line_buf).trim().to_lowercase();
            if ans == "y" || ans == "yes" {
                match recv_and_verify_pgp_keys(cancel, &report.missing) {
                    Ok(after)
                        if after.missing.is_empty()
                            && after.subkey_only.is_empty()
                            && after.unusable.is_empty()
                            && after.expired.is_empty() =>
                    {
                        println_prompt_out(
                            to_stderr,
                            &format!(
                                "==> [AUR] Imported and verified {} primary PGP key(s).",
                                report.missing.len()
                            ),
                        );
                    }
                    Ok(after) => {
                        let mut issues = Vec::new();
                        if !after.missing.is_empty() {
                            issues.push(format!("missing: {}", after.missing.join(", ")));
                        }
                        if !after.subkey_only.is_empty() {
                            issues.push(format!("subkey-only: {}", after.subkey_only.join(", ")));
                        }
                        if !after.unusable.is_empty() {
                            issues.push(format!("revoked/invalid: {}", after.unusable.join(", ")));
                        }
                        if !after.expired.is_empty() {
                            issues.push(format!("expired: {}", after.expired.join(", ")));
                        }
                        import_msg = format!(
                            "==> [AUR] Warning: PGP key verification issues after import ({})",
                            issues.join("; ")
                        );
                        println_prompt_out(to_stderr, &import_msg);
                    }
                    Err(e) => {
                        import_msg = format!("==> [AUR] Warning: {}", e);
                        println_prompt_out(to_stderr, &import_msg);
                    }
                }
            }
        }
    }
    if let Some(u) = ui {
        u.resume();
        if !import_msg.is_empty() {
            u.push_log("aur-check", &import_msg);
        }
    }
    Ok(())
}

pub fn run(cancel: &Cancel, opts: BuildOptions) -> Result<BuildResult, String> {
    let start = Instant::now();
    let mut res = BuildResult::default();
    let ui = opts.ui.clone();
    let ui_ref = ui.as_ref();

    if euid() == 0 && !opts.dry_run {
        return Err("do not run AUR builds as root; makepkg refuses root (pacbolt calls sudo only for pacman)".to_string());
    }
    let mut opts = opts;
    if opts.cache_dir.is_empty() || opts.pkg_dest.is_empty() {
        let (def_aur, def_pkg) = default_cache_dirs()?;
        if opts.cache_dir.is_empty() {
            opts.cache_dir = def_aur;
        }
        if opts.pkg_dest.is_empty() {
            opts.pkg_dest = def_pkg;
        }
    }
    if opts.concurrency <= 0 {
        opts.concurrency = 4;
    }

    let (initial_outdated, initial_info): (Vec<OutdatedPkg>, Option<HashMap<String, Package>>) =
        if opts.has_prechecked {
            (opts.prechecked_outdated.clone(), None)
        } else {
            if let Some(u) = ui_ref {
                u.add_node(
                    "aur-check",
                    "[aur:rpc]",
                    "AUR RPC v5 + clone",
                    Accent::Amber,
                    NodeStatus::Running,
                );
                u.start_node("aur-check", "scanning foreign packages...");
            }
            let foreign = match list_foreign(cancel) {
                Ok(f) => f,
                Err(e) => {
                    if let Some(u) = ui_ref {
                        u.push_log("aur-check", &e);
                        u.finish_node("aur-check", NodeStatus::Failed, &e);
                    }
                    return Err(format!("list foreign packages: {}", e));
                }
            };
            res.foreign_count = foreign.len();
            if foreign.is_empty() {
                if let Some(u) = ui_ref {
                    u.finish_node("aur-check", NodeStatus::Done, "0 foreign pkgs");
                }
                emit_ui(
                    ui_ref,
                    "aur-check",
                    "==> [AUR] No foreign packages installed.",
                );
                res.elapsed_ns = start.elapsed().as_nanos() as i64;
                return Ok(res);
            }
            emit_ui(
                ui_ref,
                "aur-check",
                &format!(
                    "==> [AUR] Checking {} foreign packages via batched RPC v5...",
                    foreign.len()
                ),
            );
            if let Some(u) = ui_ref {
                u.update_detail(
                    "aur-check",
                    &format!("RPC v5 batch check ({} foreign)...", foreign.len()),
                );
            }
            let (out, info) =
                match check_outdated_with_vcs(cancel, &foreign, &opts.rpc_url, opts.devel) {
                    Ok(v) => v,
                    Err(e) => {
                        if let Some(u) = ui_ref {
                            u.push_log("aur-check", &e);
                            u.finish_node("aur-check", NodeStatus::Failed, &e);
                        }
                        return Err(format!("check AUR updates: {}", e));
                    }
                };
            (out, Some(info))
        };

    // Recursively resolve any uninstalled transitive AUR dependencies (BFS) BEFORE syncing repos!
    // Prechecked runs already resolved transitives in the update prefetch thread.
    let mut outdated = if initial_outdated.is_empty() {
        Vec::new()
    } else if opts.has_prechecked {
        initial_outdated.clone()
    } else {
        if let Some(u) = ui_ref {
            u.update_detail("aur-check", "resolving transitive AUR dependencies...");
        }
        resolve_transitive_aur_deps(
            cancel,
            &initial_outdated,
            &opts.rpc_url,
            initial_info.as_ref(),
        )?
    };

    if outdated.is_empty() {
        if let Some(u) = ui_ref {
            u.finish_node(
                "aur-check",
                NodeStatus::Done,
                &format!("{} foreign · all up to date", res.foreign_count),
            );
        }
        emit_ui(
            ui_ref,
            "aur-check",
            "==> [AUR] All AUR packages are up to date.",
        );
        res.elapsed_ns = start.elapsed().as_nanos() as i64;
        return Ok(res);
    }

    // Sync PKGBUILDs concurrently; if `pre_synced` was provided, also sync any newly resolved transitive bases!
    let mut synced = if opts.dry_run {
        SyncResult::default()
    } else if let Some(ref pre) = opts.pre_synced {
        let mut merged = pre.clone();
        let missing_pkgs: Vec<OutdatedPkg> = outdated
            .iter()
            .filter(|p| {
                !merged.paths.contains_key(&p.package_base)
                    && !merged.errors.contains_key(&p.package_base)
            })
            .cloned()
            .collect();
        if !missing_pkgs.is_empty() {
            if let Some(u) = ui_ref {
                u.update_detail(
                    "aur-check",
                    &format!("cloning {} transitive AUR dep(s)...", missing_pkgs.len()),
                );
            }
            let extra = sync_repos(
                cancel,
                &missing_pkgs,
                &opts.cache_dir,
                &opts.git_base_url,
                opts.concurrency.max(6),
            );
            merged.paths.extend(extra.paths);
            merged.prev_commits.extend(extra.prev_commits);
            merged.errors.extend(extra.errors);
            if let Some(u) = ui_ref {
                let status = if merged.errors.is_empty() {
                    NodeStatus::Done
                } else {
                    NodeStatus::Warn
                };
                u.finish_node(
                    "aur-check",
                    status,
                    &format!(
                        "{} cloned · {} err",
                        merged.paths.len(),
                        merged.errors.len()
                    ),
                );
            }
        }
        merged
    } else {
        if let Some(u) = ui_ref {
            u.update_detail(
                "aur-check",
                &format!("cloning {} PKGBUILD repo(s)...", outdated.len()),
            );
        }
        emit_ui(
            ui_ref,
            "aur-check",
            &format!(
                "==> [AUR] Syncing PKGBUILDs concurrently (shallow clones -> {})...",
                opts.cache_dir
            ),
        );
        let sr = sync_repos(
            cancel,
            &outdated,
            &opts.cache_dir,
            &opts.git_base_url,
            opts.concurrency.max(6),
        );
        if let Some(u) = ui_ref {
            u.finish_node(
                "aur-check",
                if sr.errors.is_empty() {
                    NodeStatus::Done
                } else {
                    NodeStatus::Warn
                },
                &format!("{} cloned · {} err", sr.paths.len(), sr.errors.len()),
            );
        }
        sr
    };

    // If `--devel` is enabled, probe floating git remotes via parallel `git ls-remote` against `devel.json`
    // and skip VCS packages whose RPC version did not bump AND whose upstream SHAs are confirmed unchanged.
    // Never fail open: probe or .SRCINFO errors emit a loud warning and preserve previous devel.json state.
    let arch = detect_arch();
    let devel_path = default_devel_path().ok();
    let mut probed_vcs: HashMap<String, Vec<VcsRef>> = HashMap::new();
    let mut devel_rebuilt_bases: HashSet<String> = HashSet::new();
    if opts.devel && !opts.dry_run {
        const MAX_VCS_SOURCES_PER_BASE: usize = 16;
        let mut vcs_targets: Vec<(String, String, String)> = Vec::new();
        let mut vcs_target_counts: HashMap<String, usize> = HashMap::new();
        let mut seen_bases: HashSet<String> = HashSet::new();
        for p in &outdated {
            if !p.is_vcs || !seen_bases.insert(p.package_base.clone()) {
                continue;
            }
            if let Some(dir) = synced.paths.get(&p.package_base) {
                match parse_srcinfo_dir(dir, &arch) {
                    Ok(Some(si)) => {
                        let capped = si.git_sources.into_iter().take(MAX_VCS_SOURCES_PER_BASE);
                        let mut cnt = 0usize;
                        for (url, ref_spec) in capped {
                            vcs_targets.push((p.package_base.clone(), url, ref_spec));
                            cnt += 1;
                        }
                        if cnt > 0 {
                            vcs_target_counts.insert(p.package_base.clone(), cnt);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        emit_ui(
                            ui_ref,
                            "aur-check",
                            &format!(
                                "==> [AUR] Warning: --devel skipped {} (.SRCINFO parse error: {})",
                                p.package_base, e
                            ),
                        );
                    }
                }
            }
        }
        if !vcs_targets.is_empty() {
            if let Some(u) = ui_ref {
                u.update_detail(
                    "aur-check",
                    &format!(
                        "checking {} VCS remote(s) via git ls-remote...",
                        vcs_targets.len()
                    ),
                );
            }
            let (ok_refs, probe_errs) =
                probe_vcs_remotes(cancel, &vcs_targets, opts.concurrency.max(6) as usize);
            probed_vcs = ok_refs;
            for (base, errs) in &probe_errs {
                emit_ui(
                    ui_ref,
                    "aur-check",
                    &format!(
                        "==> [AUR] Warning: --devel remote probe failed for {}: {}",
                        base,
                        errs.join("; ")
                    ),
                );
            }
            let prev_state: DevelState = devel_path
                .as_deref()
                .map(load_devel_state)
                .unwrap_or_default();
            let mut keep_bases: HashSet<String> = HashSet::new();
            for p in &outdated {
                let rpc_bumped =
                    p.is_dep || compare_versions(&p.aur_version, &p.installed_version) > 0;
                if rpc_bumped {
                    keep_bases.insert(p.package_base.clone());
                    continue;
                }
                if probe_errs.contains_key(&p.package_base) {
                    continue;
                }
                let expected_cnt = vcs_target_counts.get(&p.package_base).copied().unwrap_or(0);
                if expected_cnt > 0 {
                    if let Some(remote_refs) = probed_vcs.get(&p.package_base) {
                        if remote_refs.len() == expected_cnt {
                            let unchanged = prev_state
                                .get(&p.package_base)
                                .map(|saved| saved == remote_refs)
                                .unwrap_or(false);
                            if !unchanged {
                                keep_bases.insert(p.package_base.clone());
                                devel_rebuilt_bases.insert(p.package_base.clone());
                            }
                        }
                    }
                }
            }
            outdated.retain(|p| keep_bases.contains(&p.package_base));
            synced.paths.retain(|b, _| keep_bases.contains(b));
            synced.errors.retain(|b, _| keep_bases.contains(b));
        } else {
            outdated
                .retain(|p| p.is_dep || compare_versions(&p.aur_version, &p.installed_version) > 0);
        }
    }

    res.outdated = outdated.clone();
    if outdated.is_empty() {
        emit_ui(
            ui_ref,
            "aur-check",
            "==> [AUR] All AUR packages are up to date.",
        );
        res.elapsed_ns = start.elapsed().as_nanos() as i64;
        return Ok(res);
    }

    let explicit_cnt = outdated.iter().filter(|p| !p.is_dep).count();
    let dep_cnt = outdated.iter().filter(|p| p.is_dep).count();
    let header_msg = if dep_cnt > 0 {
        format!(
            "==> [AUR] {} outdated package(s) + {} new transitive dependency(ies):",
            explicit_cnt, dep_cnt
        )
    } else {
        format!("==> [AUR] {} outdated package(s):", explicit_cnt)
    };
    emit_ui(ui_ref, "aur-check", &header_msg);
    for p in &outdated {
        let dep_tag = if p.is_dep {
            format!(" [new dep for {}]", p.required_by.join(","))
        } else {
            String::new()
        };
        emit_ui(
            ui_ref,
            "aur-check",
            &format!(
                "    {:<28} {:<18} -> {:<18} [{}]{}",
                p.name,
                p.installed_version,
                p.aur_version,
                aur_pkg_kind(p),
                dep_tag
            ),
        );
    }

    if opts.dry_run {
        res.elapsed_ns = start.elapsed().as_nanos() as i64;
        return Ok(res);
    }

    res.cloned_repos = synced.paths.len();
    let mut failed_tokens: HashSet<String> = HashSet::new();
    let mut err_keys: Vec<&String> = synced.errors.keys().collect();
    err_keys.sort();
    for base in err_keys {
        let err_s = synced.errors[base].clone();
        mark_base_failed_tokens(base, &outdated, &mut failed_tokens);
        if let Some(u) = ui_ref {
            let nid = aur_node_id(base);
            u.add_node(&nid, "[aur]", base, Accent::Red, NodeStatus::Failed);
            u.push_log(&nid, &err_s);
            u.finish_node(&nid, NodeStatus::Failed, &err_s);
        }
        res.failed.push(BuildFailure {
            name: base.clone(),
            package_base: base.clone(),
            err: err_s,
        });
    }

    let layers = group_by_layers(&outdated);
    res.layers_count = layers.len();

    // Register every AUR package base in the NOM tree + Live Waterfall Gantt up front!
    if let Some(u) = ui_ref {
        u.set_aur_outdated(outdated.len());
        u.set_aur_progress(0, layers.len(), 0, 0, res.failed.len(), 0);
        if !opts.no_confirm_aur {
            u.add_node(
                "aur-review",
                "[aur:rev]",
                "PKGBUILD review",
                Accent::Amber,
                NodeStatus::Queued,
            );
        }
        let mut reg_bases: HashSet<String> = HashSet::new();
        for (li, layer) in layers.iter().enumerate() {
            for p in layer {
                if !synced.paths.contains_key(&p.package_base) {
                    continue;
                }
                if !reg_bases.insert(p.package_base.clone()) {
                    continue;
                }
                let nid = aur_node_id(&p.package_base);
                let tag = if p.is_dep {
                    format!("[L{}:dep]", li + 1)
                } else {
                    format!("[L{}:aur]", li + 1)
                };
                let lbl = format!("{} [{}]", p.package_base, aur_pkg_kind(p));
                u.add_node(&nid, &tag, &lbl, Accent::Amber, NodeStatus::Queued);
                let q_det = if li > 0 {
                    format!(
                        "{} → {} (waits for L{})",
                        p.installed_version, p.aur_version, li
                    )
                } else {
                    format!("{} → {}", p.installed_version, p.aur_version)
                };
                u.update_detail(&nid, &q_det);
            }
        }
    }

    // Review PKGBUILDs in topological layer order (transitive deps reviewed BEFORE their dependents).
    let ordered_for_review: Vec<OutdatedPkg> = layers.iter().flatten().cloned().collect();
    let approved_bases: HashSet<String> = if opts.no_confirm_aur {
        synced.paths.keys().cloned().collect()
    } else {
        if let Some(u) = ui_ref {
            u.start_node(
                "aur-review",
                &format!("reviewing {} PKGBUILD diff(s)...", synced.paths.len()),
            );
            u.suspend(&format!(
                "[AUR] Reviewing PKGBUILD diffs for {} package(s)...",
                synced.paths.len()
            ));
        }
        let to_stderr = ui_ref.map(|u| u.is_ndjson()).unwrap_or(false);
        let rev = review_pkgbuilds(cancel, &ordered_for_review, &synced, to_stderr);
        if let Some(u) = ui_ref {
            u.resume();
            match &rev {
                Ok(approved) => {
                    u.finish_node(
                        "aur-review",
                        NodeStatus::Done,
                        &format!("{} approved", approved.len()),
                    );
                }
                Err(e) => {
                    u.push_log("aur-review", e);
                    u.finish_node("aur-review", NodeStatus::Failed, e);
                }
            }
        }
        #[allow(clippy::question_mark)]
        match rev {
            Ok(v) => v,
            Err(e) => return Err(e),
        }
    };

    // Mark user-declined bases AND seed failed_tokens so dependents never build without declined deps!
    {
        let mut seen_skip: HashSet<String> = HashSet::new();
        for (li, layer) in layers.iter().enumerate() {
            for p in layer {
                if synced.paths.contains_key(&p.package_base)
                    && !approved_bases.contains(&p.package_base)
                    && seen_skip.insert(p.package_base.clone())
                {
                    mark_base_failed_tokens(&p.package_base, &outdated, &mut failed_tokens);
                    if let Some(u) = ui_ref {
                        u.finish_node(
                            &aur_node_id(&p.package_base),
                            NodeStatus::Warn,
                            "skipped in review",
                        );
                    }
                    res.pkg_metrics.push(AurPkgMetric {
                        name: p.name.clone(),
                        package_base: p.package_base.clone(),
                        old_version: p.installed_version.clone(),
                        new_version: p.aur_version.clone(),
                        layer: li + 1,
                        kind: aur_pkg_kind(p).to_string(),
                        status: "skipped".to_string(),
                        duration_ms: 0,
                        fetch_ms: 0,
                        pkg_files: 0,
                        error: "skipped in review".to_string(),
                    });
                }
            }
        }
    }

    if approved_bases.is_empty() {
        emit_ui(
            ui_ref,
            "aur-check",
            "==> [AUR] No packages approved for build.",
        );
        res.elapsed_ns = start.elapsed().as_nanos() as i64;
        return Ok(res);
    }

    // Compute reachable approved bases in layer order BEFORE upfront official dep install & prefetch,
    // propagating sync-failed / review-declined dependency failures across layers!
    let mut reachable_by_layer: Vec<Vec<OutdatedPkg>> = Vec::with_capacity(layers.len());
    let mut all_reachable_bases: Vec<OutdatedPkg> = Vec::new();
    let mut seen_planned_bases: HashSet<String> = HashSet::new();
    for (li, layer) in layers.iter().enumerate() {
        let mut layer_ready: Vec<OutdatedPkg> = Vec::new();
        for p in layer {
            if has_failed_dep(p, &failed_tokens) {
                let err_s = "skipped due to failed or declined AUR dependency".to_string();
                mark_base_failed_tokens(&p.package_base, &outdated, &mut failed_tokens);
                if let Some(u) = ui_ref {
                    u.finish_node(&aur_node_id(&p.package_base), NodeStatus::Failed, &err_s);
                }
                res.pkg_metrics.push(AurPkgMetric {
                    name: p.name.clone(),
                    package_base: p.package_base.clone(),
                    old_version: p.installed_version.clone(),
                    new_version: p.aur_version.clone(),
                    layer: li + 1,
                    kind: aur_pkg_kind(p).to_string(),
                    status: "failed".to_string(),
                    duration_ms: 0,
                    fetch_ms: 0,
                    pkg_files: 0,
                    error: err_s.clone(),
                });
                res.failed.push(BuildFailure {
                    name: p.name.clone(),
                    package_base: p.package_base.clone(),
                    err: err_s,
                });
                continue;
            }
            if !approved_bases.contains(&p.package_base)
                || !synced.paths.contains_key(&p.package_base)
            {
                continue;
            }
            if seen_planned_bases.insert(p.package_base.clone()) {
                layer_ready.push(p.clone());
                all_reachable_bases.push(p.clone());
            }
        }
        reachable_by_layer.push(layer_ready);
    }

    if all_reachable_bases.is_empty() {
        res.elapsed_ns = start.elapsed().as_nanos() as i64;
        return Ok(res);
    }

    crate::util::ensure_private_dir(&opts.pkg_dest, "PKGDEST")
        .map_err(|e| format!("create PKGDEST {}: {}", opts.pkg_dest, e))?;

    // Upfront `.SRCINFO` validpgpkeys check (pure static read; prompts once if interactive & missing).
    let reachable_base_names: Vec<String> = all_reachable_bases
        .iter()
        .map(|p| p.package_base.clone())
        .collect();
    check_and_prompt_pgp_keys(
        cancel,
        &reachable_base_names,
        &synced.paths,
        &arch,
        opts.no_confirm_aur,
        ui_ref,
    )?;

    // 1-shot upfront official-repo dependency installation across ALL reachable layers!
    let mut upfront_deps_ok = true;
    if !opts.no_install {
        if let Err(dep_err) =
            install_missing_repo_deps(cancel, &all_reachable_bases, &outdated, 0, ui_ref)
        {
            if cancel.is_cancelled() {
                return Err("context canceled".to_string());
            }
            upfront_deps_ok = false;
            emit_ui(
                ui_ref,
                "aur-check",
                &format!(
                    "==> [AUR] Note: upfront repo dep batch failed ({}); will retry per layer",
                    dep_err
                ),
            );
        }
    }

    // Fail-closed sudo invalidation BEFORE any untrusted `makepkg` invocation!
    drop_sudo_ticket()?;

    let gate = Arc::new(MakepkgGate::new(opts.concurrency.max(1) as usize));
    let shared_active = Arc::new(AtomicUsize::new(0));
    let verify_results: Arc<Mutex<HashMap<String, VerifyOutcome>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let background_bases: Vec<String> = {
        let mut seen: HashSet<String> = HashSet::new();
        let mut bases = Vec::new();
        for p in reachable_by_layer.iter().skip(1).flatten() {
            if seen.insert(p.package_base.clone()) {
                bases.push(p.package_base.clone());
            }
        }
        bases
    };
    let mut prefetch: Option<BackgroundPrefetch> = None;

    let mut wanted_by_base: HashMap<String, HashSet<String>> = HashMap::new();
    let mut dep_subpkgs: HashSet<String> = HashSet::new();
    for p in &outdated {
        wanted_by_base
            .entry(p.package_base.clone())
            .or_default()
            .insert(p.name.clone());
        if p.is_dep {
            dep_subpkgs.insert(p.name.clone());
        }
    }

    let mut built_total = 0usize;
    let mut cached_total = 0usize;
    let mut failed_total = res.failed.len();
    let mut devel_updates: DevelState = HashMap::new();

    for (li, planned_layer) in reachable_by_layer.iter().enumerate() {
        if li > 0 {
            if let Some(pf) = prefetch.as_mut() {
                pf.stop_and_join();
            }
        }
        let mut to_build: Vec<OutdatedPkg> = Vec::new();
        let mut preverified: HashMap<String, u64> = HashMap::new();
        for p in planned_layer {
            if has_failed_dep(p, &failed_tokens) {
                let err_s = "skipped due to failed AUR dependency".to_string();
                mark_base_failed_tokens(&p.package_base, &outdated, &mut failed_tokens);
                if let Some(u) = ui_ref {
                    u.finish_node(&aur_node_id(&p.package_base), NodeStatus::Failed, &err_s);
                }
                res.pkg_metrics.push(AurPkgMetric {
                    name: p.name.clone(),
                    package_base: p.package_base.clone(),
                    old_version: p.installed_version.clone(),
                    new_version: p.aur_version.clone(),
                    layer: li + 1,
                    kind: aur_pkg_kind(p).to_string(),
                    status: "failed".to_string(),
                    duration_ms: 0,
                    fetch_ms: 0,
                    pkg_files: 0,
                    error: err_s.clone(),
                });
                res.failed.push(BuildFailure {
                    name: p.name.clone(),
                    package_base: p.package_base.clone(),
                    err: err_s,
                });
                failed_total += 1;
                continue;
            }
            let outcome = verify_results.lock().unwrap().remove(&p.package_base);
            match outcome {
                Some(VerifyOutcome::Failed { err, fetch_ms }) => {
                    mark_base_failed_tokens(&p.package_base, &outdated, &mut failed_tokens);
                    emit_ui(
                        ui_ref,
                        &aur_node_id(&p.package_base),
                        &format!("    [FAIL] {}: {}", p.name, err),
                    );
                    res.pkg_metrics.push(AurPkgMetric {
                        name: p.name.clone(),
                        package_base: p.package_base.clone(),
                        old_version: p.installed_version.clone(),
                        new_version: p.aur_version.clone(),
                        layer: li + 1,
                        kind: aur_pkg_kind(p).to_string(),
                        status: "failed".to_string(),
                        duration_ms: 0,
                        fetch_ms,
                        pkg_files: 0,
                        error: err.clone(),
                    });
                    res.failed.push(BuildFailure {
                        name: p.name.clone(),
                        package_base: p.package_base.clone(),
                        err,
                    });
                    failed_total += 1;
                    continue;
                }
                Some(VerifyOutcome::Ok { fetch_ms }) => {
                    preverified.insert(p.package_base.clone(), fetch_ms);
                }
                None => {}
            }
            to_build.push(p.clone());
        }
        if to_build.is_empty() {
            continue;
        }

        if let Some(u) = ui_ref {
            u.set_aur_progress(
                li + 1,
                layers.len(),
                built_total,
                cached_total,
                failed_total,
                shared_active.load(Ordering::SeqCst),
            );
        }

        if !opts.no_install && !upfront_deps_ok {
            if let Err(dep_err) =
                install_missing_repo_deps(cancel, &to_build, &outdated, li + 1, ui_ref)
            {
                if cancel.is_cancelled() {
                    return Err("context canceled".to_string());
                }
                emit_ui(
                    ui_ref,
                    "aur-check",
                    &format!(
                        "==> [AUR] Warning: layer {} repo dep install failed ({}); continuing to build",
                        li + 1,
                        dep_err
                    ),
                );
            }
        }

        // Fail-closed sudo invalidation BEFORE EVERY layer's untrusted `makepkg` builds!
        drop_sudo_ticket()?;

        gate.begin_foreground(to_build.len());
        if li == 0 && opts.concurrency > 1 && !background_bases.is_empty() {
            let pf_workers = ((opts.concurrency / 2).max(1) as usize).min(background_bases.len());
            prefetch = Some(BackgroundPrefetch::start(
                cancel.clone(),
                background_bases.clone(),
                synced.paths.clone(),
                opts.pkg_dest.clone(),
                pf_workers,
                gate.clone(),
                shared_active.clone(),
                verify_results.clone(),
                ui_ref.cloned(),
            ));
        }

        let mut build_workers = opts.concurrency.min(to_build.len() as i64);
        if build_workers < 1 {
            build_workers = 1;
        }
        let build_workers = build_workers as usize;
        emit_ui(
            ui_ref,
            "aur-check",
            &format!(
                "==> [AUR] Layer {}/{}: building {} package base(s) (workers={})...",
                li + 1,
                layers.len(),
                to_build.len(),
                build_workers
            ),
        );

        // CPU-aware MAKEFLAGS: don't let I/O-bound -bin repacks steal compile cores from src builds!
        let cpus = num_cpus() as i64;
        let src_count = to_build.iter().filter(|p| !p.is_bin).count();
        let src_workers = src_count.min(build_workers).max(1) as i64;
        let per_src_jobs = (cpus / src_workers).max(1);

        let layer_out = build_layer_parallel(
            cancel,
            &to_build,
            &synced.paths,
            &wanted_by_base,
            &opts.pkg_dest,
            build_workers,
            per_src_jobs,
            li + 1,
            layers.len(),
            built_total,
            cached_total,
            failed_total,
            &gate,
            &shared_active,
            &preverified,
            ui_ref,
        );
        gate.end_foreground();
        if cancel.is_cancelled() {
            if let Some(pf) = prefetch.as_mut() {
                pf.stop_and_join();
            }
            return Err("context canceled".to_string());
        }
        built_total += layer_out.built_count;
        cached_total += layer_out.cached_count;
        failed_total += layer_out.fails.len();
        res.cached_count += layer_out.cached_count;
        res.pkg_metrics.extend(layer_out.metrics);
        let mut layer_failed_bases: HashSet<String> = HashSet::new();
        for bf in layer_out.fails {
            let fail_base = if bf.package_base.is_empty() {
                bf.name.clone()
            } else {
                bf.package_base.clone()
            };
            emit_ui(
                ui_ref,
                &aur_node_id(&fail_base),
                &format!("    [FAIL] {}: {}", bf.name, bf.err),
            );
            layer_failed_bases.insert(bf.name.clone());
            layer_failed_bases.insert(fail_base.clone());
            mark_base_failed_tokens(&fail_base, &outdated, &mut failed_tokens);
            res.failed.push(bf);
        }
        let layer_files = layer_out.files;
        res.built_pkgs.extend(layer_files.clone());

        if let Some(u) = ui_ref {
            u.set_aur_progress(
                li + 1,
                layers.len(),
                built_total,
                cached_total,
                failed_total,
                shared_active.load(Ordering::SeqCst),
            );
        }

        if !layer_files.is_empty() && !opts.no_install {
            // DESIGN Invariant 2 shutdown gate: stop/kill/reap all in-flight verifysource
            // process groups BEFORE any sudo call (pacman -U / pacman -D / repo deps).
            if let Some(pf) = prefetch.as_mut() {
                pf.stop_and_join();
            }
            // Snapshot already-installed package names (fail-closed!) so `--asdeps` is applied ONLY
            // to genuinely new transitive dependencies (never demoting an already-explicit package!).
            let installed_before = list_installed_pkg_names(cancel)?;
            let has_devel_rebuild = to_build
                .iter()
                .any(|p| devel_rebuilt_bases.contains(&p.package_base));

            let inst_id = format!("aur-install-L{}", li + 1);
            let banner = format!(
                "[AUR] Installing {} built package(s) from layer {} via pacman -U...",
                layer_files.len(),
                li + 1
            );
            if let Some(u) = ui_ref {
                u.add_node(
                    &inst_id,
                    "[aur:U]",
                    &format!("pacman -U L{} ({} pkg)", li + 1, layer_files.len()),
                    Accent::Orange,
                    NodeStatus::Running,
                );
                u.start_node(&inst_id, "sudo pacman -U");
                u.suspend(&banner);
            } else {
                println!(
                    "==> [AUR] Installing {} built package(s) from layer {} in a single pacman -U transaction...",
                    layer_files.len(),
                    li + 1
                );
            }
            if cancel.is_cancelled() {
                return Err(finish_canceled_node(ui_ref, &inst_id));
            }
            let mut u_cmd = Command::new("sudo");
            u_cmd.arg("pacman").arg("-U");
            if !has_devel_rebuild {
                u_cmd.arg("--needed");
            }
            u_cmd
                .arg("--")
                .args(&layer_files)
                .stdin(Stdio::inherit())
                .stdout(if ui_is_ndjson(ui_ref) {
                    stderr_stdio()
                } else {
                    Stdio::inherit()
                })
                .stderr(Stdio::inherit());
            let log_path = PacmanLogCursor::resolve_path(&opts.log_file);
            let cursor = PacmanLogCursor::capture(&log_path);
            let txn_start_ms = ui_ref.map(|u| u.elapsed_ms()).unwrap_or(0);
            if cancel.is_cancelled() {
                return Err(finish_canceled_node(ui_ref, &inst_id));
            }
            let status_res = u_cmd.status();
            let txn_end_ms = ui_ref.map(|u| u.elapsed_ms()).unwrap_or(txn_start_ms);
            let txn_end_unix = metrics::now_unix_secs() as i64;
            let mut delta = match &status_res {
                Ok(st) if st.success() => {
                    cursor.read_delta(txn_end_ms.saturating_sub(txn_start_ms), txn_end_unix)
                }
                _ => metrics::PacmanDeltaAttribution::default(),
            };
            let layer_source = format!("aur-L{}", li + 1);
            for h in &mut delta.hooks {
                h.source = layer_source.clone();
            }
            res.pacman_pkg_ops = res.pacman_pkg_ops.saturating_add(delta.pkg_ops);
            res.pacman_txn_ms = res.pacman_txn_ms.saturating_add(delta.txn_ms);
            res.hooks.extend(delta.hooks.clone());
            if let Some(u) = ui_ref {
                if delta.pkg_ops > 0 || delta.txn_ms >= 500 {
                    let st = txn_start_ms
                        .saturating_add(delta.txn_start_offset_ms)
                        .min(txn_end_ms);
                    let en = st.saturating_add(delta.txn_ms).min(txn_end_ms);
                    u.add_child_span_after(
                        &inst_id,
                        &aur_alpm_txn_span_id(li + 1),
                        "[alpm]",
                        &format!("ALPM unpack L{}", li + 1),
                        Accent::Orange,
                        NodeStatus::Done,
                        st,
                        en,
                        &format!("{} pkg(s)", delta.pkg_ops),
                    );
                }
                for i in slow_hook_indices(&delta.hooks, 8) {
                    let h = &delta.hooks[i];
                    let st = txn_start_ms
                        .saturating_add(h.start_offset_ms)
                        .min(txn_end_ms);
                    let en = st.saturating_add(h.duration_ms).min(txn_end_ms);
                    u.add_child_span_after(
                        &inst_id,
                        &aur_hook_span_id(li + 1, i, &h.name),
                        "[hook]",
                        &h.name,
                        Accent::Amber,
                        NodeStatus::Done,
                        st,
                        en,
                        &format!("{} hook", h.phase),
                    );
                }
            }

            // Mark only newly-installed transitive dep subpackages as `--asdeps` while sudo is active.
            let mut asdeps_err: Option<String> = None;
            let install_ok = matches!(&status_res, Ok(st) if st.success());
            if install_ok {
                if cancel.is_cancelled() {
                    return Err(finish_canceled_node(ui_ref, &inst_id));
                }
                let mut new_dep_names: Vec<String> = layer_files
                    .iter()
                    .map(|f| parse_pkg_name_from_filename(&path_base(f)))
                    .filter(|n| {
                        !n.is_empty()
                            && dep_subpkgs.contains(n)
                            && !installed_before.contains(n)
                            && validate_pkg_name(n).is_ok()
                    })
                    .collect();
                new_dep_names.sort();
                new_dep_names.dedup();
                if !new_dep_names.is_empty() {
                    if cancel.is_cancelled() {
                        return Err(finish_canceled_node(ui_ref, &inst_id));
                    }
                    match Command::new("sudo")
                        .arg("pacman")
                        .arg("-D")
                        .arg("--asdeps")
                        .arg("--quiet")
                        .arg("--")
                        .args(&new_dep_names)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .output()
                    {
                        Ok(o) if o.status.success() => {}
                        Ok(o) => {
                            asdeps_err = Some(format!(
                                "pacman -D --asdeps warning: {}",
                                String::from_utf8_lossy(&o.stderr).trim()
                            ));
                        }
                        Err(e) => {
                            asdeps_err = Some(format!("pacman -D --asdeps warning: {}", e));
                        }
                    }
                }
            }

            if let Some(u) = ui_ref {
                u.resume();
                if let Some(ref w) = asdeps_err {
                    u.push_log(&inst_id, w);
                }
            } else if let Some(ref w) = asdeps_err {
                eprintln!("==> [AUR] {}", w);
            }

            let status = status_res.map_err(|e| {
                let err_s = format!("batched pacman -U failed: {}", e);
                if let Some(u) = ui_ref {
                    u.push_log(&inst_id, &err_s);
                    u.finish_node(&inst_id, NodeStatus::Failed, &err_s);
                }
                err_s
            })?;
            if !status.success() {
                let err_s = format!("batched pacman -U failed: {}", exit_status_message(status));
                if let Some(u) = ui_ref {
                    u.push_log(&inst_id, &err_s);
                    u.finish_node(&inst_id, NodeStatus::Failed, &err_s);
                }
                return Err(err_s);
            }
            if let Some(err_s) = asdeps_err {
                if let Some(u) = ui_ref {
                    u.finish_node(&inst_id, NodeStatus::Failed, &err_s);
                }
                return Err(err_s);
            }
            if let Some(u) = ui_ref {
                u.finish_node(
                    &inst_id,
                    NodeStatus::Done,
                    &format!("{} pkg(s) installed", layer_files.len()),
                );
            }

            // Record updated VCS SHAs ONLY after both build AND install succeeded!
            for p in &to_build {
                if !layer_failed_bases.contains(&p.name)
                    && !layer_failed_bases.contains(&p.package_base)
                {
                    if let Some(refs) = probed_vcs.get(&p.package_base) {
                        devel_updates.insert(p.package_base.clone(), refs.clone());
                    }
                }
            }
        }
    }

    if !devel_updates.is_empty() && !opts.no_install && !opts.dry_run {
        if let Some(ref dp) = devel_path {
            if let Err(e) = update_devel_state(dp, &devel_updates) {
                emit_ui(
                    ui_ref,
                    "aur-check",
                    &format!("==> [AUR] Warning: could not update {}: {}", dp, e),
                );
            }
        }
    }

    res.built_pkgs = unique_strings(&res.built_pkgs);
    if !res.built_pkgs.is_empty() && opts.no_install {
        emit_ui(
            ui_ref,
            "aur-check",
            &format!(
                "==> [AUR] Built {} package(s) ready in {} (--no-install)",
                res.built_pkgs.len(),
                opts.pkg_dest
            ),
        );
    }
    res.elapsed_ns = start.elapsed().as_nanos() as i64;
    Ok(res)
}

fn review_pkgbuilds(
    cancel: &Cancel,
    outdated: &[OutdatedPkg],
    synced: &SyncResult,
    to_stderr: bool,
) -> Result<HashSet<String>, String> {
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    let mut approved: HashSet<String> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();

    for p in outdated {
        if cancel.is_cancelled() {
            return Err("context canceled".to_string());
        }
        let base = p.package_base.clone();
        if !seen.insert(base.clone()) {
            continue;
        }
        let dir = match synced.paths.get(&base) {
            Some(d) => d.clone(),
            None => continue,
        };
        let dep_badge = if p.is_dep {
            format!(" [NEW transitive dep of {}]", p.required_by.join(", "))
        } else {
            String::new()
        };
        println_prompt_out(
            to_stderr,
            &format!(
                "\n--- PKGBUILD review: {} ({} -> {}){} ---",
                base, p.installed_version, p.aur_version, dep_badge
            ),
        );
        if let Some(prev) = synced.prev_commits.get(&base) {
            if !prev.is_empty() {
                let mut stat_cmd = Command::new("git");
                stat_cmd.args([
                    "-C",
                    &dir,
                    "diff",
                    "--no-ext-diff",
                    &format!("{}..HEAD", prev),
                    "--stat",
                    "--",
                    ".",
                ]);
                match run_command_output_cancelable(cancel, stat_cmd) {
                    Ok(out) => {
                        if out.status.success() && !out.stdout.trim_ascii().is_empty() {
                            print_prompt_out(
                                to_stderr,
                                &sanitize_terminal_text(&String::from_utf8_lossy(&out.stdout)),
                            );
                        }
                    }
                    Err(CommandError::Canceled) => {
                        return Err("context canceled".to_string());
                    }
                    Err(CommandError::Io(_)) => {}
                }
                let mut diff_cmd = Command::new("git");
                diff_cmd.args([
                    "-C",
                    &dir,
                    "diff",
                    "--no-ext-diff",
                    &format!("{}..HEAD", prev),
                    "--",
                    ".",
                ]);
                match run_command_output_cancelable(cancel, diff_cmd) {
                    Ok(out) if out.status.success() => {
                        print_full(
                            &sanitize_terminal_text(&String::from_utf8_lossy(&out.stdout)),
                            to_stderr,
                        );
                    }
                    Err(CommandError::Canceled) => {
                        return Err("context canceled".to_string());
                    }
                    _ => {
                        // Fail-closed fallback: display full bounded tracked tree if git diff fails.
                        print_repo_scripts(cancel, &dir, to_stderr)?;
                    }
                }
            } else {
                print_repo_scripts(cancel, &dir, to_stderr)?;
            }
        } else {
            print_repo_scripts(cancel, &dir, to_stderr)?;
        }
        print_prompt_out(
            to_stderr,
            &format!("Approve building {}? [y/N/a(ll)/q(uit)]: ", base),
        );
        let mut line_buf: Vec<u8> = Vec::new();
        let n = reader
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("aborted PKGBUILD review (non-interactive stdin; pass --noconfirm-aur to opt out of review)".to_string());
        }
        let ans = String::from_utf8_lossy(&line_buf).trim().to_lowercase();
        match ans.as_str() {
            "y" | "yes" => {
                approved.insert(base);
            }
            "a" | "all" => {
                for b in synced.paths.keys() {
                    approved.insert(b.clone());
                }
                return Ok(approved);
            }
            "q" | "quit" => {
                return Err("cancelled by user during PKGBUILD review".to_string());
            }
            _ => {
                println_prompt_out(to_stderr, &format!("    Skipped {}", base));
            }
        }
    }
    Ok(approved)
}

fn print_full(s: &str, to_stderr: bool) {
    if to_stderr {
        eprint!("{}", s);
        if !s.is_empty() && !s.ends_with('\n') {
            eprintln!();
        }
    } else {
        print!("{}", s);
        if !s.is_empty() && !s.ends_with('\n') {
            println!();
        }
    }
}

const MAX_REVIEW_FILE_BYTES: u64 = 4 << 20;

fn read_bounded_regular_file(path: &str) -> Result<String, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = fs::OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let file = opts
        .open(path)
        .map_err(|e| format!("refusing unreadable/symlink file {}: {}", path, e))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!("refusing non-regular file {}", path));
    }
    if meta.len() > MAX_REVIEW_FILE_BYTES {
        return Err(format!(
            "refusing oversized file {} ({} bytes > {} cap)",
            path,
            meta.len(),
            MAX_REVIEW_FILE_BYTES
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_REVIEW_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > MAX_REVIEW_FILE_BYTES {
        return Err(format!("refusing oversized file {}", path));
    }
    Ok(sanitize_terminal_text(&String::from_utf8_lossy(&buf)))
}

fn print_repo_scripts(cancel: &Cancel, dir: &str, to_stderr: bool) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    let mut rel_files: Vec<String> = Vec::new();
    let mut cmd = Command::new("git");
    cmd.args(["-C", dir, "ls-files", "-z"]);
    match run_command_output_cancelable(cancel, cmd) {
        Ok(out) => {
            if out.status.success() {
                for part in out.stdout.split(|&b| b == 0) {
                    if part.is_empty() {
                        continue;
                    }
                    let rel = String::from_utf8_lossy(part).into_owned();
                    if !rel.starts_with('/') && !rel.contains("..") {
                        rel_files.push(rel);
                    }
                }
            }
        }
        Err(CommandError::Canceled) => return Err("context canceled".to_string()),
        Err(CommandError::Io(_)) => {}
    }
    if rel_files.is_empty() {
        for name in ["PKGBUILD", ".SRCINFO"] {
            if fs::symlink_metadata(join_paths(&[dir, name])).is_ok() {
                rel_files.push(name.to_string());
            }
        }
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".install") {
                    rel_files.push(name);
                }
            }
        }
    }
    rel_files.sort();
    rel_files.dedup();
    if let Some(pos) = rel_files.iter().position(|f| f == "PKGBUILD") {
        let pb = rel_files.remove(pos);
        rel_files.insert(0, pb);
    }
    for rel in rel_files {
        println_prompt_out(
            to_stderr,
            &format!("--- {} ---", sanitize_terminal_text(&rel)),
        );
        let full = join_paths(&[dir, &rel]);
        match read_bounded_regular_file(&full) {
            Ok(body) => print_full(&body, to_stderr),
            Err(e) => println_prompt_out(to_stderr, &format!("[{}]", sanitize_terminal_text(&e))),
        }
    }
    Ok(())
}

fn install_missing_repo_deps(
    cancel: &Cancel,
    layer: &[OutdatedPkg],
    all_aur: &[OutdatedPkg],
    layer_num: usize,
    ui: Option<&Arc<UpdateUi>>,
) -> Result<(), String> {
    // Exclude any dep satisfied by an AUR package in the scheduled build set (name OR provides).
    let mut aur_tokens: HashSet<String> = HashSet::new();
    for p in all_aur {
        aur_tokens.insert(p.name.clone());
        for prov in &p.provides {
            if let Some((pn, _)) = parse_provide_entry(prov) {
                aur_tokens.insert(pn);
            }
        }
    }

    let mut dep_specs: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for p in layer {
        for list in [&p.depends, &p.make_depends, &p.check_deps] {
            for d in list {
                let Ok(parsed) = validate_dep_spec(d) else {
                    continue;
                };
                if is_soname_dep(&parsed.name) || aur_tokens.contains(&parsed.name) {
                    continue;
                }
                if seen.insert(parsed.raw.clone()) {
                    dep_specs.push(parsed.raw);
                }
            }
        }
    }
    if dep_specs.is_empty() {
        return Ok(());
    }
    let missing_specs = pacman_t_missing(cancel, &dep_specs)?;
    let mut missing_names: Vec<String> = Vec::new();
    for spec in &missing_specs {
        if let Ok(parsed) = validate_dep_spec(spec) {
            if !aur_tokens.contains(&parsed.name) {
                missing_names.push(parsed.name);
            }
        }
    }
    let missing_names = unique_strings(&missing_names);
    if missing_names.is_empty() {
        return Ok(());
    }

    let dep_id = if layer_num == 0 {
        "aur-deps-all".to_string()
    } else {
        format!("aur-deps-L{}", layer_num)
    };
    let dep_label = if layer_num == 0 {
        format!("repo deps ({})", missing_names.len())
    } else {
        format!("repo deps L{} ({})", layer_num, missing_names.len())
    };
    let banner = format!(
        "[AUR] Installing {} missing official-repo dependency(ies): {}",
        missing_names.len(),
        missing_names.join(" ")
    );
    if let Some(u) = ui {
        u.add_node(
            &dep_id,
            "[aur:dep]",
            &dep_label,
            Accent::Cyan,
            NodeStatus::Running,
        );
        u.start_node(&dep_id, &missing_names.join(", "));
        u.suspend(&banner);
    } else {
        println!(
            "==> [AUR] Installing {} missing official-repo dependency(ies): {}",
            missing_names.len(),
            missing_names.join(" ")
        );
    }
    let explicit_before = match list_explicit_pkg_names(cancel) {
        Ok(v) => v,
        Err(e) => {
            if cancel.is_cancelled() {
                return Err(finish_canceled_node(ui, &dep_id));
            }
            if let Some(u) = ui {
                u.resume();
            }
            return Err(e);
        }
    };
    if cancel.is_cancelled() {
        return Err(finish_canceled_node(ui, &dep_id));
    }
    let mut dep_cmd = Command::new("sudo");
    dep_cmd
        .arg("pacman")
        .arg("-S")
        .arg("--asdeps")
        .arg("--needed")
        .arg("--")
        .args(&missing_names)
        .stdin(Stdio::inherit())
        .stdout(if ui_is_ndjson(ui) {
            stderr_stdio()
        } else {
            Stdio::inherit()
        })
        .stderr(Stdio::inherit());
    let status_res = dep_cmd.status();
    let mut restore_err: Option<String> = None;
    if matches!(&status_res, Ok(st) if st.success()) {
        // Restore `--asexplicit` for any official dep that was ALREADY explicitly installed
        // (upgrading a versioned explicit dep via `pacman -S --asdeps` would otherwise demote it!).
        let to_restore: Vec<String> = missing_names
            .iter()
            .filter(|n| explicit_before.contains(*n))
            .cloned()
            .collect();
        if !to_restore.is_empty() {
            if cancel.is_cancelled() {
                return Err(finish_canceled_node(ui, &dep_id));
            }
            match Command::new("sudo")
                .arg("pacman")
                .arg("-D")
                .arg("--asexplicit")
                .arg("--quiet")
                .arg("--")
                .args(&to_restore)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
            {
                Ok(o) if o.status.success() => {}
                Ok(o) => {
                    restore_err = Some(format!(
                        "pacman -D --asexplicit failed: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ));
                }
                Err(e) => {
                    restore_err = Some(format!("pacman -D --asexplicit failed: {}", e));
                }
            }
        }
    }
    if let Some(u) = ui {
        u.resume();
    }
    let status = status_res.map_err(|e| {
        if let Some(u) = ui {
            u.finish_node(&dep_id, NodeStatus::Failed, &e.to_string());
        }
        e.to_string()
    })?;
    if !status.success() {
        let msg = exit_status_message(status);
        if let Some(u) = ui {
            u.finish_node(&dep_id, NodeStatus::Warn, &msg);
        }
        return Err(msg);
    }
    if let Some(msg) = restore_err {
        if let Some(u) = ui {
            u.finish_node(&dep_id, NodeStatus::Warn, &msg);
        }
        return Err(msg);
    }
    // Re-verify versioned specs with `pacman -T` after installing base names.
    let still_missing = pacman_t_missing(cancel, &dep_specs)?;
    if !still_missing.is_empty() {
        let msg = format!(
            "official repo deps still unsatisfied after pacman -S: {}",
            still_missing.join(", ")
        );
        if let Some(u) = ui {
            u.finish_node(&dep_id, NodeStatus::Warn, &msg);
        }
        return Err(msg);
    }
    if let Some(u) = ui {
        u.finish_node(
            &dep_id,
            NodeStatus::Done,
            &format!("{} dep(s) installed", missing_names.len()),
        );
    }
    Ok(())
}

fn has_matching_built_candidates(clean_dest: &str, wanted: &HashSet<String>) -> bool {
    let rd = match fs::read_dir(clean_dest) {
        Ok(r) => r,
        Err(_) => return false,
    };
    for entry in rd.flatten() {
        let base = entry.file_name().to_string_lossy().into_owned();
        if !base.contains(".pkg.tar") {
            continue;
        }
        let pkg_name = parse_pkg_name_from_filename(&base);
        if pkg_name.is_empty() || pkg_name.ends_with("-debug") {
            continue;
        }
        if !wanted.is_empty() && !wanted.contains(&pkg_name) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
            if meta.file_type().is_file() && meta.len() > 0 {
                return true;
            }
        }
    }
    false
}

fn built_dir_snapshot(clean_dest: &str) -> HashSet<(String, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let mut out = HashSet::new();
    let rd = match fs::read_dir(clean_dest) {
        Ok(r) => r,
        Err(_) => return out,
    };
    for entry in rd.flatten() {
        let base = entry.file_name().to_string_lossy().into_owned();
        if !base.contains(".pkg.tar") {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
            if meta.file_type().is_file() {
                out.insert((base, meta.len(), meta.mtime(), meta.mtime_nsec()));
            }
        }
    }
    out
}

fn scan_new_built_packages(
    clean_dest: &str,
    wanted: &HashSet<String>,
    before: &HashSet<(String, u64, i64, i64)>,
) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut files = Vec::new();
    let rd = match fs::read_dir(clean_dest) {
        Ok(r) => r,
        Err(_) => return files,
    };
    for entry in rd.flatten() {
        let base = entry.file_name().to_string_lossy().into_owned();
        if !base.contains(".pkg.tar") {
            continue;
        }
        let pkg_name = parse_pkg_name_from_filename(&base);
        if pkg_name.is_empty() || pkg_name.ends_with("-debug") {
            continue;
        }
        if !wanted.is_empty() && !wanted.contains(&pkg_name) {
            continue;
        }
        let meta = match fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.file_type().is_file() || meta.len() == 0 {
            continue;
        }
        let key = (base, meta.len(), meta.mtime(), meta.mtime_nsec());
        if before.contains(&key) {
            continue;
        }
        let p = clean_path(&entry.path().to_string_lossy());
        if p.is_empty() || path_dir(&p) != clean_dest {
            continue;
        }
        files.push(p);
    }
    files.sort();
    files.dedup();
    files
}

fn filter_unmodified_preexisting(
    files: Vec<String>,
    before: &HashSet<(String, u64, i64, i64)>,
) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    for p in files {
        let meta = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.file_type().is_file() || meta.len() == 0 {
            continue;
        }
        let key = (path_base(&p), meta.len(), meta.mtime(), meta.mtime_nsec());
        if before.contains(&key) {
            continue;
        }
        out.push(p);
    }
    out.sort();
    out.dedup();
    out
}

#[derive(Clone, Debug)]
enum VerifyOutcome {
    Ok { fetch_ms: u64 },
    Failed { err: String, fetch_ms: u64 },
}

struct GateState {
    active: usize,
    pending_foreground: usize,
}

struct MakepkgGate {
    limit: usize,
    state: Mutex<GateState>,
    cv: Condvar,
}

impl MakepkgGate {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            state: Mutex::new(GateState {
                active: 0,
                pending_foreground: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn begin_foreground(&self, count: usize) {
        let mut g = self.state.lock().unwrap();
        g.pending_foreground = count;
        self.cv.notify_all();
    }

    fn end_foreground(&self) {
        let mut g = self.state.lock().unwrap();
        g.pending_foreground = 0;
        self.cv.notify_all();
    }

    fn acquire_foreground(&self, cancel: &Cancel) -> bool {
        let mut g = self.state.lock().unwrap();
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            if g.active < self.limit {
                g.active += 1;
                g.pending_foreground = g.pending_foreground.saturating_sub(1);
                self.cv.notify_all();
                return true;
            }
            let (ng, _) = self.cv.wait_timeout(g, Duration::from_millis(25)).unwrap();
            g = ng;
        }
    }

    fn acquire_prefetch(&self, cancel: &Cancel, stop: &AtomicBool) -> bool {
        let mut g = self.state.lock().unwrap();
        loop {
            if cancel.is_cancelled() || stop.load(Ordering::SeqCst) {
                return false;
            }
            if g.active < self.limit && g.pending_foreground == 0 {
                g.active += 1;
                self.cv.notify_all();
                return true;
            }
            let (ng, _) = self.cv.wait_timeout(g, Duration::from_millis(25)).unwrap();
            g = ng;
        }
    }

    fn release(&self) {
        let mut g = self.state.lock().unwrap();
        g.active = g.active.saturating_sub(1);
        self.cv.notify_all();
    }
}

struct PrefetchPoolState {
    stopping: bool,
    pids: HashSet<libc::pid_t>,
}

struct PrefetchPool {
    stop: AtomicBool,
    state: Mutex<PrefetchPoolState>,
}

impl PrefetchPool {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            state: Mutex::new(PrefetchPoolState {
                stopping: false,
                pids: HashSet::new(),
            }),
        }
    }

    fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst) || self.state.lock().unwrap().stopping
    }

    fn spawn_child(&self, cmd: &mut Command) -> Result<Child, String> {
        let mut st = self.state.lock().unwrap();
        if st.stopping {
            return Err("verifysource prefetch stopped".to_string());
        }
        configure_process_group(cmd);
        let child = cmd.spawn().map_err(|e| e.to_string())?;
        st.pids.insert(child.id() as libc::pid_t);
        Ok(child)
    }

    fn unregister(&self, pid: libc::pid_t) {
        self.state.lock().unwrap().pids.remove(&pid);
    }

    fn request_stop(&self) {
        let initial_pids = {
            let mut st = self.state.lock().unwrap();
            st.stopping = true;
            self.stop.store(true, Ordering::SeqCst);
            st.pids.iter().copied().collect::<Vec<_>>()
        };
        for pid in &initial_pids {
            kill_process_group(*pid, libc::SIGTERM);
        }
        std::thread::sleep(Duration::from_millis(150));
        let mut all: HashSet<libc::pid_t> = initial_pids.into_iter().collect();
        {
            let st = self.state.lock().unwrap();
            all.extend(st.pids.iter().copied());
        }
        for pid in all {
            kill_process_group(pid, libc::SIGKILL);
        }
    }
}

struct BackgroundPrefetch {
    pool: Arc<PrefetchPool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl BackgroundPrefetch {
    #[allow(clippy::too_many_arguments)]
    fn start(
        cancel: Cancel,
        bases: Vec<String>,
        repo_paths: HashMap<String, String>,
        pkg_dest: String,
        workers: usize,
        gate: Arc<MakepkgGate>,
        active_workers: Arc<AtomicUsize>,
        verify_results: Arc<Mutex<HashMap<String, VerifyOutcome>>>,
        ui: Option<Arc<UpdateUi>>,
    ) -> Self {
        let pool = Arc::new(PrefetchPool::new());
        let next = Arc::new(AtomicUsize::new(0));
        let mut threads = Vec::new();
        let workers = workers.min(bases.len());
        for _ in 0..workers {
            let cancel = cancel.clone();
            let bases = bases.clone();
            let repo_paths = repo_paths.clone();
            let pkg_dest = pkg_dest.clone();
            let pool = pool.clone();
            let next = next.clone();
            let gate = gate.clone();
            let active_workers = active_workers.clone();
            let verify_results = verify_results.clone();
            let ui = ui.clone();
            threads.push(std::thread::spawn(move || loop {
                if cancel.is_cancelled() || pool.is_stopping() {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= bases.len() {
                    break;
                }
                let base = &bases[idx];
                let dir = match repo_paths.get(base) {
                    Some(d) if !d.is_empty() => d.as_str(),
                    _ => continue,
                };
                if !gate.acquire_prefetch(&cancel, &pool.stop) {
                    break;
                }
                if cancel.is_cancelled() || pool.is_stopping() {
                    gate.release();
                    break;
                }
                let nid = aur_node_id(base);
                if let Some(u) = ui.as_ref() {
                    u.set_node_accent(&nid, Accent::Amber);
                    u.update_detail(&nid, "verifysource · fetching & verifying sources...");
                }
                let act = active_workers.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(u) = ui.as_ref() {
                    u.set_active_workers(act);
                }
                let fetch_start = Instant::now();
                let res = run_verifysource(
                    &cancel,
                    dir,
                    &pkg_dest,
                    Some(&pool),
                    ui.as_ref(),
                    Some(&nid),
                );
                let fetch_ms = fetch_start.elapsed().as_millis() as u64;
                let act_after = active_workers
                    .fetch_sub(1, Ordering::SeqCst)
                    .saturating_sub(1);
                if let Some(u) = ui.as_ref() {
                    u.set_active_workers(act_after);
                }
                gate.release();
                if cancel.is_cancelled() || pool.is_stopping() {
                    break;
                }
                match res {
                    Ok(()) => {
                        if let Some(u) = ui.as_ref() {
                            u.update_detail(
                                &nid,
                                &format!("verifysource ok ({}ms) · queued for build", fetch_ms),
                            );
                        }
                        verify_results
                            .lock()
                            .unwrap()
                            .insert(base.clone(), VerifyOutcome::Ok { fetch_ms });
                    }
                    Err(e) => {
                        if let Some(u) = ui.as_ref() {
                            u.push_log(&nid, &e);
                            u.finish_node(&nid, NodeStatus::Failed, &e);
                        }
                        verify_results
                            .lock()
                            .unwrap()
                            .insert(base.clone(), VerifyOutcome::Failed { err: e, fetch_ms });
                    }
                }
            }));
        }
        Self { pool, threads }
    }

    fn stop_and_join(&mut self) {
        if self.threads.is_empty() {
            return;
        }
        self.pool.request_stop();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for BackgroundPrefetch {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

const OUTPUT_TAIL_LINES: usize = 40;
const ERROR_TAIL_CHARS: usize = 400;

fn push_bounded_tail_line(tail: &Mutex<Vec<String>>, line: &str) {
    let mut g = tail.lock().unwrap();
    if g.len() >= OUTPUT_TAIL_LINES {
        g.remove(0);
    }
    g.push(line.to_string());
}

fn spawn_stream_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    ui: Option<Arc<UpdateUi>>,
    nid: Option<String>,
    tail: Arc<Mutex<Vec<String>>>,
    update_phase: bool,
    done: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if let Some(s) = pipe {
            let mut reader = BufReader::new(s);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim_end();
                if !trimmed.is_empty() {
                    if let (Some(u), Some(n)) = (ui.as_ref(), nid.as_deref()) {
                        u.push_log(n, trimmed);
                        if update_phase {
                            if let Some(phase) = parse_makepkg_phase(trimmed) {
                                u.update_detail(n, phase);
                            }
                        }
                    }
                    push_bounded_tail_line(&tail, trimmed);
                }
                line.clear();
            }
        }
        done.store(true, Ordering::SeqCst);
    })
}

fn stream_drains_done(out_done: &AtomicBool, err_done: &AtomicBool) -> bool {
    out_done.load(Ordering::SeqCst) && err_done.load(Ordering::SeqCst)
}

fn join_finished_streams(
    out_thread: &mut Option<std::thread::JoinHandle<()>>,
    err_thread: &mut Option<std::thread::JoinHandle<()>>,
    out_done: &AtomicBool,
    err_done: &AtomicBool,
) {
    if out_done.load(Ordering::SeqCst) {
        if let Some(h) = out_thread.take() {
            let _ = h.join();
        }
    }
    if err_done.load(Ordering::SeqCst) {
        if let Some(h) = err_thread.take() {
            let _ = h.join();
        }
    }
}

fn cancel_and_drain_streams(pid: libc::pid_t, out_done: &AtomicBool, err_done: &AtomicBool) {
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + Duration::from_millis(150);
    while !stream_drains_done(out_done, err_done) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    if !stream_drains_done(out_done, err_done) {
        if pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        while !stream_drains_done(out_done, err_done) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

fn wait_stream_drains(
    cancel: &Cancel,
    pid: libc::pid_t,
    out_thread: &mut Option<std::thread::JoinHandle<()>>,
    err_thread: &mut Option<std::thread::JoinHandle<()>>,
    out_done: &Arc<AtomicBool>,
    err_done: &Arc<AtomicBool>,
) -> Result<(), String> {
    loop {
        if cancel.is_cancelled() {
            cancel_and_drain_streams(pid, out_done.as_ref(), err_done.as_ref());
            join_finished_streams(out_thread, err_thread, out_done.as_ref(), err_done.as_ref());
            return Err("context canceled".to_string());
        }
        if stream_drains_done(out_done.as_ref(), err_done.as_ref()) {
            join_finished_streams(out_thread, err_thread, out_done.as_ref(), err_done.as_ref());
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn stream_child_to_tail(
    cancel: &Cancel,
    mut child: Child,
    ui: Option<&Arc<UpdateUi>>,
    nid: Option<&str>,
    update_phase: bool,
) -> Result<(ExitStatus, String), String> {
    let tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let out_done = Arc::new(AtomicBool::new(false));
    let err_done = Arc::new(AtomicBool::new(false));
    let mut out_thread = Some(spawn_stream_reader(
        child.stdout.take(),
        ui.cloned(),
        nid.map(str::to_string),
        tail.clone(),
        update_phase,
        out_done.clone(),
    ));
    let mut err_thread = Some(spawn_stream_reader(
        child.stderr.take(),
        ui.cloned(),
        nid.map(str::to_string),
        tail.clone(),
        update_phase,
        err_done.clone(),
    ));
    let pid = child.id() as libc::pid_t;
    let wait_res = wait_child_cancelable(cancel, &mut child, true);
    match wait_res {
        Ok(status) => {
            wait_stream_drains(
                cancel,
                pid,
                &mut out_thread,
                &mut err_thread,
                &out_done,
                &err_done,
            )?;
            let joined = tail.lock().unwrap().join("\n");
            Ok((status, joined))
        }
        Err(e) => {
            cancel_and_drain_streams(pid, out_done.as_ref(), err_done.as_ref());
            join_finished_streams(
                &mut out_thread,
                &mut err_thread,
                out_done.as_ref(),
                err_done.as_ref(),
            );
            Err(e.into_message())
        }
    }
}

fn bound_error_tail(text: &str) -> String {
    let mut tail = text.trim().to_string();
    if tail.len() > ERROR_TAIL_CHARS {
        let mut cut = tail.len() - ERROR_TAIL_CHARS;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail = tail[cut..].to_string();
    }
    tail
}

fn format_process_failure(status: ExitStatus, output_text: &str) -> String {
    let pgp_hint = extract_unknown_pgp_key(output_text)
        .map(|k| format!(" (hint: import signing key with: gpg --recv-keys {})", k))
        .unwrap_or_default();
    let tail = bound_error_tail(output_text);
    let status_msg = exit_status_message(status);
    if !tail.is_empty() {
        format!("{}: {}{}", status_msg, tail, pgp_hint)
    } else {
        format!("{}{}", status_msg, pgp_hint)
    }
}

fn run_verifysource(
    cancel: &Cancel,
    dir: &str,
    pkg_dest: &str,
    pool: Option<&PrefetchPool>,
    ui: Option<&Arc<UpdateUi>>,
    nid: Option<&str>,
) -> Result<(), String> {
    let mut cmd = Command::new("makepkg");
    cmd.args(["--verifysource", "--nodeps", "--noconfirm"])
        .current_dir(dir)
        .env("SRCDEST", dir)
        .env("PKGDEST", pkg_dest)
        .env("PKGEXT", ".pkg.tar")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match pool {
        Some(pool) => pool.spawn_child(&mut cmd)?,
        None => {
            configure_process_group(&mut cmd);
            cmd.spawn().map_err(|e| e.to_string())?
        }
    };
    let pid = child.id() as libc::pid_t;
    let streamed = stream_child_to_tail(cancel, child, ui, nid, false);
    if let Some(pool) = pool {
        pool.unregister(pid);
    }
    let (status, tail) = streamed?;
    if !status.success() {
        return Err(format!(
            "verifysource failed: {}",
            format_process_failure(status, &tail)
        ));
    }
    Ok(())
}

fn aur_alpm_txn_span_id(layer: usize) -> String {
    format!("alpm:txn:L{}", layer)
}

fn aur_hook_span_id(layer: usize, idx: usize, name: &str) -> String {
    format!("hook:L{}:{}:{}", layer, idx, name)
}

fn slow_hook_indices(hooks: &[HookMetric], cap: usize) -> Vec<usize> {
    let mut slow: Vec<usize> = hooks
        .iter()
        .enumerate()
        .filter(|(_, h)| h.duration_ms >= 1000)
        .map(|(i, _)| i)
        .collect();
    if slow.len() > cap {
        slow.sort_by(|&a, &b| hooks[b].duration_ms.cmp(&hooks[a].duration_ms));
        slow.truncate(cap);
        slow.sort_unstable();
    }
    slow
}

struct LayerBuildOutput {
    files: Vec<String>,
    fails: Vec<BuildFailure>,
    metrics: Vec<AurPkgMetric>,
    built_count: usize,
    cached_count: usize,
}

#[allow(clippy::too_many_arguments)]
fn build_layer_parallel(
    cancel: &Cancel,
    to_build: &[OutdatedPkg],
    repo_paths: &HashMap<String, String>,
    wanted_by_base: &HashMap<String, HashSet<String>>,
    pkg_dest: &str,
    workers: usize,
    per_worker_jobs: i64,
    layer_num: usize,
    total_layers: usize,
    prior_built: usize,
    prior_cached: usize,
    prior_failed: usize,
    gate: &Arc<MakepkgGate>,
    shared_active: &Arc<AtomicUsize>,
    preverified: &HashMap<String, u64>,
    ui: Option<&Arc<UpdateUi>>,
) -> LayerBuildOutput {
    let next = AtomicUsize::new(0);
    let built_cnt = AtomicUsize::new(0);
    let cached_cnt = AtomicUsize::new(0);
    let failed_cnt = AtomicUsize::new(0);
    let state: Mutex<(Vec<String>, Vec<BuildFailure>, Vec<AurPkgMetric>)> =
        Mutex::new((Vec::new(), Vec::new(), Vec::new()));
    let print_lock: Mutex<()> = Mutex::new(());
    let is_tui = ui.map(|u| u.is_interactive()).unwrap_or(false);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let built_cnt = &built_cnt;
            let cached_cnt = &cached_cnt;
            let failed_cnt = &failed_cnt;
            let state = &state;
            let print_lock = &print_lock;
            scope.spawn(move || loop {
                if cancel.is_cancelled() {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= to_build.len() {
                    break;
                }
                if !gate.acquire_foreground(cancel) {
                    break;
                }
                let p = &to_build[idx];
                let dir = repo_paths.get(&p.package_base).cloned().unwrap_or_default();
                let wanted = wanted_by_base
                    .get(&p.package_base)
                    .cloned()
                    .unwrap_or_default();
                let pkg_jobs = if p.is_bin { 1 } else { per_worker_jobs };
                let nid = aur_node_id(&p.package_base);
                let act = shared_active.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(u) = ui {
                    u.set_aur_progress(
                        layer_num,
                        total_layers,
                        prior_built + built_cnt.load(Ordering::SeqCst),
                        prior_cached + cached_cnt.load(Ordering::SeqCst),
                        prior_failed + failed_cnt.load(Ordering::SeqCst),
                        act,
                    );
                }
                let fetch_ms = if let Some(ms) = preverified.get(&p.package_base).copied() {
                    ms
                } else {
                    if let Some(u) = ui {
                        u.set_node_accent(&nid, Accent::Amber);
                        u.start_node(&nid, "verifysource · fetching & verifying sources...");
                    }
                    let fetch_start = Instant::now();
                    let vres =
                        run_verifysource(cancel, dir.as_str(), pkg_dest, None, ui, Some(&nid));
                    let ms = fetch_start.elapsed().as_millis() as u64;
                    match vres {
                        Ok(()) => ms,
                        Err(e) => {
                            failed_cnt.fetch_add(1, Ordering::SeqCst);
                            let act_after = shared_active
                                .fetch_sub(1, Ordering::SeqCst)
                                .saturating_sub(1);
                            if let Some(u) = ui {
                                u.push_log(&nid, &e);
                                u.finish_node(&nid, NodeStatus::Failed, &e);
                                u.set_aur_progress(
                                    layer_num,
                                    total_layers,
                                    prior_built + built_cnt.load(Ordering::SeqCst),
                                    prior_cached + cached_cnt.load(Ordering::SeqCst),
                                    prior_failed + failed_cnt.load(Ordering::SeqCst),
                                    act_after,
                                );
                            }
                            let mut st = state.lock().unwrap();
                            st.2.push(AurPkgMetric {
                                name: p.name.clone(),
                                package_base: p.package_base.clone(),
                                old_version: p.installed_version.clone(),
                                new_version: p.aur_version.clone(),
                                layer: layer_num,
                                kind: aur_pkg_kind(p).to_string(),
                                status: "failed".to_string(),
                                duration_ms: 0,
                                fetch_ms: ms,
                                pkg_files: 0,
                                error: e.clone(),
                            });
                            st.1.push(BuildFailure {
                                name: p.name.clone(),
                                package_base: p.package_base.clone(),
                                err: e,
                            });
                            gate.release();
                            continue;
                        }
                    }
                };
                if let Some(u) = ui {
                    u.set_node_accent(&nid, Accent::Magenta);
                    u.start_node(&nid, &format!("build · makepkg -j{}...", pkg_jobs));
                }
                let pkg_start = Instant::now();
                let result = build_one(
                    cancel,
                    dir.as_str(),
                    pkg_dest,
                    &wanted,
                    p.is_vcs,
                    pkg_jobs,
                    workers == 1 && !is_tui,
                    ui.map(|u| (u, nid.as_str())),
                );
                let dur_ms = pkg_start.elapsed().as_millis() as u64;
                let act_after = shared_active
                    .fetch_sub(1, Ordering::SeqCst)
                    .saturating_sub(1);
                match result {
                    Ok((files, from_cache)) => {
                        if from_cache {
                            cached_cnt.fetch_add(1, Ordering::SeqCst);
                        } else {
                            built_cnt.fetch_add(1, Ordering::SeqCst);
                        }
                        let detail = if from_cache {
                            format!("cached in PKGDEST ({} pkg)", files.len())
                        } else {
                            format!("built {} pkg file(s)", files.len())
                        };
                        if let Some(u) = ui {
                            u.finish_node(&nid, NodeStatus::Done, &detail);
                            u.set_aur_progress(
                                layer_num,
                                total_layers,
                                prior_built + built_cnt.load(Ordering::SeqCst),
                                prior_cached + cached_cnt.load(Ordering::SeqCst),
                                prior_failed + failed_cnt.load(Ordering::SeqCst),
                                act_after,
                            );
                        }
                        if !is_tui {
                            let _g = print_lock.lock().unwrap();
                            println!("    [OK]   {} ({} pkg file(s))", p.name, files.len());
                        }
                        let mut st = state.lock().unwrap();
                        st.2.push(AurPkgMetric {
                            name: p.name.clone(),
                            package_base: p.package_base.clone(),
                            old_version: p.installed_version.clone(),
                            new_version: p.aur_version.clone(),
                            layer: layer_num,
                            kind: aur_pkg_kind(p).to_string(),
                            status: if from_cache { "cached" } else { "built" }.to_string(),
                            duration_ms: dur_ms,
                            fetch_ms,
                            pkg_files: files.len(),
                            error: String::new(),
                        });
                        st.0.extend(files);
                    }
                    Err(e) => {
                        failed_cnt.fetch_add(1, Ordering::SeqCst);
                        if let Some(u) = ui {
                            u.push_log(&nid, &e);
                            u.finish_node(&nid, NodeStatus::Failed, &e);
                            u.set_aur_progress(
                                layer_num,
                                total_layers,
                                prior_built + built_cnt.load(Ordering::SeqCst),
                                prior_cached + cached_cnt.load(Ordering::SeqCst),
                                prior_failed + failed_cnt.load(Ordering::SeqCst),
                                act_after,
                            );
                        }
                        let mut st = state.lock().unwrap();
                        st.2.push(AurPkgMetric {
                            name: p.name.clone(),
                            package_base: p.package_base.clone(),
                            old_version: p.installed_version.clone(),
                            new_version: p.aur_version.clone(),
                            layer: layer_num,
                            kind: aur_pkg_kind(p).to_string(),
                            status: "failed".to_string(),
                            duration_ms: dur_ms,
                            fetch_ms,
                            pkg_files: 0,
                            error: e.clone(),
                        });
                        st.1.push(BuildFailure {
                            name: p.name.clone(),
                            package_base: p.package_base.clone(),
                            err: e,
                        });
                    }
                }
                gate.release();
            });
        }
    });
    let (files, fails, metrics) = state.into_inner().unwrap();
    LayerBuildOutput {
        files: unique_strings(&files),
        fails,
        metrics,
        built_count: built_cnt.into_inner(),
        cached_count: cached_cnt.into_inner(),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_one(
    cancel: &Cancel,
    dir: &str,
    pkg_dest: &str,
    wanted: &HashSet<String>,
    is_vcs: bool,
    make_jobs: i64,
    stream_to_tty: bool,
    tui_hook: Option<(&Arc<UpdateUi>, &str)>,
) -> Result<(Vec<String>, bool), String> {
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    let clean_dest = clean_path(pkg_dest);
    let makeflags = format!("-j{}", make_jobs);

    if !is_vcs && has_matching_built_candidates(&clean_dest, wanted) {
        if let Ok(existing) =
            list_built_matching_packages(cancel, dir, &clean_dest, wanted, &makeflags)
        {
            if existing.len() >= wanted.len() && !existing.is_empty() {
                return Ok((existing, true));
            }
        }
    }
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }

    let before = built_dir_snapshot(&clean_dest);
    let mut cmd = Command::new("makepkg");
    cmd.arg("--noconfirm")
        .current_dir(dir)
        .env("SRCDEST", dir)
        .env("PKGDEST", &clean_dest)
        .env("PKGEXT", ".pkg.tar")
        .env("MAKEFLAGS", &makeflags);

    let live_tui = tui_hook.map(|(u, _)| u.is_interactive()).unwrap_or(false);
    let (status, output_buf) = if stream_to_tty && !live_tui {
        // Keep single-worker --plain builds in the terminal's foreground process group for Ctrl-C.
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let status =
            wait_child_cancelable(cancel, &mut child, false).map_err(CommandError::into_message)?;
        (status, Vec::new())
    } else {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_process_group(&mut cmd);
        let child = cmd.spawn().map_err(|e| e.to_string())?;
        let ui_ref = tui_hook.map(|(u, _)| u);
        let nid = tui_hook.map(|(_, n)| n);
        let (status, joined) = stream_child_to_tail(cancel, child, ui_ref, nid, true)?;
        (status, joined.into_bytes())
    };

    if !status.success() && status.code() != Some(13) {
        let full_text = String::from_utf8_lossy(&output_buf);
        return Err(format_process_failure(status, &full_text));
    }

    let from_cache = status.code() == Some(13);
    let files = if status.success() {
        let scanned = scan_new_built_packages(&clean_dest, wanted, &before);
        if scanned.is_empty() || (!wanted.is_empty() && scanned.len() < wanted.len()) {
            let listed =
                list_built_matching_packages(cancel, dir, &clean_dest, wanted, &makeflags)?;
            filter_unmodified_preexisting(listed, &before)
        } else {
            scanned
        }
    } else {
        // makepkg exits 13 (E_ALREADY_BUILT) when the exact current package
        // already exists in PKGDEST; reuse that authoritative listed output.
        list_built_matching_packages(cancel, dir, &clean_dest, wanted, &makeflags)?
    };
    if files.is_empty() {
        return Err(format!(
            "makepkg succeeded but produced 0 matching packages in {}",
            clean_dest
        ));
    }
    Ok((files, from_cache))
}

fn list_built_matching_packages(
    cancel: &Cancel,
    dir: &str,
    clean_dest: &str,
    wanted: &HashSet<String>,
    makeflags: &str,
) -> Result<Vec<String>, String> {
    let mut cmd = Command::new("makepkg");
    cmd.arg("--packagelist")
        .current_dir(dir)
        .env("PKGDEST", clean_dest)
        .env("PKGEXT", ".pkg.tar")
        .env("MAKEFLAGS", makeflags);
    let output = run_command_output_cancelable(cancel, cmd).map_err(CommandError::into_message)?;
    if !output.status.success() {
        return Err(format!(
            "makepkg --packagelist: {}",
            exit_status_message(output.status)
        ));
    }
    Ok(filter_built_package_files(
        &String::from_utf8_lossy(&output.stdout),
        clean_dest,
        wanted,
    ))
}

pub fn filter_built_package_files(
    packagelist_output: &str,
    clean_dest: &str,
    wanted: &HashSet<String>,
) -> Vec<String> {
    let mut files = Vec::new();
    for line in packagelist_output.trim().split('\n') {
        let p = clean_path(line.trim());
        if p.is_empty() || path_dir(&p) != clean_dest {
            continue;
        }
        let base = path_base(&p);
        if !base.contains(".pkg.tar") {
            continue;
        }
        let pkg_name = parse_pkg_name_from_filename(&base);
        if pkg_name.is_empty() || pkg_name.ends_with("-debug") {
            continue;
        }
        if !wanted.is_empty() && !wanted.contains(&pkg_name) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_file() && meta.len() > 0 {
                files.push(p);
            }
        }
    }
    files
}

pub fn parse_pkg_name_from_filename(filename: &str) -> String {
    let idx = match filename.find(".pkg.tar") {
        Some(i) if i > 0 => i,
        _ => return String::new(),
    };
    let mut stem = &filename[..idx];
    for _ in 0..3 {
        let last = match stem.rfind('-') {
            Some(l) if l > 0 => l,
            _ => return String::new(),
        };
        stem = &stem[..last];
    }
    stem.to_string()
}

fn has_failed_dep(p: &OutdatedPkg, failed: &HashSet<String>) -> bool {
    for list in [&p.depends, &p.make_depends, &p.check_deps] {
        for d in list {
            if failed.contains(&strip_version_constraint(d)) {
                return true;
            }
        }
    }
    false
}

pub fn compare_versions(a: &str, b: &str) -> i32 {
    if a == b {
        return 0;
    }
    let (ea, va, ra) = split_evr(a);
    let (eb, vb, rb) = split_evr(b);
    let c = rpmvercmp(&ea, &eb);
    if c != 0 {
        return c;
    }
    let c = rpmvercmp(&va, &vb);
    if c != 0 {
        return c;
    }
    if let (Some(r1), Some(r2)) = (ra, rb) {
        return rpmvercmp(&r1, &r2);
    }
    0
}

fn split_evr(evr: &str) -> (String, String, Option<String>) {
    let bytes = evr.as_bytes();
    let mut s = 0usize;
    while s < bytes.len() && bytes[s].is_ascii_digit() {
        s += 1;
    }
    let (epoch, version_start) = if s < bytes.len() && bytes[s] == b':' {
        let e = if s == 0 {
            "0".to_string()
        } else {
            evr[..s].to_string()
        };
        (e, s + 1)
    } else {
        ("0".to_string(), 0usize)
    };
    let version_rel = &evr[version_start..];
    match version_rel.rfind('-') {
        Some(idx) => (
            epoch,
            version_rel[..idx].to_string(),
            Some(version_rel[idx + 1..].to_string()),
        ),
        None => (epoch, version_rel.to_string(), None),
    }
}

fn is_digit(b: u8) -> bool {
    b.is_ascii_digit()
}

fn is_alpha(b: u8) -> bool {
    b.is_ascii_alphabetic()
}

fn is_alnum(b: u8) -> bool {
    is_digit(b) || is_alpha(b)
}

// Exact port of libalpm's rpmvercmp from lib/libalpm/version.c.
fn rpmvercmp(a: &str, b: &str) -> i32 {
    if a == b {
        return 0;
    }
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (na, nb) = (ab.len(), bb.len());
    let mut one = 0usize;
    let mut two = 0usize;
    let mut ptr1 = 0usize;
    let mut ptr2 = 0usize;

    while one < na && two < nb {
        while one < na && !is_alnum(ab[one]) {
            one += 1;
        }
        while two < nb && !is_alnum(bb[two]) {
            two += 1;
        }
        if one >= na || two >= nb {
            break;
        }
        if (one - ptr1) != (two - ptr2) {
            return if (one - ptr1) < (two - ptr2) { -1 } else { 1 };
        }
        ptr1 = one;
        ptr2 = two;

        let is_num = if is_digit(ab[ptr1]) {
            while ptr1 < na && is_digit(ab[ptr1]) {
                ptr1 += 1;
            }
            while ptr2 < nb && is_digit(bb[ptr2]) {
                ptr2 += 1;
            }
            true
        } else {
            while ptr1 < na && is_alpha(ab[ptr1]) {
                ptr1 += 1;
            }
            while ptr2 < nb && is_alpha(bb[ptr2]) {
                ptr2 += 1;
            }
            false
        };

        if one == ptr1 {
            return -1;
        }
        if two == ptr2 {
            return if is_num { 1 } else { -1 };
        }

        if is_num {
            while one < ptr1 && ab[one] == b'0' {
                one += 1;
            }
            while two < ptr2 && bb[two] == b'0' {
                two += 1;
            }
            let len1 = ptr1 - one;
            let len2 = ptr2 - two;
            if len1 > len2 {
                return 1;
            }
            if len2 > len1 {
                return -1;
            }
        }

        let seg1 = &ab[one..ptr1];
        let seg2 = &bb[two..ptr2];
        if seg1 != seg2 {
            return if seg1 > seg2 { 1 } else { -1 };
        }
        one = ptr1;
        two = ptr2;
    }

    if one >= na && two >= nb {
        return 0;
    }
    let ca = if one < na { ab[one] } else { 0 };
    let cb = if two < nb { bb[two] } else { 0 };
    if (one >= na && !is_alpha(cb)) || is_alpha(ca) {
        -1
    } else {
        1
    }
}

pub fn is_bin_package(name: &str) -> bool {
    name.ends_with("-bin") || name.ends_with("-appimage")
}

pub fn is_vcs_package(name: &str) -> bool {
    for suf in ["-git", "-svn", "-hg", "-bzr", "-cvs", "-darcs"] {
        if name.ends_with(suf) {
            return true;
        }
    }
    false
}

fn strip_vcs_suffix(name: &str) -> String {
    for suf in ["-git", "-svn", "-hg", "-bzr", "-cvs", "-darcs"] {
        if let Some(stripped) = name.strip_suffix(suf) {
            return stripped.to_string();
        }
    }
    name.to_string()
}

pub fn strip_version_constraint(dep: &str) -> String {
    for (i, ch) in dep.char_indices() {
        if ch == '=' || ch == '>' || ch == '<' || ch == ':' {
            return dep[..i].to_string();
        }
    }
    dep.to_string()
}

pub fn unique_strings(input: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for s in input {
        if seen.insert(s.clone()) {
            out.push(s.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{temp_dir, TestResponse, TestServer};

    #[test]
    fn pkg_name_validation() {
        for bad in [
            "", "../.ssh", "-rf", ".hidden", "foo/bar", "a..b", "foo bar",
        ] {
            assert!(validate_pkg_name(bad).is_err(), "should reject {}", bad);
        }
        for good in ["paru-bin", "lib32-gcc-libs", "foo+bar_1.0@2"] {
            assert!(validate_pkg_name(good).is_ok(), "should accept {}", good);
        }
        let long = "a".repeat(129);
        assert!(validate_pkg_name(&long).is_err());
    }

    #[test]
    fn alpm_vercmp_cases() {
        let cases = [
            ("1:1.0-1", "2.0-1", 1),
            ("1.10-1", "1.2-1", 1),
            ("1.0-10", "1.0-2", 1),
            ("1.0a-1", "1.0-1", -1),
            ("1.0.1-1", "1.0-1", 1),
            ("2.2.1-1", "2.2.1-1", 0),
            ("1.0-1", "1.0-2", -1),
            ("1.0", "1.0-1", 0),
            ("1.0.0", "1.0", 1),
            ("01.02-3", "1.2-3", 0),
            ("1.0~rc1", "1.0", 1),
        ];
        for (a, b, want) in cases {
            assert_eq!(compare_versions(a, b), want, "cmp({}, {})", a, b);
        }
    }

    #[test]
    fn bin_alts_respects_installed_and_dedups() {
        let srv = TestServer::start(|_p, _h, _| {
            TestResponse::new(
                200,
                "application/json",
                br#"{"version":5,"type":"multiinfo","resultcount":1,"results":[{"Name":"paru-bin","PackageBase":"paru-bin","Version":"2.2.1-1","NumVotes":900}]}"#.to_vec(),
            )
        });
        let foreign =
            parse_foreign_list("foo 1.0-1\nfoo-bin 1.0-1\nparu 2.2.0-1\nparu-git 2.2.0-1\n");
        let cancel = Cancel::new();
        let alts = find_bin_alternatives(&cancel, &foreign, &srv.url).unwrap();
        assert_eq!(alts.len(), 1);
        assert_eq!(alts[0].bin_name, "paru-bin");
        assert_eq!(alts[0].installed_name, "paru");
    }

    #[test]
    fn rpc_rejects_invalid_package_names() {
        let srv = TestServer::start(|_p, _h, _| {
            TestResponse::new(
                200,
                "application/json",
                br#"{"version":5,"type":"multiinfo","resultcount":2,"results":[{"Name":"good","Version":"1"},{"Name":"../bad","Version":"2"}]}"#.to_vec(),
            )
        });
        let cancel = Cancel::new();
        let info = fetch_info(
            &cancel,
            &srv.url,
            &["good".to_string(), "../bad".to_string()],
        )
        .unwrap();
        assert!(info.contains_key("good"));
        assert!(!info.contains_key("../bad"));
    }

    #[test]
    fn layers_respect_checkdeps_and_cycles() {
        let layers = group_by_layers(&[
            OutdatedPkg {
                name: "app".to_string(),
                package_base: "app".to_string(),
                check_deps: vec!["testlib>=1.0".to_string()],
                ..Default::default()
            },
            OutdatedPkg {
                name: "testlib".to_string(),
                package_base: "testlib".to_string(),
                ..Default::default()
            },
        ]);
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0][0].name, "testlib");
        assert_eq!(layers[1][0].name, "app");

        let cyc = group_by_layers(&[
            OutdatedPkg {
                name: "a".to_string(),
                depends: vec!["b".to_string()],
                ..Default::default()
            },
            OutdatedPkg {
                name: "b".to_string(),
                depends: vec!["a".to_string()],
                ..Default::default()
            },
        ]);
        assert_eq!(cyc.len(), 1);
        assert_eq!(cyc[0].len(), 2);
    }

    #[test]
    fn split_package_filter() {
        let pkg_dest = temp_dir("split");
        let dest_str = pkg_dest.to_string_lossy().into_owned();
        for name in [
            "foo-1.0-1-x86_64.pkg.tar",
            "foo-extra-1.0-1-x86_64.pkg.tar",
            "foo-debug-1.0-1-x86_64.pkg.tar",
            "foo-debug-tools-1.0-1-x86_64.pkg.tar",
        ] {
            fs::write(pkg_dest.join(name), b"pkg").unwrap();
        }
        let list_out = [
            pkg_dest.join("foo-1.0-1-x86_64.pkg.tar"),
            pkg_dest.join("foo-extra-1.0-1-x86_64.pkg.tar"),
            pkg_dest.join("foo-debug-1.0-1-x86_64.pkg.tar"),
            pkg_dest.join("foo-debug-tools-1.0-1-x86_64.pkg.tar"),
            std::path::PathBuf::from("/tmp/outside-1.0-1-x86_64.pkg.tar"),
        ]
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
        let wanted: HashSet<String> = ["foo".to_string(), "foo-debug-tools".to_string()]
            .into_iter()
            .collect();
        let kept = filter_built_package_files(&list_out, &dest_str, &wanted);
        assert_eq!(kept.len(), 2, "kept: {:?}", kept);
    }

    #[test]
    fn sync_repos_handles_dirty_repo_and_updates() {
        if crate::util::which("git").is_none() {
            return;
        }
        let remote_root = temp_dir("git-remote");
        let bare = remote_root.join("demo.git");
        let work = remote_root.join("work");
        let cache = temp_dir("git-cache");
        let run_git = |dir: &std::path::Path, args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&remote_root, &["init", "--bare", bare.to_str().unwrap()]);
        run_git(
            &remote_root,
            &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
        );
        fs::write(work.join("PKGBUILD"), "pkgver=1.0\n").unwrap();
        run_git(&work, &["add", "PKGBUILD"]);
        run_git(&work, &["commit", "-m", "v1"]);
        run_git(&work, &["push", "origin", "HEAD"]);

        let pkgs = vec![OutdatedPkg {
            name: "demo".to_string(),
            package_base: "demo".to_string(),
            ..Default::default()
        }];
        let cancel = Cancel::new();
        let sr1 = sync_repos(
            &cancel,
            &pkgs,
            cache.to_str().unwrap(),
            remote_root.to_str().unwrap(),
            2,
        );
        assert!(sr1.errors.is_empty(), "errors: {:?}", sr1.errors);
        assert!(sr1.paths.contains_key("demo"));
        fs::write(
            sr1.paths.get("demo").unwrap().to_string() + "/PKGBUILD",
            "dirty\n",
        )
        .unwrap();
        fs::write(work.join("PKGBUILD"), "pkgver=2.0\n").unwrap();
        run_git(&work, &["commit", "-am", "v2"]);
        run_git(&work, &["push", "origin", "HEAD"]);
        let sr2 = sync_repos(
            &cancel,
            &pkgs,
            cache.to_str().unwrap(),
            remote_root.to_str().unwrap(),
            2,
        );
        assert!(sr2.errors.is_empty(), "errors: {:?}", sr2.errors);
        assert!(!sr2.prev_commits.get("demo").unwrap().is_empty());
        let got = fs::read_to_string(format!("{}/PKGBUILD", sr2.paths["demo"])).unwrap();
        assert_eq!(got.trim(), "pkgver=2.0");
    }

    #[test]
    fn arch_helpers() {
        assert!(is_bin_package("yay-bin"));
        assert!(is_bin_package("foo-appimage"));
        assert!(!is_bin_package("binary"));
        assert!(is_vcs_package("paru-git"));
        assert_eq!(strip_vcs_suffix("paru-git"), "paru");
        assert_eq!(strip_version_constraint("libfoo>=1.2"), "libfoo");
        assert_eq!(
            parse_pkg_name_from_filename("foo-debug-tools-1.0-1-x86_64.pkg.tar"),
            "foo-debug-tools"
        );
        assert_eq!(
            parse_pkg_name_from_filename("foo-1.0-1-x86_64.pkg.tar.zst"),
            "foo"
        );
    }

    #[test]
    fn rpc_http_error_and_unsafe_sync_base() {
        let srv = TestServer::start(|_p, _h, _| TestResponse::text(500, "oops"));
        let cancel = Cancel::new();
        let err = fetch_info(&cancel, &srv.url, &["x".to_string()]).unwrap_err();
        assert!(err.contains("AUR RPC returned HTTP 500"), "err={}", err);

        let cache = temp_dir("unsafe-sync");
        let pkgs = vec![OutdatedPkg {
            name: "../evil".to_string(),
            package_base: "../evil".to_string(),
            ..Default::default()
        }];
        let sr = sync_repos(
            &cancel,
            &pkgs,
            cache.to_str().unwrap(),
            "https://aur.archlinux.org",
            1,
        );
        assert!(sr.paths.is_empty());
        assert!(sr.errors.contains_key("../evil"));
    }

    #[test]
    fn vercmp_matrix_more_cases() {
        let cases = [
            ("1:1.0-1", "1:1.0-1", 0),
            ("2:1.0-1", "1:9.9-9", 1),
            ("0:1.0-1", "1.0-1", 0),
            ("1.0-2", "1.0-10", -1),
            ("1.0alpha", "1.0beta", -1),
            ("1.0.10", "1.0.2", 1),
            ("2.0", "10.0", -1),
            ("1.2.3-r1", "1.2.3", 0),
            ("1.2.3-r2", "1.2.3-r1", 1),
            ("", "", 0),
        ];
        for (a, b, want) in cases {
            assert_eq!(compare_versions(a, b), want, "cmp({}, {})", a, b);
        }
    }

    #[test]
    fn check_outdated_filters_and_classifies() {
        let srv = TestServer::start(|_p, _h, _| {
            let body = r#"{"version":5,"type":"multiinfo","resultcount":5,"results":[
                {"Name":"alpha","PackageBase":"alpha","Version":"1.0-1"},
                {"Name":"beta","PackageBase":"beta","Version":"2.1-1"},
                {"Name":"gamma-git","PackageBase":"gamma-git","Version":"2.0-1"},
                {"Name":"badver","PackageBase":"badver","Version":"-1"},
                {"Name":"dbg-debug","PackageBase":"dbg-debug","Version":"9.0-1"}
            ]}"#;
            TestResponse::new(200, "application/json", body.as_bytes().to_vec())
        });
        let foreign = parse_foreign_list(
            "alpha 1.0-1\nbeta 2.0-1\ngamma-git 1.0-1\nbadver 0.1-1\ndbg-debug 1.0-1\nunknown 1.0-1\n",
        );
        let cancel = Cancel::new();
        let (outdated, info) = check_outdated(&cancel, &foreign, &srv.url).unwrap();
        let names: Vec<&str> = outdated.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["beta", "gamma-git"]);
        assert!(outdated[1].is_vcs);
        assert!(!outdated[0].is_vcs);
        assert_eq!(info.len(), 5);
    }

    #[test]
    fn bin_alts_threshold_and_suffix_skips() {
        let srv = TestServer::start(|_p, _h, _| {
            let body = r#"{"version":5,"type":"multiinfo","resultcount":4,"results":[
                {"Name":"lowbin-bin","Version":"1","NumVotes":4},
                {"Name":"votebin-bin","Version":"2","NumVotes":5},
                {"Name":"app-appimage","Version":"3","NumVotes":99},
                {"Name":"mod-dkms-bin","Version":"4","NumVotes":99}
            ]}"#;
            TestResponse::new(200, "application/json", body.as_bytes().to_vec())
        });
        let foreign =
            parse_foreign_list("lowbin 1.0\nvotebin 1.0\napp-appimage 1.0\nmod-dkms 1.0\n");
        let cancel = Cancel::new();
        let alts = find_bin_alternatives(&cancel, &foreign, &srv.url).unwrap();
        let names: Vec<&str> = alts.iter().map(|a| a.bin_name.as_str()).collect();
        assert_eq!(names, vec!["votebin-bin"]);
    }

    #[test]
    fn split_filter_empty_wanted_and_parse_name_malformed() {
        assert_eq!(parse_pkg_name_from_filename("noext"), "");
        assert_eq!(parse_pkg_name_from_filename(".pkg.tar"), "");
        assert_eq!(parse_pkg_name_from_filename("foo.pkg.tar"), "");
        assert_eq!(parse_pkg_name_from_filename("foo-1-2"), "");
        let pkg_dest = temp_dir("split2");
        let dest = pkg_dest.to_string_lossy().into_owned();
        for name in [
            "ok-1.0-1-x86_64.pkg.tar",
            "ok-debug-1.0-1-x86_64.pkg.tar",
            "ok-extra-1.0-1-x86_64.pkg.tar",
        ] {
            fs::write(pkg_dest.join(name), b"x").unwrap();
        }
        let output = [
            pkg_dest.join("ok-1.0-1-x86_64.pkg.tar"),
            pkg_dest.join("ok-debug-1.0-1-x86_64.pkg.tar"),
            pkg_dest.join("ok-extra-1.0-1-x86_64.pkg.tar"),
            pkg_dest.join("missing-1.0-1-x86_64.pkg.tar"),
        ]
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
        let empty: HashSet<String> = HashSet::new();
        let kept = filter_built_package_files(&output, &dest, &empty);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn pkg_name_boundaries_and_version_constraints() {
        let max = "a".repeat(128);
        assert!(validate_pkg_name(&max).is_ok());
        assert!(validate_pkg_name("a-b_c.d+e@f9").is_ok());
        assert!(validate_pkg_name("Upper").is_err());
        assert!(validate_pkg_name("ä").is_err());
        assert!(validate_pkg_name(".x").is_err());
        assert!(validate_pkg_name("-x").is_err());
        assert_eq!(strip_version_constraint("a=1"), "a");
        assert_eq!(strip_version_constraint("a>=1"), "a");
        assert_eq!(strip_version_constraint("a<2"), "a");
        assert_eq!(strip_version_constraint("a:1-1"), "a");
        assert_eq!(strip_version_constraint("plain"), "plain");
        for suf in ["-git", "-svn", "-hg", "-bzr", "-cvs", "-darcs"] {
            assert!(is_vcs_package(&format!("pkg{}", suf)));
        }
        assert!(!is_vcs_package("git"));
    }

    #[test]
    fn sync_repos_missing_remote_reports_error() {
        let cache = temp_dir("sync-missing");
        let base = temp_dir("sync-missing-remote");
        let pkgs = vec![OutdatedPkg {
            name: "ghost".to_string(),
            package_base: "ghost".to_string(),
            ..Default::default()
        }];
        let cancel = Cancel::new();
        let sr = sync_repos(
            &cancel,
            &pkgs,
            cache.to_str().unwrap(),
            base.to_str().unwrap(),
            1,
        );
        assert!(sr.paths.is_empty());
        assert!(sr.errors.contains_key("ghost"));
        assert!(sr.errors["ghost"].contains("git clone"));
    }

    #[test]
    fn vercmp_libalpm_edges_and_tool_crosscheck() {
        // Cases where the earlier Go-style port disagreed with libalpm vercmp.
        let cases = [
            ("1.0:", "1..0", -1),
            ("1.0", "1.0-1:2", 0),
            ("1.0-1:2", "1.0.0", -1),
            ("1.0-r1", "1.0-", -1),
            ("1..0", "1.0+1", 1),
            ("1.0.alpha", "1.0alpha", 1),
            ("1.0alpha", "1.0_alpha", -1),
            ("1.0.alpha", "1.0alpha1", 1),
            ("1.0:", "1.2-3.1", -1),
            ("1..0", "1.01.1", 1),
            ("1.0-alpha", "1..0", -1),
            ("1.0v", "1.0+git", -1),
            ("1.0-1", "1.0", 0),
            ("1:1.0-1", "2.0-1", 1),
            ("1.10-1", "1.2-1", 1),
            ("1.0-10", "1.0-2", 1),
            ("1.0a-1", "1.0-1", -1),
            ("1.0.1-1", "1.0-1", 1),
            ("2.2.1-1", "2.2.1-1", 0),
        ];
        for (a, b, want) in cases {
            assert_eq!(compare_versions(a, b), want, "cmp({}, {})", a, b);
        }

        // Cross-check a deterministic corpus against ALPM vercmp when installed.
        if crate::util::which("vercmp").is_none() {
            return;
        }
        let versions = [
            "1.0",
            "1.0-1",
            "1.0-2",
            "1.0-10",
            "1.0.1",
            "1.0.1-1",
            "1.0a",
            "1.0a-1",
            "1.0b",
            "1.0alpha",
            "1.0beta",
            "1.0alpha1",
            "1.0.0",
            "1.0.",
            "1.0..1",
            "1..0",
            "1.0_1",
            "1.0rc1",
            "1.0~rc1",
            "1.0+1",
            "1.0:1",
            "1:1.0-1",
            "1:1.0",
            "2:0.1-1",
            "0:1.0-1",
            "01.02-3",
            "1.2-3",
            "1.2-3.1",
            "2.2.1-1",
            "2.2.10-1",
            "1.01.1",
            "1.1.01",
            "a",
            "A",
            "1a",
            "1A",
            "a1",
            "1.0-r1",
            "1.0-r2",
            "1.0-r01",
            "1.0-r",
            "1.0-",
            "1.0_alpha",
            "1.0-alpha",
            "1.0.alpha",
            "1.0+git",
            "3.0.5-1",
            "3.0.5",
            "3.0.5-1.0",
            "001",
            "1",
            "0.0",
            ":1.0",
            "1.0:",
            "1.0-1:2",
            "1.0-1-2",
        ];
        let mut mismatches = 0usize;
        let mut checked = 0usize;
        for (i, a) in versions.iter().enumerate() {
            for b in versions.iter().skip(i) {
                let out = Command::new("vercmp").args([*a, *b]).output().unwrap();
                let want: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
                let got = compare_versions(a, b);
                checked += 1;
                if got != want {
                    mismatches += 1;
                    if mismatches <= 5 {
                        eprintln!("vercmp mismatch {} vs {}: got {} want {}", a, b, got, want);
                    }
                }
            }
        }
        eprintln!(
            "vercmp cross-check: {} pairs, {} mismatches",
            checked, mismatches
        );
        assert_eq!(
            mismatches, 0,
            "{} mismatches over {} pairs",
            mismatches, checked
        );
    }

    fn make_tar_entry(name: &str, content: &[u8]) -> Vec<u8> {
        let mut h = [0u8; 512];
        let nb = name.as_bytes();
        h[..nb.len().min(100)].copy_from_slice(&nb[..nb.len().min(100)]);
        let size = format!("{:011o}\0", content.len());
        h[124..136].copy_from_slice(size.as_bytes());
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        for b in &mut h[148..156] {
            *b = b' ';
        }
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        let cks = format!("{:06o}\0 ", sum);
        h[148..156].copy_from_slice(cks.as_bytes());
        let mut out = h.to_vec();
        out.extend_from_slice(content);
        let rem = content.len() % 512;
        if rem != 0 {
            out.extend(std::iter::repeat_n(0u8, 512 - rem));
        }
        out
    }

    #[test]
    fn direct_db_foreign_scan_and_fallback_errors() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let root = temp_dir("direct-db");
        let local = root.join("local");
        let sync = root.join("sync");
        fs::create_dir_all(local.join("foo-1.0-1")).unwrap();
        fs::create_dir_all(local.join("bar-2.0-1")).unwrap();
        fs::create_dir_all(&sync).unwrap();
        fs::write(
            local.join("foo-1.0-1/desc"),
            "%NAME%\nfoo\n\n%VERSION%\n1.0-1\n\n",
        )
        .unwrap();
        fs::write(
            local.join("bar-2.0-1/desc"),
            "%NAME%\nbar\n\n%VERSION%\n2.0-1\n\n",
        )
        .unwrap();
        fs::write(local.join("ALPM_DB_VERSION"), "9\n").unwrap();

        let mut tar = Vec::new();
        tar.extend(make_tar_entry(
            "foo-1.0-1/desc",
            b"%NAME%\nfoo\n\n%VERSION%\n1.0-1\n\n",
        ));
        tar.extend(make_tar_entry("foo-1.0-1/files", b"usr/bin/foo\n"));
        tar.extend(vec![0u8; 1024]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar).unwrap();
        let compressed = gz.finish().unwrap();
        fs::write(sync.join("repo.db"), compressed).unwrap();
        fs::write(sync.join("repo.db.sig"), b"not-a-db").unwrap();

        let foreign = scan_foreign_from(local.to_str().unwrap(), sync.to_str().unwrap()).unwrap();
        assert_eq!(foreign.len(), 1);
        assert_eq!(foreign[0].name, "bar");
        assert_eq!(foreign[0].version, "2.0-1");

        fs::write(sync.join("bad.db"), b"garbage-not-a-db").unwrap();
        assert!(scan_foreign_from(local.to_str().unwrap(), sync.to_str().unwrap()).is_err());
    }

    #[test]
    fn env_overrides_for_rpc_and_git_base() {
        let saved_rpc = std::env::var_os("PACBOLT_AUR_RPC_URL");
        let saved_git = std::env::var_os("PACBOLT_AUR_GIT_BASE");
        std::env::set_var("PACBOLT_AUR_RPC_URL", "http://127.0.0.1:9/mock-rpc");
        std::env::set_var("PACBOLT_AUR_GIT_BASE", "/tmp/local-aur");
        assert_eq!(default_rpc_url(), "http://127.0.0.1:9/mock-rpc");
        assert_eq!(default_git_base_url(), "/tmp/local-aur");
        std::env::remove_var("PACBOLT_AUR_RPC_URL");
        std::env::remove_var("PACBOLT_AUR_GIT_BASE");
        assert_eq!(default_rpc_url(), RPC_URL);
        assert_eq!(default_git_base_url(), GIT_BASE_URL);
        if let Some(v) = saved_rpc {
            std::env::set_var("PACBOLT_AUR_RPC_URL", v);
        }
        if let Some(v) = saved_git {
            std::env::set_var("PACBOLT_AUR_GIT_BASE", v);
        }
    }

    #[test]
    fn built_artifact_filter_rejects_zero_byte_and_symlink() {
        let pkg_dest = temp_dir("split-zero");
        let dest = pkg_dest.to_string_lossy().into_owned();
        let good = pkg_dest.join("ok-1.0-1-x86_64.pkg.tar");
        fs::write(&good, b"x").unwrap();
        let zero = pkg_dest.join("zero-1.0-1-x86_64.pkg.tar");
        fs::write(&zero, b"").unwrap();
        let outside = temp_dir("split-outside").join("linked-1.0-1-x86_64.pkg.tar");
        fs::write(&outside, b"payload").unwrap();
        let link = pkg_dest.join("linked-1.0-1-x86_64.pkg.tar");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let output = [&good, &zero, &link]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let empty: HashSet<String> = HashSet::new();
        let kept = filter_built_package_files(&output, &dest, &empty);
        assert_eq!(kept, vec![good.to_string_lossy().into_owned()]);
    }

    #[test]
    fn direct_db_scan_bounds_and_cancel_not_fallback() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::{Read as _, Write as _};
        let root = temp_dir("db-bounds");
        let local = root.join("local");
        let sync = root.join("sync");
        fs::create_dir_all(local.join("big-1.0-1")).unwrap();
        fs::create_dir_all(&sync).unwrap();
        let big = vec![b'x'; (MAX_DESC_FILE_BYTES + 1) as usize];
        fs::write(local.join("big-1.0-1/desc"), &big).unwrap();
        assert!(scan_foreign_from(local.to_str().unwrap(), sync.to_str().unwrap()).is_err());

        fs::remove_dir_all(local.join("big-1.0-1")).unwrap();
        fs::create_dir_all(local.join("foo-1.0-1")).unwrap();
        fs::write(
            local.join("foo-1.0-1/desc"),
            "%NAME%\nfoo\n\n%VERSION%\n1.0-1\n\n",
        )
        .unwrap();
        let mut tar = Vec::new();
        tar.extend(make_tar_entry("big-1.0-1/desc", &big));
        tar.extend(vec![0u8; 1024]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar).unwrap();
        fs::write(sync.join("repo.db"), gz.finish().unwrap()).unwrap();
        let err = scan_foreign_from(local.to_str().unwrap(), sync.to_str().unwrap()).unwrap_err();
        assert!(err.contains("oversized"), "err={}", err);

        let cancel = Cancel::new();
        cancel.cancel();
        assert_eq!(list_foreign(&cancel).unwrap_err(), "context canceled");
        assert_eq!(
            scan_foreign_from_cancel(
                local.to_str().unwrap(),
                sync.to_str().unwrap(),
                Some(&cancel)
            )
            .unwrap_err(),
            "context canceled"
        );

        let mut br = BoundedReader {
            inner: &b"12345"[..],
            consumed: 0,
            limit: 4,
        };
        let mut buf = [0u8; 8];
        assert_eq!(br.read(&mut buf).unwrap(), 4);
        assert!(br.read(&mut buf).is_err());
    }

    #[test]
    fn aur_build_overhead_packagelist_scan_and_stale_rejection() {
        let dest = temp_dir("aur-overhead-dest");
        let dest_s = dest.to_str().unwrap();
        let wanted: HashSet<String> = ["foo".to_string()].into_iter().collect();
        assert!(!has_matching_built_candidates(dest_s, &wanted));

        let stale = dest.join("foo-1.0-1-x86_64.pkg.tar");
        fs::write(&stale, b"stale").unwrap();
        assert!(has_matching_built_candidates(dest_s, &wanted));
        let before = built_dir_snapshot(dest_s);
        assert!(scan_new_built_packages(dest_s, &wanted, &before).is_empty());

        let stale_path = clean_path(&stale.to_string_lossy());
        assert!(filter_unmodified_preexisting(vec![stale_path.clone()], &before).is_empty());

        let newp = dest.join("foo-2.0-1-x86_64.pkg.tar");
        fs::write(&newp, b"fresh").unwrap();
        let new_path = clean_path(&newp.to_string_lossy());
        let scanned = scan_new_built_packages(dest_s, &wanted, &before);
        assert_eq!(scanned, vec![new_path.clone()]);
        assert_eq!(
            filter_unmodified_preexisting(vec![stale_path.clone(), new_path.clone()], &before),
            vec![new_path.clone()]
        );

        let same_stale = dest.join("foo-2.0-1-x86_64.pkg.tar");
        let same_stale_path = clean_path(&same_stale.to_string_lossy());
        let before2 = built_dir_snapshot(dest_s);
        assert!(filter_unmodified_preexisting(vec![same_stale_path], &before2).is_empty());

        fs::write(dest.join("foo-3.0-1-x86_64.pkg.tar"), b"").unwrap();
        std::os::unix::fs::symlink(&newp, dest.join("foo-4.0-1-x86_64.pkg.tar")).unwrap();
        let scanned = scan_new_built_packages(dest_s, &wanted, &before);
        assert_eq!(scanned, vec![new_path]);
    }

    #[test]
    fn makepkg_phase_parsing() {
        assert_eq!(
            parse_makepkg_phase("==> Retrieving sources..."),
            Some("retrieving sources")
        );
        assert_eq!(
            parse_makepkg_phase("==> Validating source files with sha256sums..."),
            Some("validating checksums")
        );
        assert_eq!(
            parse_makepkg_phase("==> Extracting sources..."),
            Some("extracting sources")
        );
        assert_eq!(
            parse_makepkg_phase("==> Starting prepare()..."),
            Some("prepare()")
        );
        assert_eq!(
            parse_makepkg_phase("==> Starting build()..."),
            Some("build()")
        );
        assert_eq!(
            parse_makepkg_phase("==> Entering fakeroot environment..."),
            Some("fakeroot")
        );
        assert_eq!(
            parse_makepkg_phase("==> Starting package_aur-split()..."),
            Some("package()")
        );
        assert_eq!(
            parse_makepkg_phase("==> Creating package \"foo\"..."),
            Some("creating .pkg.tar")
        );
        assert_eq!(
            parse_makepkg_phase("==> Finished making: foo 1.0-1"),
            Some("finished making")
        );
        assert_eq!(parse_makepkg_phase("  -> Downloading foo.tar.gz..."), None);
    }

    #[test]
    fn dep_spec_validation_and_version_satisfaction() {
        let d = validate_dep_spec("aur-libdemo>=1:2.0-1").unwrap();
        assert_eq!(d.name, "aur-libdemo");
        assert!(dep_satisfied_by_version("1:2.0-1", &d.constraint));
        assert!(dep_satisfied_by_version("1:2.1-1", &d.constraint));
        assert!(!dep_satisfied_by_version("2.0-1", &d.constraint));

        for bad in [
            "",
            "-rf",
            "--noconfirm",
            "../etc/passwd",
            "foo/bar",
            "foo bar",
            "foo>= ",
            "foo>=",
            "foo\nbar",
        ] {
            assert!(validate_dep_spec(bad).is_err(), "should reject {:?}", bad);
        }
    }

    #[test]
    fn transitive_aur_resolution_virtual_provides_and_base_layering() {
        let srv = TestServer::start(|path, _h, _| {
            if path.contains("/rpc/v5/search/virtual-lib") {
                return TestResponse::new(
                    200,
                    "application/json",
                    br#"{"version":5,"type":"search","resultcount":1,"results":[{"Name":"real-lib","PackageBase":"real-lib","Version":"2.0-1","NumVotes":50}]}"#.to_vec(),
                );
            }
            let mut results = Vec::new();
            if path.contains("aur-dep-a") {
                results.push(r#"{"Name":"aur-dep-a","PackageBase":"aur-dep-a","Version":"1.0-1","NumVotes":20,"Depends":["virtual-lib>=2.0","official-pkg"],"MakeDepends":[],"CheckDepends":[],"Provides":[]}"#);
            }
            if path.contains("real-lib") {
                results.push(r#"{"Name":"real-lib","PackageBase":"real-lib","Version":"2.0-1","NumVotes":50,"Depends":[],"MakeDepends":[],"CheckDepends":[],"Provides":["virtual-lib=2.0"]}"#);
            }
            let body = format!(
                r#"{{"version":5,"type":"multiinfo","resultcount":{},"results":[{}]}}"#,
                results.len(),
                results.join(",")
            );
            TestResponse::new(200, "application/json", body.into_bytes())
        });

        let initial = vec![OutdatedPkg {
            name: "top-app".to_string(),
            installed_version: "1.0-1".to_string(),
            aur_version: "2.0-1".to_string(),
            package_base: "top-app".to_string(),
            depends: vec!["aur-dep-a>=1.0".to_string()],
            ..Default::default()
        }];
        let mut repos = KnownRepos::default();
        repos.names.insert("official-pkg".to_string());
        let cancel = Cancel::new();
        let rpc_url = format!("{}/rpc/v5/info", srv.url);

        let resolved =
            resolve_transitive_with_checker(&cancel, &initial, &rpc_url, None, &repos, |specs| {
                Ok(specs.to_vec())
            })
            .unwrap();
        assert_eq!(resolved.len(), 3);
        let top = resolved.iter().find(|p| p.name == "top-app").unwrap();
        let dep_a = resolved.iter().find(|p| p.name == "aur-dep-a").unwrap();
        let real_lib = resolved.iter().find(|p| p.name == "real-lib").unwrap();
        assert!(!top.is_dep);
        assert!(dep_a.is_dep);
        assert!(real_lib.is_dep);
        assert_eq!(dep_a.required_by, vec!["top-app"]);
        assert_eq!(real_lib.required_by, vec!["aur-dep-a"]);

        // Layering must place real-lib (L1) -> aur-dep-a (L2) -> top-app (L3) via virtual provides!
        let layers = group_by_layers(&resolved);
        assert_eq!(layers.len(), 3);
        assert_eq!(layers[0][0].name, "real-lib");
        assert_eq!(layers[1][0].name, "aur-dep-a");
        assert_eq!(layers[2][0].name, "top-app");
    }

    #[test]
    fn group_by_layers_collapses_split_base_siblings_together() {
        let pkgs = vec![
            OutdatedPkg {
                name: "split-core".to_string(),
                package_base: "split-base".to_string(),
                ..Default::default()
            },
            OutdatedPkg {
                name: "split-extra".to_string(),
                package_base: "split-base".to_string(),
                depends: vec!["split-core".to_string(), "dep-first".to_string()],
                ..Default::default()
            },
            OutdatedPkg {
                name: "dep-first".to_string(),
                package_base: "dep-first".to_string(),
                ..Default::default()
            },
        ];
        let layers = group_by_layers(&pkgs);
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0].len(), 1);
        assert_eq!(layers[0][0].name, "dep-first");
        assert_eq!(layers[1].len(), 2);
        assert_eq!(layers[1][0].name, "split-core");
        assert_eq!(layers[1][1].name, "split-extra");
    }

    #[test]
    fn split_base_failure_propagation_unresolved_dep_and_review_symlink_refusal() {
        let pkgs = vec![
            OutdatedPkg {
                name: "foo-core".to_string(),
                package_base: "foo".to_string(),
                provides: vec!["foo-abi=1.0".to_string()],
                ..Default::default()
            },
            OutdatedPkg {
                name: "foo-gui".to_string(),
                package_base: "foo".to_string(),
                ..Default::default()
            },
            OutdatedPkg {
                name: "dependent".to_string(),
                package_base: "dependent".to_string(),
                depends: vec!["foo-gui".to_string()],
                ..Default::default()
            },
            OutdatedPkg {
                name: "abi-user".to_string(),
                package_base: "abi-user".to_string(),
                depends: vec!["foo-abi>=1.0".to_string()],
                ..Default::default()
            },
        ];
        let mut failed = HashSet::new();
        mark_base_failed_tokens("foo", &pkgs, &mut failed);
        assert!(has_failed_dep(&pkgs[2], &failed));
        assert!(has_failed_dep(&pkgs[3], &failed));

        // Unresolved transitive dependency must fail closed (never silently continue).
        let srv = TestServer::start(|_p, _h, _| {
            TestResponse::new(
                200,
                "application/json",
                br#"{"version":5,"type":"multiinfo","resultcount":0,"results":[]}"#.to_vec(),
            )
        });
        let cancel = Cancel::new();
        let rpc_url = format!("{}/rpc/v5/info", srv.url);
        let init = vec![OutdatedPkg {
            name: "app".to_string(),
            package_base: "app".to_string(),
            depends: vec!["nonexistent-aur-dep>=1.0".to_string()],
            ..Default::default()
        }];
        let err = resolve_transitive_with_checker(
            &cancel,
            &init,
            &rpc_url,
            None,
            &KnownRepos::default(),
            |specs| Ok(specs.to_vec()),
        )
        .unwrap_err();
        assert!(err.contains("unresolved dependency"), "err={}", err);

        // Symlink in AUR repo must be refused by bounded review reader.
        let dir = temp_dir("review-symlink");
        let target = dir.join("secret.txt");
        fs::write(&target, b"secret").unwrap();
        let link = dir.join("PKGBUILD");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_bounded_regular_file(link.to_str().unwrap()).is_err());
        assert_eq!(
            read_bounded_regular_file(target.to_str().unwrap()).unwrap(),
            "secret"
        );
    }

    static FAKE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvRestore {
        old_path: Option<std::ffi::OsString>,
        old_log: Option<std::ffi::OsString>,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.old_path {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
            match &self.old_log {
                Some(v) => std::env::set_var("FAKE_MAKEPKG_LOG", v),
                None => std::env::remove_var("FAKE_MAKEPKG_LOG"),
            }
        }
    }

    fn write_exec_file(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn verifysource_failure_skips_dependents_and_does_not_retry_build() {
        let _lock = FAKE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let bin = temp_dir("fake-makepkg-bin");
        let log_root = temp_dir("fake-makepkg-log");
        let log_path = log_root.join("calls.log");
        let log_str = log_path.to_string_lossy().into_owned();
        let script = format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"${{PWD##*/}}\" \"$*\" >> \"{}\"\nif [ \"$1\" = \"--verifysource\" ]; then\n  echo \"==> Retrieving sources...\" >&2\n  echo \"error: unknown public key DEADBEEFDEADBEEFDEADBEEFDEADBEEFDEADBEEF\" >&2\n  exit 1\nfi\nexit 0\n",
            log_str
        );
        write_exec_file(&bin.join("makepkg"), &script);
        write_exec_file(&bin.join("sudo"), "#!/bin/sh\nexit 0\n");
        let old_path = std::env::var_os("PATH");
        let old_log = std::env::var_os("FAKE_MAKEPKG_LOG");
        let new_path = match &old_path {
            Some(p) => format!("{}:{}", bin.display(), p.to_string_lossy()),
            None => bin.display().to_string(),
        };
        std::env::set_var("PATH", new_path);
        std::env::set_var("FAKE_MAKEPKG_LOG", &log_str);
        let _guard = EnvRestore { old_path, old_log };

        let cache = temp_dir("aur-verify-cache");
        let pkg_dest = temp_dir("aur-verify-pkgdest");
        let fail_dir = temp_dir("repo-failbase");
        fs::write(fail_dir.join("PKGBUILD"), "pkgname=failbase\n").unwrap();
        let dep_dir = temp_dir("repo-dependentbase");
        fs::write(dep_dir.join("PKGBUILD"), "pkgname=dependentbase\n").unwrap();
        let mut pre = SyncResult::default();
        pre.paths.insert(
            "failbase".to_string(),
            fail_dir.to_string_lossy().into_owned(),
        );
        pre.paths.insert(
            "dependentbase".to_string(),
            dep_dir.to_string_lossy().into_owned(),
        );
        let cancel = Cancel::new();
        let opts = BuildOptions {
            cache_dir: cache.to_string_lossy().into_owned(),
            pkg_dest: pkg_dest.to_string_lossy().into_owned(),
            concurrency: 1,
            no_install: true,
            no_confirm_aur: true,
            has_prechecked: true,
            prechecked_outdated: vec![
                OutdatedPkg {
                    name: "failbase".to_string(),
                    package_base: "failbase".to_string(),
                    installed_version: "1.0-1".to_string(),
                    aur_version: "2.0-1".to_string(),
                    ..Default::default()
                },
                OutdatedPkg {
                    name: "dependentbase".to_string(),
                    package_base: "dependentbase".to_string(),
                    installed_version: "1.0-1".to_string(),
                    aur_version: "2.0-1".to_string(),
                    depends: vec!["failbase".to_string()],
                    ..Default::default()
                },
            ],
            pre_synced: Some(pre),
            ..Default::default()
        };
        let res = run(&cancel, opts).unwrap();
        let fail_metric = res
            .pkg_metrics
            .iter()
            .find(|m| m.package_base == "failbase")
            .expect("missing failbase metric");
        assert_eq!(fail_metric.status, "failed");
        assert!(
            fail_metric.error.contains("verifysource failed"),
            "err={}",
            fail_metric.error
        );
        assert!(
            fail_metric.error.contains("exit status 1"),
            "err={}",
            fail_metric.error
        );
        assert!(
            fail_metric.error.contains("gpg --recv-keys"),
            "err={}",
            fail_metric.error
        );
        let dep_metric = res
            .pkg_metrics
            .iter()
            .find(|m| m.package_base == "dependentbase")
            .expect("missing dependentbase metric");
        assert_eq!(dep_metric.status, "failed");
        assert!(
            dep_metric
                .error
                .contains("skipped due to failed AUR dependency"),
            "err={}",
            dep_metric.error
        );
        assert!(res.failed.iter().any(|f| f.package_base == "failbase"));
        assert!(res.failed.iter().any(|f| f.package_base == "dependentbase"));
        let calls = fs::read_to_string(&log_path).unwrap_or_default();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "verifysource failure must not retry build or touch dependents: {:?}",
            lines
        );
        assert!(lines[0].contains("failbase"), "{:?}", lines);
        assert!(
            lines[0].contains("--verifysource --nodeps --noconfirm"),
            "{:?}",
            lines
        );
    }

    #[test]
    fn has_prechecked_skips_duplicate_resolution_and_preserves_aur_check_detail() {
        let cache = temp_dir("prechecked-cache");
        let pkg_dest = temp_dir("prechecked-pkgdest");
        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "prechecked-test");
        ui.add_node(
            "aur-check",
            "[aur:rpc]",
            "AUR RPC v5 + clone",
            Accent::Amber,
            NodeStatus::Running,
        );
        ui.finish_node("aur-check", NodeStatus::Done, "7 foreign · 2 outdated");
        let mut pre = SyncResult::default();
        pre.errors
            .insert("app".to_string(), "sync boom".to_string());
        let opts = BuildOptions {
            cache_dir: cache.to_string_lossy().into_owned(),
            pkg_dest: pkg_dest.to_string_lossy().into_owned(),
            concurrency: 1,
            no_install: true,
            no_confirm_aur: true,
            has_prechecked: true,
            rpc_url: "http://127.0.0.1:9/rpc".to_string(),
            prechecked_outdated: vec![OutdatedPkg {
                name: "app".to_string(),
                package_base: "app".to_string(),
                installed_version: "1.0-1".to_string(),
                aur_version: "2.0-1".to_string(),
                depends: vec!["nonexistent-aur-dep>=1.0".to_string()],
                ..Default::default()
            }],
            pre_synced: Some(pre),
            ui: Some(ui.clone()),
            ..Default::default()
        };
        let res = run(&cancel, opts).unwrap();
        assert_eq!(res.failed.len(), 1);
        let spans = ui.snapshot_spans();
        let check = spans.iter().find(|s| s.id == "aur-check").unwrap();
        assert_eq!(check.detail, "7 foreign · 2 outdated");
        assert_eq!(check.status, "done");
    }

    #[test]
    fn pre_synced_transitive_branch_replaces_intermediate_detail() {
        if crate::util::which("git").is_none() {
            return;
        }
        let cache = temp_dir("presync-cache");
        let pkg_dest = temp_dir("presync-pkgdest");
        let git_base = temp_dir("presync-git-base-empty");
        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "presync-test");
        ui.add_node(
            "aur-check",
            "[aur:rpc]",
            "AUR RPC v5 + clone",
            Accent::Amber,
            NodeStatus::Running,
        );
        ui.finish_node("aur-check", NodeStatus::Done, "1 foreign · 1 outdated");
        let opts = BuildOptions {
            cache_dir: cache.to_string_lossy().into_owned(),
            pkg_dest: pkg_dest.to_string_lossy().into_owned(),
            concurrency: 1,
            no_install: true,
            no_confirm_aur: true,
            has_prechecked: true,
            git_base_url: git_base.to_string_lossy().into_owned(),
            prechecked_outdated: vec![OutdatedPkg {
                name: "app".to_string(),
                package_base: "app".to_string(),
                installed_version: "1.0-1".to_string(),
                aur_version: "2.0-1".to_string(),
                ..Default::default()
            }],
            pre_synced: Some(SyncResult::default()),
            ui: Some(ui.clone()),
            ..Default::default()
        };
        let res = run(&cancel, opts).unwrap();
        assert!(res.failed.iter().any(|f| f.package_base == "app"));
        let spans = ui.snapshot_spans();
        let check = spans.iter().find(|s| s.id == "aur-check").unwrap();
        assert_eq!(check.status, "warn");
        assert!(
            check.detail.contains("0 cloned · 1 err"),
            "detail={}",
            check.detail
        );
        assert!(
            !check.detail.contains("cloning "),
            "detail={}",
            check.detail
        );
    }

    #[test]
    fn aur_review_span_fails_on_error_and_is_registered_before_packages() {
        let cache = temp_dir("review-span-cache");
        let pkg_dest = temp_dir("review-span-pkgdest");
        let repo_dir = temp_dir("review-span-repo");
        fs::write(repo_dir.join("PKGBUILD"), "pkgname=app\n").unwrap();
        let mut pre = SyncResult::default();
        pre.paths
            .insert("app".to_string(), repo_dir.to_string_lossy().into_owned());
        let cancel = Cancel::new();
        cancel.cancel();
        let ui = UpdateUi::start_titled(&cancel, false, "review-span-test");
        ui.add_node(
            "aur-check",
            "[aur:rpc]",
            "AUR RPC v5 + clone",
            Accent::Amber,
            NodeStatus::Running,
        );
        ui.finish_node("aur-check", NodeStatus::Done, "1 foreign · 1 outdated");
        let opts = BuildOptions {
            cache_dir: cache.to_string_lossy().into_owned(),
            pkg_dest: pkg_dest.to_string_lossy().into_owned(),
            concurrency: 1,
            no_install: true,
            no_confirm_aur: false,
            has_prechecked: true,
            prechecked_outdated: vec![OutdatedPkg {
                name: "app".to_string(),
                package_base: "app".to_string(),
                installed_version: "1.0-1".to_string(),
                aur_version: "2.0-1".to_string(),
                ..Default::default()
            }],
            pre_synced: Some(pre),
            ui: Some(ui.clone()),
            ..Default::default()
        };
        let err = run(&cancel, opts).unwrap_err();
        assert!(err.contains("context canceled"), "err={}", err);
        ui.finish_node("aur-pkg:app", NodeStatus::Done, "queued");
        let spans = ui.snapshot_spans();
        let rev_idx = spans
            .iter()
            .position(|s| s.id == "aur-review")
            .expect("missing aur-review span");
        let pkg_idx = spans
            .iter()
            .position(|s| s.id == "aur-pkg:app")
            .expect("missing aur-pkg span");
        assert!(
            rev_idx < pkg_idx,
            "aur-review must be registered before package nodes"
        );
        let rev = &spans[rev_idx];
        assert_eq!(rev.tag, "[aur:rev]");
        assert_eq!(rev.status, "failed");
        assert!(
            rev.detail.contains("context canceled"),
            "detail={}",
            rev.detail
        );
    }

    #[test]
    fn pacman_u_hook_ids_are_namespaced_and_parented() {
        assert_eq!(aur_alpm_txn_span_id(1), "alpm:txn:L1");
        assert_eq!(
            aur_hook_span_id(2, 3, "90-foo.hook"),
            "hook:L2:3:90-foo.hook"
        );
        assert_ne!(aur_hook_span_id(1, 0, "x"), "hook:0:x");

        let hooks: Vec<HookMetric> = (0..12)
            .map(|i| HookMetric {
                name: format!("h{}", i),
                phase: "post".to_string(),
                duration_ms: 1000 + i * 100,
                start_offset_ms: 0,
                source: "aur-L1".to_string(),
            })
            .collect();
        let idxs = slow_hook_indices(&hooks, 8);
        assert_eq!(idxs.len(), 8);
        let names: Vec<&str> = idxs.iter().map(|&i| hooks[i].name.as_str()).collect();
        assert_eq!(
            names,
            vec!["h4", "h5", "h6", "h7", "h8", "h9", "h10", "h11"]
        );

        let cancel = Cancel::new();
        let ui = UpdateUi::start_titled(&cancel, false, "hook-ids-test");
        ui.add_node(
            "aur-install-L1",
            "[aur:U]",
            "pacman -U L1",
            Accent::Orange,
            NodeStatus::Running,
        );
        ui.add_child_span_after(
            "aur-install-L1",
            &aur_alpm_txn_span_id(1),
            "[alpm]",
            "ALPM unpack L1",
            Accent::Orange,
            NodeStatus::Done,
            100,
            200,
            "2 pkg(s)",
        );
        ui.add_child_span_after(
            "aur-install-L1",
            &aur_hook_span_id(1, 0, "foo.hook"),
            "[hook]",
            "foo.hook",
            Accent::Amber,
            NodeStatus::Done,
            210,
            300,
            "post hook",
        );
        let spans = ui.snapshot_spans();
        let txn = spans
            .iter()
            .find(|s| s.id == "alpm:txn:L1")
            .expect("missing txn span");
        assert_eq!(txn.parent_id.as_deref(), Some("aur-install-L1"));
        let hook = spans
            .iter()
            .find(|s| s.id == "hook:L1:0:foo.hook")
            .expect("missing hook span");
        assert_eq!(hook.parent_id.as_deref(), Some("aur-install-L1"));
        let ids: Vec<&str> = spans.iter().map(|s| s.id.as_str()).collect();
        let anchor = ids.iter().position(|&id| id == "aur-install-L1").unwrap();
        let txn_idx = ids.iter().position(|&id| id == "alpm:txn:L1").unwrap();
        let hook_idx = ids
            .iter()
            .position(|&id| id == "hook:L1:0:foo.hook")
            .unwrap();
        assert!(txn_idx > anchor && hook_idx > anchor);
    }
}
