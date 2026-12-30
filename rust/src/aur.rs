use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::read::MultiGzDecoder;
use serde::Deserialize;

use crate::metrics::AurPkgMetric;
use crate::net::{read_limited, status_line, status_u16, HttpClient, RequestOptions};
use crate::tui::{Accent, NodeStatus, UpdateUi};
use crate::util::{
    clean_path, euid, exit_status_message, go_query_escape, join_paths, num_cpus, path_base,
    path_dir, user_cache_dir, Cancel,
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
    pub is_vcs: bool,
    pub is_bin: bool,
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
    pub rpc_url: String,
    pub git_base_url: String,
    pub prechecked_outdated: Vec<OutdatedPkg>,
    pub has_prechecked: bool,
    pub pre_synced: Option<SyncResult>,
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
    pub elapsed_ns: i64,
}

#[derive(Clone, Debug, Default)]
pub struct BuildFailure {
    pub name: String,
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

fn parse_name_from_desc_bytes(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.split('\n');
    while let Some(line) = lines.next() {
        if line.trim_end_matches('\r') == "%NAME%" {
            if let Some(v) = lines.next() {
                let n = v.trim();
                if !n.is_empty() {
                    return Some(n.to_string());
                }
            }
        }
    }
    None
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

fn scan_sync_db_tar<R: Read>(
    reader: R,
    cancel: Option<&Cancel>,
) -> Result<HashSet<String>, String> {
    let mut reader = BoundedReader {
        inner: reader,
        consumed: 0,
        limit: MAX_SYNC_DB_UNCOMPRESSED_BYTES,
    };
    let mut names: HashSet<String> = HashSet::new();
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
            if let Some(name) = parse_name_from_desc_bytes(&buf) {
                names.insert(name);
            }
            skip_tar_bytes(&mut reader, padded - size)?;
        } else {
            skip_tar_bytes(&mut reader, padded)?;
        }
    }
    Ok(names)
}

fn scan_sync_db_file(path: &str, cancel: Option<&Cancel>) -> Result<HashSet<String>, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("open {}: {}", path, e))?;
    let mut magic = [0u8; 2];
    let n = read_exact_or_eof(&mut f, &mut magic)?;
    if n < 2 {
        return Err("short sync db".to_string());
    }
    if magic == [0x1f, 0x8b] {
        let f = fs::File::open(path).map_err(|e| format!("open {}: {}", path, e))?;
        scan_sync_db_tar(MultiGzDecoder::new(f), cancel)
    } else {
        let f = fs::File::open(path).map_err(|e| format!("open {}: {}", path, e))?;
        scan_sync_db_tar(f, cancel)
    }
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
    let output = Command::new("pacman")
        .arg("-Qm")
        .output()
        .map_err(|e| e.to_string())?;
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

pub fn check_outdated(
    cancel: &Cancel,
    foreign: &[ForeignPkg],
    rpc_url: &str,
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
        if compare_versions(&pkg.version, &f.version) > 0 {
            let base = if pkg.package_base.is_empty() {
                f.name.clone()
            } else {
                pkg.package_base.clone()
            };
            if validate_pkg_name(&base).is_err() {
                continue;
            }
            outdated.push(OutdatedPkg {
                name: f.name.clone(),
                installed_version: f.version.clone(),
                aur_version: pkg.version.clone(),
                package_base: base,
                depends: pkg.depends.clone(),
                make_depends: pkg.make_depends.clone(),
                check_deps: pkg.check_depends.clone(),
                is_vcs: is_vcs_package(&f.name),
                is_bin: is_bin_package(&f.name),
            });
        }
    }
    outdated.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((outdated, info))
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

pub fn group_by_layers(pkgs: &[OutdatedPkg]) -> Vec<Vec<OutdatedPkg>> {
    let mut by_name: HashMap<String, OutdatedPkg> = HashMap::new();
    let mut remaining: HashSet<String> = HashSet::new();
    for p in pkgs {
        by_name.insert(p.name.clone(), p.clone());
        remaining.insert(p.name.clone());
    }
    let has_remaining_dep = |name: &str, deps: &[String], remaining: &HashSet<String>| -> bool {
        deps.iter().any(|dep| {
            let dep_name = strip_version_constraint(dep);
            dep_name != name && remaining.contains(&dep_name)
        })
    };
    let mut layers: Vec<Vec<OutdatedPkg>> = Vec::new();
    while !remaining.is_empty() {
        let mut layer: Vec<OutdatedPkg> = Vec::new();
        for name in remaining.iter() {
            if let Some(p) = by_name.get(name) {
                if !has_remaining_dep(name, &p.depends, &remaining)
                    && !has_remaining_dep(name, &p.make_depends, &remaining)
                    && !has_remaining_dep(name, &p.check_deps, &remaining)
                {
                    layer.push(p.clone());
                }
            }
        }
        if layer.is_empty() {
            for name in remaining.iter() {
                if let Some(p) = by_name.get(name) {
                    layer.push(p.clone());
                }
            }
        }
        layer.sort_by(|a, b| a.name.cmp(&b.name));
        for p in &layer {
            remaining.remove(&p.name);
        }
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

fn run_git(args: &[String]) -> Result<std::process::Output, String> {
    Command::new("git")
        .args(args)
        .output()
        .map_err(|e| e.to_string())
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
        if let Ok(out) = run_git(&rev_args) {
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
        let fetch_ok = match run_git(&fetch_args) {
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
            if let Ok(out) = run_git(&reset_args) {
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
    let out = run_git(&clone_args)?;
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

    let outdated: Vec<OutdatedPkg> = if opts.has_prechecked {
        opts.prechecked_outdated.clone()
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
        let (outdated, _info) = match check_outdated(cancel, &foreign, &opts.rpc_url) {
            Ok(v) => v,
            Err(e) => {
                if let Some(u) = ui_ref {
                    u.push_log("aur-check", &e);
                    u.finish_node("aur-check", NodeStatus::Failed, &e);
                }
                return Err(format!("check AUR updates: {}", e));
            }
        };
        if let Some(u) = ui_ref {
            u.set_aur_outdated(outdated.len());
            if outdated.is_empty() {
                u.finish_node(
                    "aur-check",
                    NodeStatus::Done,
                    &format!("{} foreign · all up to date", foreign.len()),
                );
            }
        }
        outdated
    };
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

    emit_ui(
        ui_ref,
        "aur-check",
        &format!("==> [AUR] {} outdated package(s):", outdated.len()),
    );
    for p in &outdated {
        emit_ui(
            ui_ref,
            "aur-check",
            &format!(
                "    {:<28} {:<18} -> {:<18} [{}]",
                p.name,
                p.installed_version,
                p.aur_version,
                aur_pkg_kind(p)
            ),
        );
    }

    if opts.dry_run {
        res.elapsed_ns = start.elapsed().as_nanos() as i64;
        return Ok(res);
    }

    let synced = if let Some(ref pre) = opts.pre_synced {
        pre.clone()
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
    res.cloned_repos = synced.paths.len();
    let mut err_keys: Vec<&String> = synced.errors.keys().collect();
    err_keys.sort();
    for base in err_keys {
        let err_s = synced.errors[base].clone();
        if let Some(u) = ui_ref {
            let nid = aur_node_id(base);
            u.add_node(&nid, "[aur]", base, Accent::Red, NodeStatus::Failed);
            u.push_log(&nid, &err_s);
            u.finish_node(&nid, NodeStatus::Failed, &err_s);
        }
        res.failed.push(BuildFailure {
            name: base.clone(),
            err: err_s,
        });
    }

    let layers = group_by_layers(&outdated);
    res.layers_count = layers.len();

    // Register every AUR package base in the NOM tree + Live Waterfall Gantt up front!
    if let Some(u) = ui_ref {
        u.set_aur_outdated(outdated.len());
        u.set_aur_progress(0, layers.len(), 0, 0, res.failed.len(), 0);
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
                let tag = format!("[L{}:aur]", li + 1);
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

    let approved_bases: HashSet<String> = if opts.no_confirm_aur {
        synced.paths.keys().cloned().collect()
    } else {
        if let Some(u) = ui_ref {
            u.suspend(&format!(
                "[AUR] Reviewing PKGBUILD diffs for {} package(s)...",
                synced.paths.len()
            ));
        }
        let rev = review_pkgbuilds(cancel, &outdated, &synced);
        if let Some(u) = ui_ref {
            u.resume();
        }
        rev?
    };

    // Mark any user-declined AUR packages cleanly in TUI & metrics
    {
        let mut seen_skip: HashSet<String> = HashSet::new();
        for (li, layer) in layers.iter().enumerate() {
            for p in layer {
                if synced.paths.contains_key(&p.package_base)
                    && !approved_bases.contains(&p.package_base)
                    && seen_skip.insert(p.package_base.clone())
                {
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

    crate::util::ensure_private_dir(&opts.pkg_dest, "PKGDEST")
        .map_err(|e| format!("create PKGDEST {}: {}", opts.pkg_dest, e))?;

    let _ = Command::new("sudo").arg("-k").status();

    let mut wanted_by_base: HashMap<String, HashSet<String>> = HashMap::new();
    for p in &outdated {
        wanted_by_base
            .entry(p.package_base.clone())
            .or_default()
            .insert(p.name.clone());
    }

    let mut built_bases: HashSet<String> = HashSet::new();
    let mut failed_pkgs: HashSet<String> = HashSet::new();
    let mut built_total = 0usize;
    let mut cached_total = 0usize;
    let mut failed_total = res.failed.len();

    for (li, layer) in layers.iter().enumerate() {
        let mut to_build: Vec<OutdatedPkg> = Vec::new();
        for p in layer {
            if has_failed_dep(p, &failed_pkgs) {
                let err_s = "skipped due to failed AUR dependency".to_string();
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
                    pkg_files: 0,
                    error: err_s.clone(),
                });
                res.failed.push(BuildFailure {
                    name: p.name.clone(),
                    err: err_s,
                });
                failed_pkgs.insert(p.name.clone());
                failed_total += 1;
                continue;
            }
            let base = p.package_base.clone();
            if !approved_bases.contains(&base) || built_bases.contains(&base) {
                continue;
            }
            if !synced.paths.contains_key(&base) {
                continue;
            }
            built_bases.insert(base);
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
                0,
            );
        }

        if !opts.no_install {
            if let Err(dep_err) =
                install_missing_repo_deps(cancel, &to_build, &outdated, li + 1, ui_ref)
            {
                emit_ui(
                    ui_ref,
                    "aur-check",
                    &format!(
                        "==> [AUR] Warning: batched repo dep install failed ({}); falling back to per-package syncdeps",
                        dep_err
                    ),
                );
            }
        }
        // Drop any sudo ticket refreshed by the batched dep install before running
        // untrusted PKGBUILD code in `makepkg --verifysource`.
        let _ = Command::new("sudo").arg("-k").status();

        let mut build_workers = opts.concurrency.min(to_build.len() as i64);
        if build_workers < 1 {
            build_workers = 1;
        }
        let build_workers = build_workers as usize;
        emit_ui(
            ui_ref,
            "aur-check",
            &format!(
                "==> [AUR] Layer {}/{}: prefetching sources & building {} package base(s) (workers={})...",
                li + 1,
                layers.len(),
                to_build.len(),
                build_workers
            ),
        );

        prefetch_sources(
            cancel,
            &to_build,
            &synced.paths,
            &opts.pkg_dest,
            opts.concurrency.max(4) as usize,
            ui_ref,
        );

        let _ = Command::new("sudo").arg("-k").status();

        let cpus = num_cpus() as i64;
        let per_worker_jobs = (cpus / build_workers as i64).max(1);
        let layer_out = build_layer_parallel(
            cancel,
            &to_build,
            &synced.paths,
            &wanted_by_base,
            &opts.pkg_dest,
            build_workers,
            per_worker_jobs,
            li + 1,
            layers.len(),
            built_total,
            cached_total,
            failed_total,
            ui_ref,
        );
        built_total += layer_out.built_count;
        cached_total += layer_out.cached_count;
        failed_total += layer_out.fails.len();
        res.cached_count += layer_out.cached_count;
        res.pkg_metrics.extend(layer_out.metrics);
        for bf in layer_out.fails {
            emit_ui(
                ui_ref,
                &aur_node_id(&bf.name),
                &format!("    [FAIL] {}: {}", bf.name, bf.err),
            );
            failed_pkgs.insert(bf.name.clone());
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
                0,
            );
        }

        if !layer_files.is_empty() && !opts.no_install {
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
                u.start_node(&inst_id, "sudo pacman -U --needed");
                u.suspend(&banner);
            } else {
                println!(
                    "==> [AUR] Installing {} built package(s) from layer {} in a single pacman -U transaction...",
                    layer_files.len(),
                    li + 1
                );
            }
            let status_res = Command::new("sudo")
                .arg("pacman")
                .arg("-U")
                .arg("--needed")
                .arg("--")
                .args(&layer_files)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
            if let Some(u) = ui_ref {
                u.resume();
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
            if let Some(u) = ui_ref {
                u.finish_node(
                    &inst_id,
                    NodeStatus::Done,
                    &format!("{} pkg(s) installed", layer_files.len()),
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
) -> Result<HashSet<String>, String> {
    let mut approved: HashSet<String> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();

    for p in outdated {
        let base = p.package_base.clone();
        if !seen.insert(base.clone()) {
            continue;
        }
        let dir = match synced.paths.get(&base) {
            Some(d) => d.clone(),
            None => continue,
        };
        println!(
            "\n--- PKGBUILD review: {} ({} -> {}) ---",
            base, p.installed_version, p.aur_version
        );
        if let Some(prev) = synced.prev_commits.get(&base) {
            if !prev.is_empty() {
                let stat_out = Command::new("git")
                    .args([
                        "-C",
                        &dir,
                        "diff",
                        &format!("{}..HEAD", prev),
                        "--stat",
                        "--",
                        "PKGBUILD",
                        "*.install",
                    ])
                    .output();
                if let Ok(out) = stat_out {
                    if out.status.success() && !out.stdout.trim_ascii().is_empty() {
                        print!("{}", String::from_utf8_lossy(&out.stdout));
                    }
                }
                let diff_out = Command::new("git")
                    .args([
                        "-C",
                        &dir,
                        "diff",
                        &format!("{}..HEAD", prev),
                        "--",
                        "PKGBUILD",
                        "*.install",
                    ])
                    .output();
                if let Ok(out) = diff_out {
                    if out.status.success() {
                        print_full(&String::from_utf8_lossy(&out.stdout));
                    }
                }
            } else {
                print_repo_scripts(&dir);
            }
        } else {
            print_repo_scripts(&dir);
        }
        print!("Approve building {}? [y/N/a(ll)/q(uit)]: ", base);
        let _ = std::io::stdout().flush();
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
                println!("    Skipped {}", base);
            }
        }
        let _ = cancel;
    }
    Ok(approved)
}

fn print_full(s: &str) {
    print!("{}", s);
    if !s.is_empty() && !s.ends_with('\n') {
        println!();
    }
}

fn print_repo_scripts(dir: &str) {
    if let Ok(body) = fs::read(join_paths(&[dir, "PKGBUILD"])) {
        print_full(&String::from_utf8_lossy(&body));
    }
    let mut installs: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".install") {
                installs.push(name);
            }
        }
    }
    installs.sort();
    for name in installs {
        println!("--- {} ---", name);
        if let Ok(body) = fs::read(join_paths(&[dir, &name])) {
            print_full(&String::from_utf8_lossy(&body));
        }
    }
}

fn install_missing_repo_deps(
    cancel: &Cancel,
    layer: &[OutdatedPkg],
    all_aur: &[OutdatedPkg],
    layer_num: usize,
    ui: Option<&Arc<UpdateUi>>,
) -> Result<(), String> {
    let aur_set: HashSet<String> = all_aur.iter().map(|p| p.name.clone()).collect();
    let mut dep_specs: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for p in layer {
        for list in [&p.depends, &p.make_depends, &p.check_deps] {
            for d in list {
                let d = d.trim();
                if d.is_empty() || d.starts_with('-') {
                    continue;
                }
                let name = strip_version_constraint(d);
                if aur_set.contains(&name) || seen.contains(d) {
                    continue;
                }
                seen.insert(d.to_string());
                dep_specs.push(d.to_string());
            }
        }
    }
    if dep_specs.is_empty() {
        return Ok(());
    }
    let out_stdout = match Command::new("pacman")
        .arg("-T")
        .arg("--")
        .args(&dep_specs)
        .output()
    {
        Ok(out) => out.stdout,
        Err(_) => Vec::new(),
    };
    let mut missing: Vec<String> = Vec::new();
    let tmp = String::from_utf8_lossy(&out_stdout);
    for line in tmp.trim().split('\n') {
        let tok = strip_version_constraint(line.trim());
        if !tok.is_empty() && !tok.starts_with('-') && !aur_set.contains(&tok) {
            missing.push(tok);
        }
    }
    let missing = unique_strings(&missing);
    if missing.is_empty() {
        return Ok(());
    }
    let dep_id = format!("aur-deps-L{}", layer_num);
    let banner = format!(
        "[AUR] Installing {} missing official-repo dependency(ies): {}",
        missing.len(),
        missing.join(" ")
    );
    if let Some(u) = ui {
        u.add_node(
            &dep_id,
            "[aur:dep]",
            &format!("repo deps L{} ({})", layer_num, missing.len()),
            Accent::Cyan,
            NodeStatus::Running,
        );
        u.start_node(&dep_id, &missing.join(", "));
        u.suspend(&banner);
    } else {
        println!(
            "==> [AUR] Installing {} missing official-repo dependency(ies): {}",
            missing.len(),
            missing.join(" ")
        );
    }
    let status_res = Command::new("sudo")
        .arg("pacman")
        .arg("-S")
        .arg("--asdeps")
        .arg("--needed")
        .arg("--")
        .args(&missing)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    if let Some(u) = ui {
        u.resume();
    }
    let status = status_res.map_err(|e| {
        if let Some(u) = ui {
            u.finish_node(&dep_id, NodeStatus::Failed, &e.to_string());
        }
        e.to_string()
    })?;
    let _ = cancel;
    if status.success() {
        if let Some(u) = ui {
            u.finish_node(
                &dep_id,
                NodeStatus::Done,
                &format!("{} dep(s) installed", missing.len()),
            );
        }
        Ok(())
    } else {
        let msg = exit_status_message(status);
        if let Some(u) = ui {
            u.finish_node(&dep_id, NodeStatus::Warn, &msg);
        }
        Err(msg)
    }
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

fn prefetch_sources(
    cancel: &Cancel,
    pkgs: &[OutdatedPkg],
    repo_paths: &HashMap<String, String>,
    pkg_dest: &str,
    concurrency: usize,
    ui: Option<&Arc<UpdateUi>>,
) {
    if pkgs.is_empty() {
        return;
    }
    let concurrency = if concurrency == 0 { 4 } else { concurrency };
    let workers = concurrency.min(pkgs.len());
    let next = AtomicUsize::new(0);
    let is_tui = ui.map(|u| u.is_interactive()).unwrap_or(false);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            scope.spawn(move || loop {
                if cancel.is_cancelled() {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= pkgs.len() {
                    break;
                }
                let p = &pkgs[idx];
                let dir = match repo_paths.get(&p.package_base) {
                    Some(d) if !d.is_empty() => d,
                    _ => continue,
                };
                let nid = aur_node_id(&p.package_base);
                if let Some(u) = ui {
                    u.set_node_accent(&nid, Accent::Amber);
                    u.start_node(&nid, "verifysource · fetching & verifying sources...");
                }
                let mut cmd = Command::new("makepkg");
                cmd.args(["--verifysource", "--nodeps", "--noconfirm"])
                    .current_dir(dir)
                    .env("PKGDEST", pkg_dest)
                    .env("PKGEXT", ".pkg.tar")
                    .stdin(Stdio::null());
                if is_tui {
                    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                    if let Ok(out) = cmd.output() {
                        if let Some(u) = ui {
                            let combined = combined_output(&out);
                            if !combined.trim().is_empty() {
                                u.push_log(&nid, &combined);
                            }
                            u.update_detail(&nid, "verifysource ok · queued for build");
                        }
                    }
                } else {
                    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
                }
            });
        }
    });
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
    ui: Option<&Arc<UpdateUi>>,
) -> LayerBuildOutput {
    let next = AtomicUsize::new(0);
    let active_workers = AtomicUsize::new(0);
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
            let active_workers = &active_workers;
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
                let p = &to_build[idx];
                let dir = repo_paths.get(&p.package_base).cloned().unwrap_or_default();
                let wanted = wanted_by_base
                    .get(&p.package_base)
                    .cloned()
                    .unwrap_or_default();
                let nid = aur_node_id(&p.package_base);
                let act = active_workers.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(u) = ui {
                    u.set_node_accent(&nid, Accent::Magenta);
                    u.start_node(&nid, &format!("build · makepkg -j{}...", per_worker_jobs));
                    u.set_aur_progress(
                        layer_num,
                        total_layers,
                        prior_built + built_cnt.load(Ordering::SeqCst),
                        prior_cached + cached_cnt.load(Ordering::SeqCst),
                        prior_failed + failed_cnt.load(Ordering::SeqCst),
                        act,
                    );
                }
                let pkg_start = Instant::now();
                let result = build_one(
                    dir.as_str(),
                    pkg_dest,
                    &wanted,
                    p.is_vcs,
                    per_worker_jobs,
                    workers == 1 && !is_tui,
                    ui.map(|u| (u, nid.as_str())),
                );
                let dur_ms = pkg_start.elapsed().as_millis() as u64;
                let act_after = active_workers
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
                            pkg_files: 0,
                            error: e.clone(),
                        });
                        st.1.push(BuildFailure {
                            name: p.name.clone(),
                            err: e,
                        });
                    }
                }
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

fn build_one(
    dir: &str,
    pkg_dest: &str,
    wanted: &HashSet<String>,
    is_vcs: bool,
    make_jobs: i64,
    stream_to_tty: bool,
    tui_hook: Option<(&Arc<UpdateUi>, &str)>,
) -> Result<(Vec<String>, bool), String> {
    let clean_dest = clean_path(pkg_dest);
    let makeflags = format!("-j{}", make_jobs);

    if !is_vcs && has_matching_built_candidates(&clean_dest, wanted) {
        if let Ok(existing) = list_built_matching_packages(dir, &clean_dest, wanted, &makeflags) {
            if existing.len() >= wanted.len() && !existing.is_empty() {
                return Ok((existing, true));
            }
        }
    }

    let before = built_dir_snapshot(&clean_dest);
    let mut cmd = Command::new("makepkg");
    cmd.arg("--noconfirm")
        .current_dir(dir)
        .env("PKGDEST", &clean_dest)
        .env("PKGEXT", ".pkg.tar")
        .env("MAKEFLAGS", &makeflags);

    let live_tui = tui_hook.map(|(u, _)| u.is_interactive()).unwrap_or(false);
    let (status, output_buf) = if live_tui {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let tail_buf: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (u_arc, nid_str) = tui_hook.unwrap();
        let u1 = u_arc.clone();
        let nid1 = nid_str.to_string();
        let tb1 = tail_buf.clone();
        let h_out = std::thread::spawn(move || {
            if let Some(s) = stdout {
                let mut reader = BufReader::new(s);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim_end();
                    if !trimmed.is_empty() {
                        u1.push_log(&nid1, trimmed);
                        if let Some(phase) = parse_makepkg_phase(trimmed) {
                            u1.update_detail(&nid1, phase);
                        }
                        let mut g = tb1.lock().unwrap();
                        if g.len() >= 40 {
                            g.remove(0);
                        }
                        g.push(trimmed.to_string());
                    }
                    line.clear();
                }
            }
        });
        let u2 = u_arc.clone();
        let nid2 = nid_str.to_string();
        let tb2 = tail_buf.clone();
        let h_err = std::thread::spawn(move || {
            if let Some(s) = stderr {
                let mut reader = BufReader::new(s);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim_end();
                    if !trimmed.is_empty() {
                        u2.push_log(&nid2, trimmed);
                        if let Some(phase) = parse_makepkg_phase(trimmed) {
                            u2.update_detail(&nid2, phase);
                        }
                        let mut g = tb2.lock().unwrap();
                        if g.len() >= 40 {
                            g.remove(0);
                        }
                        g.push(trimmed.to_string());
                    }
                    line.clear();
                }
            }
        });
        let status = child.wait().map_err(|e| e.to_string())?;
        let _ = h_out.join();
        let _ = h_err.join();
        let joined = tail_buf.lock().unwrap().join("\n").into_bytes();
        (status, joined)
    } else {
        if stream_to_tty {
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
        } else {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        let output = cmd.output().map_err(|e| e.to_string())?;
        let mut buf: Vec<u8> = Vec::new();
        if !stream_to_tty {
            buf.extend_from_slice(&output.stdout);
            buf.extend_from_slice(&output.stderr);
        }
        (output.status, buf)
    };

    if !status.success() && status.code() != Some(13) {
        let mut tail = String::from_utf8_lossy(&output_buf).trim().to_string();
        if tail.len() > 400 {
            let mut cut = tail.len() - 400;
            while !tail.is_char_boundary(cut) {
                cut += 1;
            }
            tail = tail[cut..].to_string();
        }
        let status_msg = exit_status_message(status);
        if !tail.is_empty() {
            return Err(format!("{}: {}", status_msg, tail));
        }
        return Err(status_msg);
    }

    let from_cache = status.code() == Some(13);
    let files = if status.success() {
        let scanned = scan_new_built_packages(&clean_dest, wanted, &before);
        if scanned.is_empty() || (!wanted.is_empty() && scanned.len() < wanted.len()) {
            let listed = list_built_matching_packages(dir, &clean_dest, wanted, &makeflags)?;
            filter_unmodified_preexisting(listed, &before)
        } else {
            scanned
        }
    } else {
        // makepkg exits 13 (E_ALREADY_BUILT) when the exact current package
        // already exists in PKGDEST; reuse that authoritative listed output.
        list_built_matching_packages(dir, &clean_dest, wanted, &makeflags)?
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
    dir: &str,
    clean_dest: &str,
    wanted: &HashSet<String>,
    makeflags: &str,
) -> Result<Vec<String>, String> {
    let output = Command::new("makepkg")
        .arg("--packagelist")
        .current_dir(dir)
        .env("PKGDEST", clean_dest)
        .env("PKGEXT", ".pkg.tar")
        .env("MAKEFLAGS", makeflags)
        .output()
        .map_err(|e| format!("makepkg --packagelist: {}", e))?;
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
}
