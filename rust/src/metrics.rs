use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::aur::BinAlternative;
use crate::diagnose::{extract_hook_name, split_log_line_fast};
use crate::util::{
    create_temp_file, ensure_private_dir, fsync_dir, join_paths, parse_timestamp, path_dir, Ts,
};

pub const DEFAULT_MAX_LEDGER_RUNS: usize = 500;
const MAX_LEDGER_READ_BYTES: u64 = 64 << 20;
const MAX_PACMAN_DELTA_BYTES: u64 = 4 << 20;
const MAX_HOOK_DURATION_MS: u64 = 30 * 60 * 1000;
const RECENT_MIRROR_WINDOW: usize = 20;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SpanRecord {
    pub id: String,
    pub tag: String,
    pub label: String,
    pub status: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub duration_ms: u64,
    #[serde(default)]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MirrorMetric {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_repo: Option<String>,
    pub downloads: usize,
    pub failures: usize,
    pub bytes: i64,
    pub ewma_mbs: f64,
    pub cooldown: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub error_counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AurPkgMetric {
    pub name: String,
    pub package_base: String,
    pub old_version: String,
    pub new_version: String,
    pub layer: usize,
    pub kind: String,   // "src" | "bin" | "vcs"
    pub status: String, // "built" | "cached" | "failed" | "skipped"
    pub duration_ms: u64,
    #[serde(default)]
    pub fetch_ms: u64,
    pub pkg_files: usize,
    #[serde(default)]
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookMetric {
    pub name: String,
    pub phase: String, // "pre" | "post"
    pub duration_ms: u64,
    #[serde(default)]
    pub start_offset_ms: u64,
    #[serde(default)]
    pub source: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunRecord {
    pub timestamp_unix: u64,
    pub version: String,
    pub command: String, // "update" | "aur"
    pub mode: String,    // "full" | "pacman-only" | "aur-only" | "no-install"
    pub success: bool,
    #[serde(default)]
    pub error: String,
    pub duration_ms: u64,
    pub official_downloaded: usize,
    pub official_cached: usize,
    pub official_failed: usize,
    pub bytes_downloaded: i64,
    pub avg_speed_mbs: f64,
    pub peak_speed_mbs: f64,
    pub mirror_failovers: usize,
    pub aur_foreign: usize,
    pub aur_outdated: usize,
    pub aur_built: usize,
    pub aur_cached: usize,
    pub aur_failed: usize,
    pub aur_layers: usize,
    pub peak_rss_kib: u64,
    pub cpu_cores: usize,
    #[serde(default)]
    pub pacman_pkg_ops: usize,
    #[serde(default)]
    pub pacman_txn_ms: u64,
    #[serde(default)]
    pub hooks: Vec<HookMetric>,
    #[serde(default)]
    pub mirrors: Vec<MirrorMetric>,
    #[serde(default)]
    pub aur_packages: Vec<AurPkgMetric>,
    #[serde(default)]
    pub spans: Vec<SpanRecord>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PacmanDeltaAttribution {
    pub pkg_ops: usize,
    pub txn_ms: u64,
    pub txn_start_offset_ms: u64,
    pub hooks: Vec<HookMetric>,
}

#[derive(Clone, Debug)]
pub struct PacmanLogCursor {
    path: String,
    dev: u64,
    ino: u64,
    offset: u64,
    captured_unix_secs: i64,
}

impl PacmanLogCursor {
    pub fn resolve_path(configured_log_file: &str) -> String {
        if let Ok(v) = std::env::var("PACBOLT_PACMAN_LOG") {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        let cfg = configured_log_file.trim();
        if !cfg.is_empty() {
            return cfg.to_string();
        }
        "/var/log/pacman.log".to_string()
    }

    pub fn capture(path: &str) -> Self {
        let (dev, ino, offset) = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => (meta.dev(), meta.ino(), meta.len()),
            _ => (0, 0, 0),
        };
        Self {
            path: path.to_string(),
            dev,
            ino,
            offset,
            captured_unix_secs: now_unix_secs() as i64,
        }
    }

    pub fn read_delta(&self, syu_duration_ms: u64, end_unix_secs: i64) -> PacmanDeltaAttribution {
        let mut opts = OpenOptions::new();
        opts.read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let Ok(mut file) = opts.open(&self.path) else {
            return PacmanDeltaAttribution::default();
        };
        let Ok(meta) = file.metadata() else {
            return PacmanDeltaAttribution::default();
        };
        if !meta.is_file() {
            return PacmanDeltaAttribution::default();
        }

        let len = meta.len();
        let same_file = self.ino != 0 && meta.dev() == self.dev && meta.ino() == self.ino;
        let (seek_pos, min_ts_unix, skip_partial_first_line) = if same_file && len >= self.offset {
            let delta_len = len - self.offset;
            if delta_len == 0 {
                return PacmanDeltaAttribution::default();
            }
            if delta_len > MAX_PACMAN_DELTA_BYTES {
                (
                    len - MAX_PACMAN_DELTA_BYTES,
                    Some(self.captured_unix_secs.saturating_sub(2)),
                    true,
                )
            } else {
                (self.offset, None, false)
            }
        } else {
            // Log rotated, truncated, or newly created during pacman -Syu.
            let start = len.saturating_sub(MAX_PACMAN_DELTA_BYTES);
            (
                start,
                Some(self.captured_unix_secs.saturating_sub(2)),
                start > 0,
            )
        };

        if file.seek(SeekFrom::Start(seek_pos)).is_err() {
            return PacmanDeltaAttribution::default();
        }
        let mut buf = Vec::new();
        if file
            .take(MAX_PACMAN_DELTA_BYTES)
            .read_to_end(&mut buf)
            .is_err()
        {
            return PacmanDeltaAttribution::default();
        }
        let text = String::from_utf8_lossy(&buf);
        let slice = if skip_partial_first_line {
            match text.find('\n') {
                Some(idx) => &text[idx + 1..],
                None => return PacmanDeltaAttribution::default(),
            }
        } else {
            &text
        };
        parse_pacman_log_delta(
            slice,
            syu_duration_ms,
            self.captured_unix_secs,
            end_unix_secs,
            min_ts_unix,
        )
    }
}

struct ActiveDeltaHook {
    name: String,
    phase: &'static str,
    start: Ts,
    last_scriptlet_ts: Option<Ts>,
}

fn ns_to_ms_clamped(ns_diff: i128, max_ms: u64) -> u64 {
    if ns_diff <= 0 {
        return 0;
    }
    let ms = (ns_diff / 1_000_000) as u128;
    ms.min(max_ms as u128) as u64
}

pub fn parse_pacman_log_delta(
    delta: &str,
    syu_duration_ms: u64,
    start_unix_secs: i64,
    end_unix_secs: i64,
    min_ts_unix: Option<i64>,
) -> PacmanDeltaAttribution {
    let mut out = PacmanDeltaAttribution::default();
    let min_epoch_ns = min_ts_unix.map(|s| (s as i128) * 1_000_000_000);
    let mut first_event_ns: Option<i128> = None;
    let mut in_post_hooks = false;
    let mut txn_start: Option<Ts> = None;
    let mut first_txn_start_ns: Option<i128> = None;
    let mut txn_ms_acc: u64 = 0;
    let mut active_hook: Option<ActiveDeltaHook> = None;

    let flush_hook = |hook: ActiveDeltaHook,
                      end_ns: i128,
                      base_ns: i128,
                      trailing: bool,
                      hooks: &mut Vec<HookMetric>| {
        let start_offset_ms = ns_to_ms_clamped(hook.start.epoch_ns - base_ns, syu_duration_ms);
        let max_dur = if trailing {
            syu_duration_ms
                .saturating_sub(start_offset_ms)
                .min(MAX_HOOK_DURATION_MS)
        } else {
            syu_duration_ms.min(MAX_HOOK_DURATION_MS)
        };
        let dur_ms = ns_to_ms_clamped(end_ns - hook.start.epoch_ns, max_dur);
        hooks.push(HookMetric {
            name: hook.name,
            phase: hook.phase.to_string(),
            duration_ms: dur_ms,
            start_offset_ms,
            source: String::new(),
        });
    };

    for raw_line in delta.lines() {
        let line = raw_line.trim_end_matches('\r');
        let Some((raw_ts, tag, msg)) = split_log_line_fast(line) else {
            continue;
        };
        if tag != "PACMAN" && tag != "ALPM" && tag != "ALPM-SCRIPTLET" {
            continue;
        }
        let Some(ts) = parse_timestamp(raw_ts) else {
            continue;
        };
        if let Some(min_ns) = min_epoch_ns {
            if ts.epoch_ns < min_ns {
                continue;
            }
        }
        if tag == "ALPM-SCRIPTLET" {
            if let Some(ref mut hook) = active_hook {
                if !ts.before(&hook.start) {
                    hook.last_scriptlet_ts = Some(ts);
                }
            }
            continue;
        }

        let base_ns = *first_event_ns.get_or_insert_with(|| {
            let start_ns = (start_unix_secs as i128) * 1_000_000_000;
            if start_unix_secs > 0
                && ts.epoch_ns >= start_ns
                && (ts.epoch_ns - start_ns) <= (syu_duration_ms as i128) * 1_000_000
            {
                start_ns
            } else {
                ts.epoch_ns
            }
        });

        if let Some(hook) = active_hook.take() {
            flush_hook(hook, ts.epoch_ns, base_ns, false, &mut out.hooks);
        }

        if tag == "PACMAN" && msg.starts_with("Running '") {
            in_post_hooks = false;
            txn_start = None;
        } else if tag == "ALPM" {
            if msg.starts_with("running '") {
                let name = extract_hook_name(msg);
                let phase = if in_post_hooks { "post" } else { "pre" };
                active_hook = Some(ActiveDeltaHook {
                    name,
                    phase,
                    start: ts,
                    last_scriptlet_ts: None,
                });
            } else if msg == "transaction started" {
                txn_start = Some(ts);
                if first_txn_start_ns.is_none() {
                    first_txn_start_ns = Some(ts.epoch_ns);
                }
            } else if msg == "transaction completed" {
                if let Some(ts0) = txn_start.take() {
                    txn_ms_acc = txn_ms_acc.saturating_add(ns_to_ms_clamped(
                        ts.epoch_ns - ts0.epoch_ns,
                        syu_duration_ms,
                    ));
                }
                in_post_hooks = true;
            } else if msg.starts_with("upgraded ")
                || msg.starts_with("installed ")
                || msg.starts_with("removed ")
                || msg.starts_with("downgraded ")
                || msg.starts_with("reinstalled ")
            {
                out.pkg_ops += 1;
            }
        }
    }

    let fallback_base_ns = (start_unix_secs as i128) * 1_000_000_000;
    let base_ns = first_event_ns.unwrap_or(fallback_base_ns);
    if let Some(hook) = active_hook.take() {
        let wall_end_ns = (end_unix_secs as i128) * 1_000_000_000;
        let scriptlet_ns = hook
            .last_scriptlet_ts
            .map(|t| t.epoch_ns)
            .unwrap_or(hook.start.epoch_ns);
        let end_ns = scriptlet_ns.max(wall_end_ns).max(hook.start.epoch_ns);
        flush_hook(hook, end_ns, base_ns, true, &mut out.hooks);
    }
    if let Some(ts0) = first_txn_start_ns {
        out.txn_start_offset_ms = ns_to_ms_clamped(ts0 - base_ns, syu_duration_ms);
    }
    out.txn_ms = txn_ms_acc.min(syu_duration_ms);
    out
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read current process resident set size (`VmRSS`) in KiB from `/proc/self/status`.
pub fn current_rss_kib() -> u64 {
    let Ok(text) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(tok) = rest.split_whitespace().next() {
                if let Ok(v) = tok.parse::<u64>() {
                    return v;
                }
            }
        }
    }
    0
}

/// Read system 1-minute load average from `/proc/loadavg`.
pub fn system_load_1m() -> f64 {
    let Ok(text) = fs::read_to_string("/proc/loadavg") else {
        return 0.0;
    };
    text.split_whitespace()
        .next()
        .and_then(|t| t.parse::<f64>().ok())
        .unwrap_or(0.0)
}

pub fn max_ledger_runs() -> usize {
    if let Ok(v) = std::env::var("PACBOLT_METRICS_MAX_RUNS") {
        if let Ok(n) = v.trim().parse::<usize>() {
            return n.clamp(1, 50_000);
        }
    }
    DEFAULT_MAX_LEDGER_RUNS
}

pub fn default_metrics_path() -> Result<String, String> {
    if let Ok(v) = std::env::var("PACBOLT_METRICS_PATH") {
        let t = v.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return Ok(join_paths(&[t, "pacbolt", "metrics.jsonl"]));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let t = home.trim();
        if !t.is_empty() {
            return Ok(join_paths(&[
                t,
                ".local",
                "share",
                "pacbolt",
                "metrics.jsonl",
            ]));
        }
    }
    Err("could not resolve metrics ledger path (HOME unset)".to_string())
}

fn metrics_disabled() -> bool {
    matches!(
        std::env::var("PACBOLT_NO_METRICS").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    )
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PruneStats {
    pub path: String,
    pub kept: usize,
    pub dropped_old: usize,
    pub dropped_malformed: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

fn lock_ledger(path: &str) -> Result<File, String> {
    let parent = path_dir(path);
    ensure_private_dir(&parent, "metrics dir")?;
    let lock_path = format!("{}.lock", path);
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)
        .map_err(|e| format!("open metrics lock {}: {}", lock_path, e))?;
    let meta = lock_file
        .metadata()
        .map_err(|e| format!("stat metrics lock {}: {}", lock_path, e))?;
    if !meta.is_file() {
        return Err(format!("refusing non-regular metrics lock {}", lock_path));
    }
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("flock {} failed", lock_path));
    }
    Ok(lock_file)
}

fn read_regular_file_capped(path: &str, max_bytes: u64) -> Result<(Vec<u8>, u64), String> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut file = opts
        .open(path)
        .map_err(|e| format!("read {}: {}", path, e))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("stat {}: {}", path, e))?;
    if !meta.is_file() {
        return Err(format!("refusing non-regular file {}", path));
    }
    let size = meta.len();
    let mut data = Vec::new();
    if size > max_bytes {
        file.seek(SeekFrom::Start(size - max_bytes))
            .map_err(|e| format!("seek {}: {}", path, e))?;
        file.take(max_bytes)
            .read_to_end(&mut data)
            .map_err(|e| format!("read {}: {}", path, e))?;
        if let Some(pos) = data.iter().position(|&b| b == b'\n') {
            data.drain(..=pos);
        } else {
            data.clear();
        }
    } else {
        file.take(max_bytes)
            .read_to_end(&mut data)
            .map_err(|e| format!("read {}: {}", path, e))?;
    }
    Ok((data, size))
}

fn atomic_write_ledger(path: &str, lines: &[String]) -> Result<u64, String> {
    let parent = path_dir(path);
    let parent_path = if parent.is_empty() {
        Path::new(".")
    } else {
        Path::new(&parent)
    };
    let mut buf = String::new();
    for line in lines {
        buf.push_str(line);
        buf.push('\n');
    }
    let (mut tmp, tmp_path) = create_temp_file(parent_path, ".metrics-", 0o600)
        .map_err(|e| format!("create temp metrics ledger: {}", e))?;
    if let Err(e) = tmp.write_all(buf.as_bytes()).and_then(|_| tmp.sync_all()) {
        drop(tmp);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp metrics ledger: {}", e));
    }
    drop(tmp);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("rename metrics ledger {}: {}", path, e));
    }
    fsync_dir(parent_path);
    Ok(buf.len() as u64)
}

fn write_extra_json_atomic(path: &str, rec: &RunRecord) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() {
            return;
        }
    }
    let parent = path_dir(path);
    let parent_path = if parent.is_empty() {
        Path::new(".")
    } else {
        Path::new(&parent)
    };
    if !parent.is_empty() && parent != "." && fs::create_dir_all(parent_path).is_err() {
        return;
    }
    let Ok(pretty) = serde_json::to_string_pretty(rec) else {
        return;
    };
    let Ok((mut tmp, tmp_path)) = create_temp_file(parent_path, ".metrics-json-", 0o600) else {
        return;
    };
    if tmp
        .write_all(pretty.as_bytes())
        .and_then(|_| tmp.write_all(b"\n"))
        .and_then(|_| tmp.sync_all())
        .is_err()
    {
        drop(tmp);
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    drop(tmp);
    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    fsync_dir(parent_path);
}

fn parse_ledger_bytes(data: &[u8]) -> (Vec<String>, usize) {
    let text = String::from_utf8_lossy(data);
    let mut valid = Vec::new();
    let mut malformed = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if serde_json::from_str::<RunRecord>(trimmed).is_ok() {
            valid.push(trimmed.to_string());
        } else {
            malformed += 1;
        }
    }
    (valid, malformed)
}

/// Append a `RunRecord` to the persistent JSONL ledger (best-effort, `flock`-protected,
/// auto-rotating past `max_ledger_runs()`) and optionally write a pretty JSON snapshot to
/// `extra_json_path`. Returns the ledger path if written.
pub fn record_run(rec: &RunRecord, extra_json_path: &str) -> Option<String> {
    if !extra_json_path.is_empty() {
        write_extra_json_atomic(extra_json_path, rec);
    }
    if metrics_disabled() {
        return None;
    }
    let path = default_metrics_path().ok()?;
    let _lock = lock_ledger(&path).ok()?;
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
    }
    let line = serde_json::to_string(rec).ok()?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600)
            .open(&path)
            .ok()?;
        let meta = f.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        writeln!(f, "{}", line).ok()?;
    }

    let max_runs = max_ledger_runs();
    if let Ok((data, _)) = read_regular_file_capped(&path, MAX_LEDGER_READ_BYTES) {
        let line_count = data.iter().filter(|&&b| b == b'\n').count();
        if line_count > max_runs {
            let (valid, _) = parse_ledger_bytes(&data);
            if valid.len() > max_runs {
                let start = valid.len() - max_runs;
                let _ = atomic_write_ledger(&path, &valid[start..]);
            }
        }
    }
    Some(path)
}

pub fn prune_ledger(path: &str, keep: usize) -> Result<PruneStats, String> {
    let keep = keep.max(1);
    let _lock = lock_ledger(path)?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PruneStats {
                path: path.to_string(),
                ..Default::default()
            });
        }
        Err(e) => return Err(format!("stat {}: {}", path, e)),
        Ok(meta) if !meta.is_file() => {
            return Err(format!("refusing non-regular ledger {}", path));
        }
        Ok(_) => {}
    }

    let (data, bytes_before) = read_regular_file_capped(path, MAX_LEDGER_READ_BYTES)?;
    let (valid, dropped_malformed) = parse_ledger_bytes(&data);
    let dropped_old = valid.len().saturating_sub(keep);
    let start = valid.len().saturating_sub(keep);
    let kept_slice = &valid[start..];
    let bytes_after = atomic_write_ledger(path, kept_slice)?;
    Ok(PruneStats {
        path: path.to_string(),
        kept: kept_slice.len(),
        dropped_old,
        dropped_malformed,
        bytes_before,
        bytes_after,
    })
}

pub fn load_runs(path: &str) -> Result<Vec<RunRecord>, String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("stat {}: {}", path, e)),
        Ok(meta) if !meta.is_file() => {
            return Err(format!("refusing non-regular ledger {}", path));
        }
        Ok(_) => {}
    }
    let (data, _) = read_regular_file_capped(path, MAX_LEDGER_READ_BYTES)?;
    let text = String::from_utf8_lossy(&data);
    let mut runs = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<RunRecord>(trimmed) {
            runs.push(rec);
        }
    }
    Ok(runs)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MirrorAggregate {
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_repo: Option<String>,
    pub downloads: usize,
    pub failures: usize,
    pub bytes: i64,
    pub avg_ewma_mbs: f64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub error_counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AurPkgAggregate {
    pub name: String,
    pub builds: usize,
    pub failures: usize,
    pub median_ms: u64,
    pub max_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HookAggregate {
    pub name: String,
    pub phase: String,
    pub runs: usize,
    pub total_ms: u64,
    pub median_ms: u64,
    pub max_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TimeCostItem {
    pub rank: usize,
    pub category: String,
    pub subject: String,
    pub impact_ms: u64,
    pub summary: String,
    pub action: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Anomaly {
    pub severity: String, // "WARN" | "INFO"
    pub kind: String,
    pub subject: String,
    pub message: String,
    pub action: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AggregateReport {
    pub ledger_path: String,
    pub total_runs: usize,
    pub successful_runs: usize,
    pub success_rate_pct: f64,
    pub total_official_pkgs: usize,
    pub total_official_cached: usize,
    pub cache_hit_rate_pct: f64,
    pub total_bytes_downloaded: i64,
    pub total_mirror_failovers: usize,
    pub total_aur_built: usize,
    pub total_aur_cached: usize,
    pub total_aur_failed: usize,
    pub p50_duration_ms: u64,
    pub p95_duration_ms: u64,
    pub avg_duration_ms: u64,
    pub peak_speed_mbs: f64,
    pub peak_rss_kib: u64,
    pub phase_share_pct: HashMap<String, f64>,
    pub top_mirrors: Vec<MirrorAggregate>,
    pub slowest_aur: Vec<AurPkgAggregate>,
    pub top_hooks: Vec<HookAggregate>,
    pub mirror_error_totals: BTreeMap<String, usize>,
    pub top_time_costs: Vec<TimeCostItem>,
    pub anomalies: Vec<Anomaly>,
}

fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn median_f64(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut s = values.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = s.len() / 2;
    if s.len().is_multiple_of(2) {
        (s[mid - 1] + s[mid]) / 2.0
    } else {
        s[mid]
    }
}

fn hook_action_hint(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("mkinitcpio") {
        "check /etc/mkinitcpio.conf (COMPRESSION=\"zstd\", COMPRESSION_OPTIONS=(-T0))"
    } else if lower.contains("dkms") {
        "ensure parallel MAKEFLAGS via sudo pacbolt tune --apply"
    } else if lower.contains("snap-pac") {
        "Btrfs pre/post snapshots; review snapper retention"
    } else {
        "pacman post-transaction hook"
    }
}

fn format_error_counts(counts: &BTreeMap<String, usize>) -> String {
    let mut items: Vec<(&String, &usize)> = counts.iter().collect();
    items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    items
        .into_iter()
        .take(3)
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_child_span_id(id: &str) -> bool {
    id.starts_with("alpm:") || id.starts_with("hook:")
}

fn mirror_subject(host: &str, custom_repo: Option<&str>) -> String {
    match custom_repo.filter(|r| !r.is_empty()) {
        Some(repo) => format!("{} [custom:{}]", host, repo),
        None => host.to_string(),
    }
}

fn mirror_advice(custom_repo: Option<&str>) -> String {
    if custom_repo.is_some() {
        "inspect custom repo server availability/configuration".to_string()
    } else {
        "sudo pacbolt mirrors --apply".to_string()
    }
}

fn truncate_chars_plain(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn mirror_column(host: &str, custom_repo: Option<&str>, width: usize) -> String {
    let raw = match custom_repo.filter(|r| !r.is_empty()) {
        Some(repo) => {
            let badge = format!(" [custom:{}]", repo);
            let bw = badge.chars().count();
            if bw >= width {
                truncate_chars_plain(badge.trim_start(), width)
            } else {
                let hw = width.saturating_sub(bw);
                format!("{}{}", truncate_chars_plain(host, hw), badge)
            }
        }
        None => truncate_chars_plain(host, width),
    };
    let len = raw.chars().count();
    if len < width {
        format!("{}{}", raw, " ".repeat(width - len))
    } else {
        raw
    }
}

fn merge_intervals_ms(intervals: &mut [(u64, u64)]) -> u64 {
    if intervals.is_empty() {
        return 0;
    }
    intervals.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut total: u64 = 0;
    let mut cur_s = 0u64;
    let mut cur_e = 0u64;
    let mut has_cur = false;
    for &(s, e) in intervals.iter() {
        if e <= s {
            continue;
        }
        if !has_cur {
            cur_s = s;
            cur_e = e;
            has_cur = true;
        } else if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total = total.saturating_add(cur_e.saturating_sub(cur_s));
            cur_s = s;
            cur_e = e;
        }
    }
    if has_cur {
        total = total.saturating_add(cur_e.saturating_sub(cur_s));
    }
    total
}

pub fn summarize_runs(runs: &[RunRecord], ledger_path: &str) -> AggregateReport {
    let mut rep = AggregateReport {
        ledger_path: ledger_path.to_string(),
        total_runs: runs.len(),
        ..Default::default()
    };
    if runs.is_empty() {
        return rep;
    }

    let mut durations: Vec<u64> = Vec::with_capacity(runs.len());
    let mut sum_dur: u128 = 0;
    let mut phase_ms: HashMap<String, u128> = HashMap::new();
    let mut total_span_ms: u128 = 0;
    let mut official_failovers: usize = 0;
    let mut custom_failovers: usize = 0;

    // Mirror lifetime accumulators
    #[derive(Default)]
    struct MirrorHist {
        downloads: usize,
        failures: usize,
        bytes: i64,
        sum_spd: f64,
        spd_cnt: usize,
        ewma_series: Vec<f64>,
        error_counts: BTreeMap<String, usize>,
    }
    let mut mirror_map: HashMap<(String, Option<String>), MirrorHist> = HashMap::new();

    // Recent mirror window accumulators (flaky check)
    type MirrorKey = (String, Option<String>);
    type RecentMirrorAcc = (usize, usize, BTreeMap<String, usize>);
    let recent_start = runs.len().saturating_sub(RECENT_MIRROR_WINDOW);
    let mut recent_mirrors: HashMap<MirrorKey, RecentMirrorAcc> = HashMap::new();

    // AUR accumulators
    #[derive(Default)]
    struct AurHist {
        all_times: Vec<u64>,
        built_series: Vec<u64>,
        failures: usize,
        src_builds: usize,
        bin_builds: usize,
        last_kind: String,
    }
    let mut aur_map: HashMap<String, AurHist> = HashMap::new();

    // Hook accumulators keyed by (name, phase)
    #[derive(Default)]
    struct HookHist {
        phase: String,
        times: Vec<u64>,
        total_ms: u64,
    }
    let mut hook_map: HashMap<String, HookHist> = HashMap::new();

    for (ridx, r) in runs.iter().enumerate() {
        if r.success {
            rep.successful_runs += 1;
        }
        durations.push(r.duration_ms);
        sum_dur += r.duration_ms as u128;
        rep.total_official_pkgs += r.official_downloaded;
        rep.total_official_cached += r.official_cached;
        rep.total_bytes_downloaded += r.bytes_downloaded;
        rep.total_mirror_failovers += r.mirror_failovers;
        rep.total_aur_built += r.aur_built;
        rep.total_aur_cached += r.aur_cached;
        rep.total_aur_failed += r.aur_failed;
        if r.peak_speed_mbs > rep.peak_speed_mbs {
            rep.peak_speed_mbs = r.peak_speed_mbs;
        }
        if r.peak_rss_kib > rep.peak_rss_kib {
            rep.peak_rss_kib = r.peak_rss_kib;
        }

        let mut run_intervals: HashMap<String, Vec<(u64, u64)>> = HashMap::new();
        for sp in &r.spans {
            if is_child_span_id(&sp.id) {
                continue;
            }
            let bucket = if sp.id == "aur-review" {
                "review".to_string()
            } else if sp.id.starts_with("aur-") {
                "aur".to_string()
            } else {
                sp.id.clone()
            };
            let interval = if sp.end_ms > sp.start_ms {
                Some((sp.start_ms, sp.end_ms))
            } else if sp.duration_ms > 0 {
                Some((sp.start_ms, sp.start_ms.saturating_add(sp.duration_ms)))
            } else {
                None
            };
            if let Some(iv) = interval {
                run_intervals.entry(bucket).or_default().push(iv);
            }
        }
        for (bucket, mut intervals) in run_intervals {
            let merged = merge_intervals_ms(&mut intervals) as u128;
            *phase_ms.entry(bucket).or_insert(0) += merged;
            total_span_ms += merged;
        }
        for m in &r.mirrors {
            let key = (m.host.clone(), m.custom_repo.clone());
            let entry = mirror_map.entry(key.clone()).or_default();
            entry.downloads += m.downloads;
            entry.failures += m.failures;
            entry.bytes += m.bytes;
            if m.failures > 0 {
                if m.custom_repo.is_some() {
                    custom_failovers = custom_failovers.saturating_add(m.failures);
                } else {
                    official_failovers = official_failovers.saturating_add(m.failures);
                }
            }
            if m.ewma_mbs > 0.0 {
                entry.sum_spd += m.ewma_mbs;
                entry.spd_cnt += 1;
                entry.ewma_series.push(m.ewma_mbs);
            }
            for (k, v) in &m.error_counts {
                *entry.error_counts.entry(k.clone()).or_insert(0) += *v;
                *rep.mirror_error_totals.entry(k.clone()).or_insert(0) += *v;
            }
            if ridx >= recent_start {
                let re = recent_mirrors
                    .entry(key)
                    .or_insert_with(|| (0, 0, BTreeMap::new()));
                re.0 += m.downloads;
                re.1 += m.failures;
                for (k, v) in &m.error_counts {
                    *re.2.entry(k.clone()).or_insert(0) += *v;
                }
            }
        }
        for a in &r.aur_packages {
            let entry = aur_map.entry(a.name.clone()).or_default();
            if a.status == "failed" {
                entry.failures += 1;
            } else if a.status == "built" || a.status == "cached" {
                entry.all_times.push(a.duration_ms);
                if a.status == "built" {
                    entry.built_series.push(a.duration_ms);
                    if a.kind == "bin" {
                        entry.bin_builds += 1;
                    } else {
                        entry.src_builds += 1;
                    }
                    entry.last_kind = a.kind.clone();
                }
            }
        }
        for h in &r.hooks {
            let entry = hook_map.entry(h.name.clone()).or_insert_with(|| HookHist {
                phase: h.phase.clone(),
                ..Default::default()
            });
            entry.times.push(h.duration_ms);
            entry.total_ms = entry.total_ms.saturating_add(h.duration_ms);
            if h.phase == "post" {
                entry.phase = "post".to_string();
            }
        }
    }

    durations.sort_unstable();
    rep.success_rate_pct = (rep.successful_runs as f64 / runs.len() as f64) * 100.0;
    let total_pkg_ops = rep.total_official_pkgs + rep.total_official_cached;
    if total_pkg_ops > 0 {
        rep.cache_hit_rate_pct = (rep.total_official_cached as f64 / total_pkg_ops as f64) * 100.0;
    }
    rep.p50_duration_ms = percentile_u64(&durations, 0.50);
    rep.p95_duration_ms = percentile_u64(&durations, 0.95);
    rep.avg_duration_ms = (sum_dur / runs.len() as u128) as u64;

    if total_span_ms > 0 {
        for (k, &v) in &phase_ms {
            rep.phase_share_pct
                .insert(k.clone(), (v as f64 / total_span_ms as f64) * 100.0);
        }
    }

    // Anomaly detection
    let mut anomalies: Vec<Anomaly> = Vec::new();
    for ((host, custom_repo), (dl, fail, errs)) in &recent_mirrors {
        let total = dl + fail;
        if total >= 3 && (*fail as f64 / total as f64) > 0.15 {
            let rate = (*fail as f64 / total as f64) * 100.0;
            let err_desc = if errs.is_empty() {
                String::new()
            } else {
                format!(" ({})", format_error_counts(errs))
            };
            anomalies.push(Anomaly {
                severity: "WARN".to_string(),
                kind: "mirror_flaky".to_string(),
                subject: mirror_subject(host, custom_repo.as_deref()),
                message: format!(
                    "{}/{} attempts failed ({:.0}%){}",
                    fail, total, rate, err_desc
                ),
                action: mirror_advice(custom_repo.as_deref()),
            });
        }
    }
    for ((host, custom_repo), mh) in &mirror_map {
        if mh.ewma_series.len() >= 3 {
            let latest = *mh.ewma_series.last().unwrap();
            let prior_med = median_f64(&mh.ewma_series[..mh.ewma_series.len() - 1]);
            if prior_med >= 1.0 && latest < prior_med * 0.50 {
                let drop_pct = ((prior_med - latest) / prior_med) * 100.0;
                anomalies.push(Anomaly {
                    severity: "WARN".to_string(),
                    kind: "mirror_degraded".to_string(),
                    subject: mirror_subject(host, custom_repo.as_deref()),
                    message: format!(
                        "EWMA dropped {:.0}% ({:.2} -> {:.2} MiB/s vs prior median)",
                        drop_pct, prior_med, latest
                    ),
                    action: mirror_advice(custom_repo.as_deref()),
                });
            }
        }
    }
    for (pkg, ah) in &aur_map {
        if ah.built_series.len() >= 3 {
            let latest = *ah.built_series.last().unwrap();
            let mut prior = ah.built_series[..ah.built_series.len() - 1].to_vec();
            prior.sort_unstable();
            let prior_med = percentile_u64(&prior, 0.50);
            if prior_med > 0
                && latest > prior_med.saturating_mul(2)
                && latest.saturating_sub(prior_med) >= 2_000
            {
                let ratio = latest as f64 / prior_med as f64;
                anomalies.push(Anomaly {
                    severity: "WARN".to_string(),
                    kind: "aur_regression".to_string(),
                    subject: pkg.clone(),
                    message: format!(
                        "build time regressed {:.1}x ({} vs prior median {})",
                        ratio,
                        fmt_ms(latest),
                        fmt_ms(prior_med)
                    ),
                    action: "inspect PKGBUILD / makepkg.conf or run pacbolt metrics --export-chrome-trace".to_string(),
                });
            }
        }
        let dominant_non_bin =
            ah.last_kind != "bin" && ah.src_builds > 0 && ah.src_builds >= ah.bin_builds;
        if dominant_non_bin && !ah.built_series.is_empty() {
            let mut sorted = ah.built_series.clone();
            sorted.sort_unstable();
            let med = percentile_u64(&sorted, 0.50);
            if med > 30_000 {
                anomalies.push(Anomaly {
                    severity: "INFO".to_string(),
                    kind: "aur_slow_src".to_string(),
                    subject: pkg.clone(),
                    message: format!(
                        "source build median {} across {} build(s)",
                        fmt_ms(med),
                        ah.built_series.len()
                    ),
                    action: "check prebuilt replacements: pacbolt aur --bin-alts".to_string(),
                });
            }
        }
    }

    let mut hooks: Vec<HookAggregate> = hook_map
        .into_iter()
        .map(|(name, mut hh)| {
            hh.times.sort_unstable();
            let median_ms = percentile_u64(&hh.times, 0.50);
            let max_ms = hh.times.last().copied().unwrap_or(0);
            HookAggregate {
                name,
                phase: hh.phase,
                runs: hh.times.len(),
                total_ms: hh.total_ms,
                median_ms,
                max_ms,
            }
        })
        .collect();
    hooks.sort_by(|a, b| {
        b.total_ms
            .cmp(&a.total_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    for h in &hooks {
        if h.median_ms >= 8_000 || h.total_ms >= 15_000 {
            anomalies.push(Anomaly {
                severity: "INFO".to_string(),
                kind: "slow_hook".to_string(),
                subject: h.name.clone(),
                message: format!(
                    "median {} / total {} across {} run(s)",
                    fmt_ms(h.median_ms),
                    fmt_ms(h.total_ms),
                    h.runs
                ),
                action: hook_action_hint(&h.name).to_string(),
            });
        }
    }
    anomalies.sort_by(|a, b| {
        let rank = |s: &str| if s == "WARN" { 0 } else { 1 };
        rank(&a.severity)
            .cmp(&rank(&b.severity))
            .then_with(|| a.subject.cmp(&b.subject))
            .then_with(|| a.kind.cmp(&b.kind))
    });
    rep.anomalies = anomalies;

    // Top 3 things costing you time
    let mut costs: Vec<TimeCostItem> = Vec::new();
    for h in &hooks {
        if h.total_ms > 0 {
            costs.push(TimeCostItem {
                rank: 0,
                category: "hook".to_string(),
                subject: h.name.clone(),
                impact_ms: h.total_ms,
                summary: format!(
                    "{} cumulative ({} run(s), max {})",
                    fmt_ms(h.total_ms),
                    h.runs,
                    fmt_ms(h.max_ms)
                ),
                action: hook_action_hint(&h.name).to_string(),
            });
        }
    }
    for (pkg, ah) in &aur_map {
        if ah.src_builds > 0 {
            let sum: u64 = ah.built_series.iter().copied().sum();
            if sum > 0 {
                let mut sorted = ah.built_series.clone();
                sorted.sort_unstable();
                let med = percentile_u64(&sorted, 0.50);
                costs.push(TimeCostItem {
                    rank: 0,
                    category: "aur".to_string(),
                    subject: pkg.clone(),
                    impact_ms: sum,
                    summary: format!(
                        "{} cumulative ({} build(s), median {})",
                        fmt_ms(sum),
                        ah.built_series.len(),
                        fmt_ms(med)
                    ),
                    action: "check prebuilt replacements: pacbolt aur --bin-alts".to_string(),
                });
            }
        }
    }
    if let Some(&fetch_ms) = phase_ms.get("fetch") {
        let fetch_ms = fetch_ms as u64;
        if fetch_ms > 0 {
            let action = if rep.total_mirror_failovers > 0
                && official_failovers == 0
                && custom_failovers > 0
            {
                "inspect custom repo server availability/configuration".to_string()
            } else if rep.total_mirror_failovers > 0 && custom_failovers > 0 {
                "sudo pacbolt mirrors --apply (official) and inspect custom repo server availability"
                    .to_string()
            } else if rep.total_mirror_failovers > 0 {
                "sudo pacbolt mirrors --apply".to_string()
            } else {
                "increase -j or refresh mirrors with sudo pacbolt mirrors --apply".to_string()
            };
            costs.push(TimeCostItem {
                rank: 0,
                category: "fetch".to_string(),
                subject: "official mirrors".to_string(),
                impact_ms: fetch_ms,
                summary: format!(
                    "{} cumulative ({} failover(s), peak {:.1} MiB/s)",
                    fmt_ms(fetch_ms),
                    rep.total_mirror_failovers,
                    rep.peak_speed_mbs
                ),
                action,
            });
        }
    }
    if costs.len() < 3 {
        let mut fallback_phases: Vec<(&String, &u128)> = phase_ms
            .iter()
            .filter(|(k, _)| k.as_str() != "fetch" && k.as_str() != "aur" && k.as_str() != "review")
            .collect();
        fallback_phases.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (phase, &ms) in fallback_phases {
            if costs.len() >= 3 {
                break;
            }
            if ms > 0 {
                costs.push(TimeCostItem {
                    rank: 0,
                    category: "phase".to_string(),
                    subject: phase.clone(),
                    impact_ms: ms as u64,
                    summary: format!("{} cumulative", fmt_ms(ms as u64)),
                    action: "inspect spans with pacbolt metrics --export-chrome-trace".to_string(),
                });
            }
        }
    }
    costs.sort_by(|a, b| {
        b.impact_ms
            .cmp(&a.impact_ms)
            .then_with(|| a.subject.cmp(&b.subject))
    });
    costs.truncate(3);
    for (i, item) in costs.iter_mut().enumerate() {
        item.rank = i + 1;
    }
    rep.top_time_costs = costs;

    hooks.truncate(8);
    rep.top_hooks = hooks;

    let mut mirrors: Vec<MirrorAggregate> = mirror_map
        .into_iter()
        .map(|((host, custom_repo), mh)| MirrorAggregate {
            host,
            custom_repo,
            downloads: mh.downloads,
            failures: mh.failures,
            bytes: mh.bytes,
            avg_ewma_mbs: if mh.spd_cnt > 0 {
                mh.sum_spd / mh.spd_cnt as f64
            } else {
                0.0
            },
            error_counts: mh.error_counts,
        })
        .collect();
    mirrors.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| b.downloads.cmp(&a.downloads))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.custom_repo.cmp(&b.custom_repo))
    });
    mirrors.truncate(6);
    rep.top_mirrors = mirrors;

    let mut aur_stats: Vec<AurPkgAggregate> = aur_map
        .into_iter()
        .map(|(name, mut ah)| {
            ah.all_times.sort_unstable();
            let med = percentile_u64(&ah.all_times, 0.50);
            let max = ah.all_times.last().copied().unwrap_or(0);
            AurPkgAggregate {
                name,
                builds: ah.all_times.len(),
                failures: ah.failures,
                median_ms: med,
                max_ms: max,
            }
        })
        .collect();
    aur_stats.sort_by(|a, b| {
        b.median_ms
            .cmp(&a.median_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    aur_stats.truncate(8);
    rep.slowest_aur = aur_stats;

    rep
}

pub fn enrich_anomalies_with_bin_alts(rep: &mut AggregateReport, bin_alts: &[BinAlternative]) {
    if bin_alts.is_empty() {
        return;
    }
    let alt_map: HashMap<&str, &BinAlternative> = bin_alts
        .iter()
        .map(|a| (a.installed_name.as_str(), a))
        .collect();
    for anomaly in &mut rep.anomalies {
        if anomaly.kind == "aur_slow_src" {
            if let Some(alt) = alt_map.get(anomaly.subject.as_str()) {
                anomaly.severity = "WARN".to_string();
                anomaly.message = format!(
                    "{}; prebuilt {} ({}, {} votes) available",
                    anomaly.message, alt.bin_name, alt.bin_version, alt.bin_votes
                );
                anomaly.action = format!("switch to verified -bin package: {}", alt.bin_name);
            }
        }
    }
    rep.anomalies.sort_by(|a, b| {
        let rank = |s: &str| if s == "WARN" { 0 } else { 1 };
        rank(&a.severity)
            .cmp(&rank(&b.severity))
            .then_with(|| a.subject.cmp(&b.subject))
            .then_with(|| a.kind.cmp(&b.kind))
    });
}

fn fmt_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{}ms", ms)
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let s = ms / 1000;
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

#[cfg(test)]
pub fn format_report(runs: &[RunRecord], last_n: usize, ledger_path: &str) -> String {
    let rep = summarize_runs(runs, ledger_path);
    format_report_with_summary(runs, &rep, last_n)
}

pub fn format_report_with_summary(
    runs: &[RunRecord],
    rep: &AggregateReport,
    last_n: usize,
) -> String {
    let mut out = String::new();
    out.push_str("=== pacbolt observability metrics ===\n");
    out.push_str(&format!("Ledger: {}\n", rep.ledger_path));
    if runs.is_empty() {
        out.push_str(
            "\nNo update/AUR runs recorded yet. Run `pacbolt update` or `pacbolt aur` to populate telemetry.\n",
        );
        return out;
    }

    out.push_str(&format!("\n[Lifetime KPIs — {} run(s)]\n", rep.total_runs));
    out.push_str(&format!(
        "  Success rate       : {}/{} ({:.1}%)\n",
        rep.successful_runs, rep.total_runs, rep.success_rate_pct
    ));
    out.push_str(&format!(
        "  Wall latency       : avg {} | p50 {} | p95 {}\n",
        fmt_ms(rep.avg_duration_ms),
        fmt_ms(rep.p50_duration_ms),
        fmt_ms(rep.p95_duration_ms)
    ));
    out.push_str(&format!(
        "  Official packages  : {} fetched, {} cached ({:.1}% cache hit) | {:.1} MiB net\n",
        rep.total_official_pkgs,
        rep.total_official_cached,
        rep.cache_hit_rate_pct,
        rep.total_bytes_downloaded as f64 / (1024.0 * 1024.0)
    ));
    out.push_str(&format!(
        "  Network & health   : peak {:.2} MiB/s | {} mirror failover(s) | peak RSS {:.1} MiB\n",
        rep.peak_speed_mbs,
        rep.total_mirror_failovers,
        rep.peak_rss_kib as f64 / 1024.0
    ));
    out.push_str(&format!(
        "  AUR lifecycle      : {} built, {} cached-hit, {} failed\n",
        rep.total_aur_built, rep.total_aur_cached, rep.total_aur_failed
    ));

    if !rep.top_time_costs.is_empty() {
        out.push_str("\n[Top 3 Things Costing You Time]\n");
        for item in &rep.top_time_costs {
            out.push_str(&format!(
                "  {}. [{}] {} — {}\n     -> {}\n",
                item.rank, item.category, item.subject, item.summary, item.action
            ));
        }
    }

    if !rep.anomalies.is_empty() {
        out.push_str("\n[Anomalies & Alerts]\n");
        for a in &rep.anomalies {
            out.push_str(&format!(
                "  [{}] {}: {} — {}\n        action: {}\n",
                a.severity, a.kind, a.subject, a.message, a.action
            ));
        }
    }

    if !rep.phase_share_pct.is_empty() {
        let mut phases: Vec<(&String, &f64)> = rep.phase_share_pct.iter().collect();
        phases.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
        out.push_str("\n[Time-In-Phase Breakdown]\n");
        for (phase, pct) in phases.iter().take(6) {
            let bar_len = ((*pct / 100.0) * 24.0).round() as usize;
            out.push_str(&format!(
                "  {:<12} {:5.1}%  {}\n",
                phase,
                pct,
                "█".repeat(bar_len.max(1))
            ));
        }
    }

    if !rep.top_hooks.is_empty() {
        out.push_str("\n[ALPM Hook Attribution]\n");
        out.push_str(
            "  Hook                                    Phase  Runs  Median    Max       Total\n",
        );
        for h in &rep.top_hooks {
            out.push_str(&format!(
                "  {:<39} {:<5}  {:>4}  {:>8}  {:>8}  {:>8}\n",
                h.name,
                h.phase,
                h.runs,
                fmt_ms(h.median_ms),
                fmt_ms(h.max_ms),
                fmt_ms(h.total_ms)
            ));
        }
    }

    if !rep.top_mirrors.is_empty() {
        out.push_str("\n[Top Mirrors Observed]\n");
        out.push_str("  Host                                    OK   Fail   Volume     Avg EWMA\n");
        for m in &rep.top_mirrors {
            let err_suffix = if m.error_counts.is_empty() {
                String::new()
            } else {
                format!("  [{}]", format_error_counts(&m.error_counts))
            };
            let host_col = mirror_column(&m.host, m.custom_repo.as_deref(), 39);
            out.push_str(&format!(
                "  {} {:>3}  {:>4}   {:>6.1} MiB {:>6.2} MiB/s{}\n",
                host_col,
                m.downloads,
                m.failures,
                m.bytes as f64 / (1024.0 * 1024.0),
                m.avg_ewma_mbs,
                err_suffix
            ));
        }
    }

    if !rep.mirror_error_totals.is_empty() {
        out.push_str("\n[Mirror Error Breakdown]\n");
        out.push_str(&format!(
            "  {}\n",
            format_error_counts(&rep.mirror_error_totals)
        ));
    }

    if !rep.slowest_aur.is_empty() {
        out.push_str("\n[AUR Package Build Latency]\n");
        out.push_str("  Package                       Builds  Fail  Median    Max\n");
        for a in &rep.slowest_aur {
            out.push_str(&format!(
                "  {:<29} {:>6}  {:>4}  {:>8}  {:>8}\n",
                a.name,
                a.builds,
                a.failures,
                fmt_ms(a.median_ms),
                fmt_ms(a.max_ms)
            ));
        }
    }

    let show = last_n.max(1).min(runs.len());
    out.push_str(&format!("\n[Recent {} Run(s)]\n", show));
    out.push_str("  #   Cmd     Mode          Status  Wall     Official       AUR          Peak MiB/s  RSS\n");
    for (idx, r) in runs.iter().rev().take(show).enumerate() {
        let st = if r.success { "OK" } else { "FAIL" };
        let off = format!("{}dl/{}c", r.official_downloaded, r.official_cached);
        let aur = format!("{}b/{}f", r.aur_built + r.aur_cached, r.aur_failed);
        out.push_str(&format!(
            "  {:<3} {:<7} {:<13} {:<6}  {:<7}  {:<13}  {:<11}  {:>7.2}     {:.1}M\n",
            runs.len() - idx,
            r.command,
            r.mode,
            st,
            fmt_ms(r.duration_ms),
            off,
            aur,
            r.peak_speed_mbs,
            r.peak_rss_kib as f64 / 1024.0
        ));
    }
    out
}

/// Export a single `RunRecord`'s trace spans as Chrome/Perfetto Trace Event JSON (`ui.perfetto.dev`).
pub fn export_chrome_trace(rec: &RunRecord) -> String {
    #[derive(Serialize)]
    struct TraceEvent<'a> {
        name: String,
        cat: &'a str,
        ph: &'static str,
        ts: u64,
        dur: u64,
        pid: u32,
        tid: u32,
        args: serde_json::Value,
    }

    let mut events = Vec::new();
    for sp in rec.spans.iter() {
        let resolved_parent = sp.parent_id.clone().or_else(|| {
            if is_child_span_id(&sp.id) {
                Some("syu".to_string())
            } else {
                None
            }
        });
        let (cat, tid) = if sp.id == "aur-review" {
            ("review", stable_lane(100, &sp.id))
        } else if is_child_span_id(&sp.id) {
            let parent = resolved_parent.as_deref().unwrap_or("syu");
            let lane = if parent == "syu" {
                10
            } else {
                stable_lane(1000, parent)
            };
            ("alpm", lane)
        } else if sp.id.starts_with("aur-") {
            ("aur", stable_lane(100, &sp.id))
        } else {
            ("pacman", 1)
        };
        events.push(TraceEvent {
            name: format!("{} {}", sp.tag, sp.label),
            cat,
            ph: "X",
            ts: sp.start_ms * 1000,
            dur: sp.duration_ms.max(1) * 1000,
            pid: 1,
            tid,
            args: serde_json::json!({
                "id": sp.id,
                "parentId": resolved_parent,
                "status": sp.status,
                "detail": sp.detail,
            }),
        });
    }
    serde_json::to_string_pretty(&serde_json::json!({
        "displayTimeUnit": "ms",
        "traceEvents": events,
    }))
    .unwrap_or_else(|_| "{}".to_string())
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn fnv1a_64(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

fn deterministic_trace_id(rec: &RunRecord) -> String {
    let mut h = fnv1a_64(0xcbf2_9ce4_8422_2325, rec.command.as_bytes());
    h = fnv1a_64(h, &rec.timestamp_unix.to_le_bytes());
    h = fnv1a_64(h, &rec.duration_ms.to_le_bytes());
    let mut hi = splitmix64(h);
    let mut lo = splitmix64(h ^ rec.timestamp_unix.rotate_left(17));
    if hi == 0 && lo == 0 {
        hi = 1;
        lo = 1;
    }
    format!("{:016x}{:016x}", hi, lo)
}

fn deterministic_span_id(rec: &RunRecord, idx: usize, id: &str) -> String {
    let mut h = fnv1a_64(0xcbf2_9ce4_8422_2325, id.as_bytes());
    h = fnv1a_64(h, &rec.timestamp_unix.to_le_bytes());
    h = fnv1a_64(h, &rec.duration_ms.to_le_bytes());
    h = fnv1a_64(h, &(idx as u64).to_le_bytes());
    let mut out = splitmix64(h);
    if out == 0 {
        out = 1;
    }
    format!("{:016x}", out)
}

fn stable_lane(base: u32, key: &str) -> u32 {
    let h = fnv1a_64(0xcbf2_9ce4_8422_2325, key.as_bytes());
    base + (splitmix64(h) % 800) as u32
}

fn otlp_attr_str(key: &str, val: &str) -> serde_json::Value {
    serde_json::json!({
        "key": key,
        "value": { "stringValue": val }
    })
}

fn otlp_attr_int(key: &str, val: i64) -> serde_json::Value {
    serde_json::json!({
        "key": key,
        "value": { "intValue": val.to_string() }
    })
}

fn otlp_attr_double(key: &str, val: f64) -> serde_json::Value {
    serde_json::json!({
        "key": key,
        "value": { "doubleValue": val }
    })
}

/// Export a single `RunRecord` as an OpenTelemetry OTLP/JSON `ExportTraceServiceRequest`.
pub fn export_otlp_json(rec: &RunRecord) -> String {
    let trace_id = deterministic_trace_id(rec);
    let root_span_id = deterministic_span_id(rec, usize::MAX, &format!("root:{}", rec.command));
    let base_ns =
        (rec.timestamp_unix.saturating_sub(rec.duration_ms / 1000) as u128) * 1_000_000_000u128;
    let root_end_ns = base_ns + (rec.duration_ms.max(1) as u128) * 1_000_000u128;

    let mut mirror_err_totals: BTreeMap<String, usize> = BTreeMap::new();
    for m in &rec.mirrors {
        for (k, v) in &m.error_counts {
            *mirror_err_totals.entry(k.clone()).or_insert(0) += *v;
        }
    }

    let mut root_attrs = vec![
        otlp_attr_str("pacbolt.mode", &rec.mode),
        otlp_attr_int(
            "pacbolt.official.downloaded",
            rec.official_downloaded as i64,
        ),
        otlp_attr_int("pacbolt.official.cached", rec.official_cached as i64),
        otlp_attr_int("pacbolt.bytes_downloaded", rec.bytes_downloaded),
        otlp_attr_double("pacbolt.peak_speed_mbs", rec.peak_speed_mbs),
        otlp_attr_int("pacbolt.mirror_failovers", rec.mirror_failovers as i64),
        otlp_attr_int("pacbolt.aur.built", rec.aur_built as i64),
        otlp_attr_int("pacbolt.aur.failed", rec.aur_failed as i64),
        otlp_attr_int("pacbolt.peak_rss_kib", rec.peak_rss_kib as i64),
        otlp_attr_int("pacbolt.pacman.pkg_ops", rec.pacman_pkg_ops as i64),
    ];
    for (cat, cnt) in &mirror_err_totals {
        root_attrs.push(otlp_attr_int(
            &format!("pacbolt.mirror.errors.{}", cat),
            *cnt as i64,
        ));
    }

    let root_status = if rec.success {
        serde_json::json!({ "code": 1 })
    } else {
        serde_json::json!({ "code": 2, "message": rec.error })
    };

    let mut id_to_span_id: HashMap<&str, String> = HashMap::new();
    for (idx, sp) in rec.spans.iter().enumerate() {
        id_to_span_id
            .entry(sp.id.as_str())
            .or_insert_with(|| deterministic_span_id(rec, idx, &sp.id));
    }
    let syu_span_id = id_to_span_id.get("syu").cloned();

    let mut spans = Vec::with_capacity(1 + rec.spans.len());
    spans.push(serde_json::json!({
        "traceId": trace_id,
        "spanId": root_span_id,
        "name": format!("pacbolt.{}", rec.command),
        "kind": 1,
        "startTimeUnixNano": base_ns.to_string(),
        "endTimeUnixNano": root_end_ns.to_string(),
        "attributes": root_attrs,
        "status": root_status,
    }));

    for (idx, sp) in rec.spans.iter().enumerate() {
        let span_id = id_to_span_id
            .get(sp.id.as_str())
            .cloned()
            .unwrap_or_else(|| deterministic_span_id(rec, idx, &sp.id));
        let parent_id = if let Some(pid) = sp.parent_id.as_deref() {
            id_to_span_id
                .get(pid)
                .cloned()
                .unwrap_or_else(|| root_span_id.clone())
        } else if is_child_span_id(&sp.id) {
            syu_span_id.clone().unwrap_or_else(|| root_span_id.clone())
        } else {
            root_span_id.clone()
        };
        let st_ns = base_ns + (sp.start_ms as u128) * 1_000_000u128;
        let en_ms = sp.end_ms.max(sp.start_ms + 1);
        let en_ns = base_ns + (en_ms as u128) * 1_000_000u128;
        let status = if sp.status == "failed" {
            serde_json::json!({ "code": 2, "message": sp.detail })
        } else {
            serde_json::json!({ "code": 1 })
        };
        spans.push(serde_json::json!({
            "traceId": trace_id,
            "spanId": span_id,
            "parentSpanId": parent_id,
            "name": format!("{} {}", sp.tag, sp.label),
            "kind": 1,
            "startTimeUnixNano": st_ns.to_string(),
            "endTimeUnixNano": en_ns.to_string(),
            "attributes": [
                otlp_attr_str("pacbolt.span.id", &sp.id),
                otlp_attr_str("pacbolt.span.tag", &sp.tag),
                otlp_attr_str("pacbolt.span.status", &sp.status),
                otlp_attr_str("pacbolt.span.detail", &sp.detail),
            ],
            "status": status,
        }));
    }

    let payload = serde_json::json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    otlp_attr_str("service.name", "pacbolt"),
                    otlp_attr_str("service.version", &rec.version),
                    otlp_attr_int("host.cpu.count", rec.cpu_cores as i64),
                    otlp_attr_str("os.type", "linux"),
                ]
            },
            "scopeSpans": [{
                "scope": {
                    "name": "pacbolt",
                    "version": rec.version,
                },
                "spans": spans,
            }]
        }]
    });
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn sample_run(dur: u64, ok: bool, aur_ms: u64) -> RunRecord {
        RunRecord {
            timestamp_unix: 1_767_100_000,
            version: "0.3.0".to_string(),
            command: "update".to_string(),
            mode: "full".to_string(),
            success: ok,
            error: String::new(),
            duration_ms: dur,
            official_downloaded: 4,
            official_cached: 2,
            official_failed: 0,
            bytes_downloaded: 20 * 1024 * 1024,
            avg_speed_mbs: 15.0,
            peak_speed_mbs: 22.5,
            mirror_failovers: 1,
            aur_foreign: 5,
            aur_outdated: 1,
            aur_built: 1,
            aur_cached: 0,
            aur_failed: 0,
            aur_layers: 1,
            peak_rss_kib: 6144,
            cpu_cores: 8,
            pacman_pkg_ops: 2,
            pacman_txn_ms: 500,
            hooks: vec![HookMetric {
                name: "90-mkinitcpio-install.hook".to_string(),
                phase: "post".to_string(),
                duration_ms: 9_000,
                start_offset_ms: 600,
                source: "syu".to_string(),
            }],
            mirrors: vec![MirrorMetric {
                host: "geo.mirror.pkgbuild.com".to_string(),
                custom_repo: None,
                downloads: 4,
                failures: 1,
                bytes: 20 * 1024 * 1024,
                ewma_mbs: 18.4,
                cooldown: false,
                error_counts: BTreeMap::from([("http_5xx".to_string(), 1)]),
            }],
            aur_packages: vec![AurPkgMetric {
                name: "paru-bin".to_string(),
                package_base: "paru-bin".to_string(),
                old_version: "2.0.0-1".to_string(),
                new_version: "2.0.1-1".to_string(),
                layer: 1,
                kind: "bin".to_string(),
                status: "built".to_string(),
                duration_ms: aur_ms,
                fetch_ms: 0,
                pkg_files: 1,
                error: String::new(),
            }],
            spans: vec![
                SpanRecord {
                    id: "sync".to_string(),
                    tag: "[sync]".to_string(),
                    label: "isolated DB".to_string(),
                    status: "done".to_string(),
                    start_ms: 0,
                    end_ms: 400,
                    duration_ms: 400,
                    detail: "3 repos".to_string(),
                    parent_id: None,
                },
                SpanRecord {
                    id: "syu".to_string(),
                    tag: "[syu]".to_string(),
                    label: "sudo pacman -Syu".to_string(),
                    status: "done".to_string(),
                    start_ms: 400,
                    end_ms: 10_000,
                    duration_ms: 9_600,
                    detail: "2 pkgs".to_string(),
                    parent_id: None,
                },
                SpanRecord {
                    id: "hook:0:90-mkinitcpio-install.hook".to_string(),
                    tag: "[hook]".to_string(),
                    label: "90-mkinitcpio-install.hook".to_string(),
                    status: "done".to_string(),
                    start_ms: 1_000,
                    end_ms: 10_000,
                    duration_ms: 9_000,
                    detail: "post hook".to_string(),
                    parent_id: None,
                },
                SpanRecord {
                    id: "aur-pkg:paru-bin".to_string(),
                    tag: "[L1:aur]".to_string(),
                    label: "paru-bin".to_string(),
                    status: "done".to_string(),
                    start_ms: 10_000,
                    end_ms: 10_000 + aur_ms,
                    duration_ms: aur_ms,
                    detail: "built".to_string(),
                    parent_id: None,
                },
            ],
        }
    }

    #[test]
    fn metrics_roundtrip_aggregation_and_chrome_trace() {
        let dir = crate::testutil::temp_dir("metrics-test");
        let ledger = dir.join("metrics.jsonl");
        let r1 = sample_run(2000, true, 1200);
        let r2 = sample_run(5000, false, 3600);
        fs::write(
            &ledger,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&r1).unwrap(),
                serde_json::to_string(&r2).unwrap()
            ),
        )
        .unwrap();

        let loaded = load_runs(ledger.to_str().unwrap()).unwrap();
        assert_eq!(loaded.len(), 2);

        let agg = summarize_runs(&loaded, ledger.to_str().unwrap());
        assert_eq!(agg.total_runs, 2);
        assert_eq!(agg.successful_runs, 1);
        assert!((agg.success_rate_pct - 50.0).abs() < 0.01);
        assert_eq!(agg.total_official_pkgs, 8);
        assert_eq!(agg.total_official_cached, 4);
        assert!((agg.cache_hit_rate_pct - 33.33).abs() < 0.1);
        assert_eq!(agg.total_aur_built, 2);
        assert_eq!(agg.top_mirrors.len(), 1);
        assert_eq!(agg.slowest_aur[0].name, "paru-bin");
        assert_eq!(agg.top_hooks[0].name, "90-mkinitcpio-install.hook");
        assert_eq!(agg.mirror_error_totals.get("http_5xx"), Some(&2));
        // Child hook span must not double-count into phase_share_pct
        assert!(!agg
            .phase_share_pct
            .contains_key("hook:0:90-mkinitcpio-install.hook"));

        let rendered = format_report(&loaded, 5, ledger.to_str().unwrap());
        assert!(rendered.contains("pacbolt observability metrics"));
        assert!(rendered.contains("Top 3 Things Costing You Time"));
        assert!(rendered.contains("ALPM Hook Attribution"));
        assert!(rendered.contains("Mirror Error Breakdown"));
        assert!(rendered.contains("geo.mirror.pkgbuild.com"));
        assert!(rendered.contains("paru-bin"));

        let trace = export_chrome_trace(&r1);
        let parsed: serde_json::Value = serde_json::from_str(&trace).unwrap();
        let evs = parsed["traceEvents"].as_array().unwrap();
        let hook_ev = evs
            .iter()
            .find(|e| e["args"]["id"] == "hook:0:90-mkinitcpio-install.hook")
            .unwrap();
        assert_eq!(hook_ev["cat"], "alpm");
        assert_eq!(hook_ev["tid"], 10);
    }

    #[test]
    fn phase1_legacy_jsonl_deserializes_cleanly() {
        let legacy = r#"{"timestamp_unix":1767100000,"version":"0.3.0","command":"update","mode":"full","success":true,"duration_ms":1500,"official_downloaded":3,"official_cached":1,"official_failed":0,"bytes_downloaded":1024,"avg_speed_mbs":10.0,"peak_speed_mbs":12.0,"mirror_failovers":0,"aur_foreign":2,"aur_outdated":0,"aur_built":0,"aur_cached":0,"aur_failed":0,"aur_layers":0,"peak_rss_kib":5500,"cpu_cores":4,"mirrors":[{"host":"m1.example","downloads":3,"failures":0,"bytes":1024,"ewma_mbs":10.0,"cooldown":false}],"aur_packages":[],"spans":[]}"#;
        let rec: RunRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.pacman_pkg_ops, 0);
        assert_eq!(rec.pacman_txn_ms, 0);
        assert!(rec.hooks.is_empty());
        assert!(rec.mirrors[0].error_counts.is_empty());
    }

    #[test]
    fn pacman_log_delta_parses_pre_txn_post_and_trailing_hook_plus_rotation() {
        let delta = "\
[2026-12-30T22:25:11+0530] [PACMAN] Running 'pacman -Syu --needed'
[2026-12-30T22:25:12+0530] [ALPM] running '05-snap-pac-pre.hook'...
[2026-12-30T22:25:13+0530] [ALPM] transaction started
[2026-12-30T22:25:14+0530] [ALPM] upgraded linux (6.12.1-1 -> 6.12.2-1)
[2026-12-30T22:25:15+0530] [ALPM] installed foo (1.0-1)
[2026-12-30T22:25:16+0530] [ALPM] transaction completed
[2026-12-30T22:25:16+0530] [ALPM] running '35-systemd-update.hook'...
[2026-12-30T22:25:17+0530] [ALPM] running '90-mkinitcpio-install.hook'...
";
        // 22:25:11+0530 = 16:55:11Z
        let start_ts = parse_timestamp("2026-12-30T22:25:11+0530").unwrap();
        let start_unix = (start_ts.epoch_ns / 1_000_000_000) as i64;
        let end_unix = start_unix + 14; // silent trailing mkinitcpio ran 22:25:17 -> 22:25:25 (8s)
        let attr = parse_pacman_log_delta(delta, 14_000, start_unix, end_unix, None);
        assert_eq!(attr.pkg_ops, 2);
        assert_eq!(attr.txn_ms, 3_000);
        assert_eq!(attr.txn_start_offset_ms, 2_000);
        assert_eq!(attr.hooks.len(), 3);
        assert_eq!(attr.hooks[0].name, "05-snap-pac-pre.hook");
        assert_eq!(attr.hooks[0].phase, "pre");
        assert_eq!(attr.hooks[0].duration_ms, 1_000);
        assert_eq!(attr.hooks[1].name, "35-systemd-update.hook");
        assert_eq!(attr.hooks[1].phase, "post");
        assert_eq!(attr.hooks[1].duration_ms, 1_000);
        assert_eq!(attr.hooks[2].name, "90-mkinitcpio-install.hook");
        assert_eq!(attr.hooks[2].phase, "post");
        assert_eq!(attr.hooks[2].duration_ms, 8_000);

        // Clock-skew clamp: trailing hook cannot exceed syu_duration_ms
        let clamped = parse_pacman_log_delta(delta, 7_000, start_unix, end_unix + 999, None);
        assert_eq!(clamped.hooks[2].duration_ms, 1_000);

        // Sudo prompt wait shifts offsets relative to syu start instead of first log line
        let with_prompt = parse_pacman_log_delta(delta, 18_000, start_unix - 4, end_unix, None);
        assert_eq!(with_prompt.txn_start_offset_ms, 6_000);
        assert_eq!(with_prompt.hooks[0].start_offset_ms, 5_000);

        // Cursor read + rotation fallback
        let dir = crate::testutil::temp_dir("pacman-log-cursor");
        let log_path = dir.join("pacman.log");
        fs::write(
            &log_path,
            "[2026-12-30T10:00:00+0000] [ALPM] installed old-pkg (1.0-1)\n",
        )
        .unwrap();
        let cursor = PacmanLogCursor::capture(log_path.to_str().unwrap());
        let mut rotated = fs::read_to_string(&log_path).unwrap();
        rotated.push_str(delta);
        fs::write(&log_path, rotated).unwrap();
        let d_normal = cursor.read_delta(14_000, end_unix);
        assert_eq!(d_normal.pkg_ops, 2);

        // Simulate rotation by replacing the file with a new inode & shorter content
        let rot_tmp = dir.join("pacman.log.new");
        let old_ts = "[2020-01-01T00:00:00+0000] [ALPM] installed ancient (1.0-1)\n";
        let now_s = now_unix_secs() as i64;
        // Format a current UTC timestamp for the post-rotation entry
        let (y, m, d) = crate::util::civil_from_days(now_s.div_euclid(86_400));
        let sod = now_s.rem_euclid(86_400);
        let fresh = format!(
            "[{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+0000] [ALPM] upgraded fresh (1.0-1 -> 2.0-1)\n",
            y,
            m,
            d,
            sod / 3600,
            (sod % 3600) / 60,
            sod % 60
        );
        fs::write(&rot_tmp, format!("{}{}", old_ts, fresh)).unwrap();
        fs::rename(&rot_tmp, &log_path).unwrap();
        let d_rot = cursor.read_delta(5_000, now_s + 1);
        assert_eq!(d_rot.pkg_ops, 1);
    }

    #[test]
    fn anomaly_engine_and_bin_alt_enrichment() {
        let mk_run = |ewma: f64, fail: usize, src_ms: u64| RunRecord {
            timestamp_unix: 1_767_100_000,
            version: "0.3.0".to_string(),
            command: "update".to_string(),
            mode: "full".to_string(),
            success: true,
            duration_ms: src_ms + 5_000,
            mirror_failovers: fail,
            mirrors: vec![MirrorMetric {
                host: "flaky.example".to_string(),
                custom_repo: None,
                downloads: 2,
                failures: fail,
                bytes: 1024,
                ewma_mbs: ewma,
                cooldown: false,
                error_counts: if fail > 0 {
                    BTreeMap::from([("http_5xx".to_string(), fail)])
                } else {
                    BTreeMap::new()
                },
            }],
            aur_packages: vec![
                AurPkgMetric {
                    name: "heavy-app".to_string(),
                    package_base: "heavy-app".to_string(),
                    kind: "src".to_string(),
                    status: "built".to_string(),
                    duration_ms: src_ms,
                    ..Default::default()
                },
                AurPkgMetric {
                    name: "tiny-tool".to_string(),
                    package_base: "tiny-tool".to_string(),
                    kind: "src".to_string(),
                    status: "built".to_string(),
                    duration_ms: 400,
                    ..Default::default()
                },
            ],
            hooks: vec![HookMetric {
                name: "90-mkinitcpio-install.hook".to_string(),
                phase: "post".to_string(),
                duration_ms: 10_000,
                start_offset_ms: 100,
                source: "syu".to_string(),
            }],
            spans: vec![SpanRecord {
                id: "fetch".to_string(),
                tag: "[fetch]".to_string(),
                label: "mirrors".to_string(),
                status: "done".to_string(),
                start_ms: 0,
                end_ms: 3_000,
                duration_ms: 3_000,
                detail: String::new(),
                parent_id: None,
            }],
            ..Default::default()
        };

        let mut r3 = mk_run(4.0, 2, 80_000);
        // Keep tiny-tool below 2s noise delta even though 400 -> 1500 is >3x
        r3.aur_packages[1].duration_ms = 1_500;
        let runs = vec![mk_run(10.0, 0, 35_000), mk_run(10.0, 0, 36_000), r3];
        let mut rep = summarize_runs(&runs, "/tmp/m.jsonl");

        let kinds: Vec<(&str, &str)> = rep
            .anomalies
            .iter()
            .map(|a| (a.kind.as_str(), a.subject.as_str()))
            .collect();
        assert!(
            kinds.contains(&("mirror_flaky", "flaky.example")),
            "{:?}",
            kinds
        );
        assert!(
            kinds.contains(&("mirror_degraded", "flaky.example")),
            "{:?}",
            kinds
        );
        assert!(
            kinds.contains(&("aur_regression", "heavy-app")),
            "{:?}",
            kinds
        );
        assert!(
            kinds.contains(&("aur_slow_src", "heavy-app")),
            "{:?}",
            kinds
        );
        assert!(
            kinds.contains(&("slow_hook", "90-mkinitcpio-install.hook")),
            "{:?}",
            kinds
        );
        assert!(
            !kinds.contains(&("aur_regression", "tiny-tool")),
            "sub-2s noise must not trigger regression: {:?}",
            kinds
        );
        assert_eq!(rep.top_time_costs.len(), 3);
        assert_eq!(rep.top_time_costs[0].rank, 1);

        enrich_anomalies_with_bin_alts(
            &mut rep,
            &[BinAlternative {
                installed_name: "heavy-app".to_string(),
                bin_name: "heavy-app-bin".to_string(),
                bin_version: "2.0-1".to_string(),
                bin_votes: 120,
            }],
        );
        let slow = rep
            .anomalies
            .iter()
            .find(|a| a.kind == "aur_slow_src" && a.subject == "heavy-app")
            .unwrap();
        assert_eq!(slow.severity, "WARN");
        assert!(slow.message.contains("heavy-app-bin"));
    }

    #[test]
    fn otlp_json_export_is_spec_compliant() {
        let mut rec = sample_run(12_000, false, 2_000);
        rec.error = "hook failed".to_string();
        let json = export_otlp_json(&rec);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let spans = v["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        assert_eq!(spans.len(), 1 + rec.spans.len());

        let root = &spans[0];
        let trace_id = root["traceId"].as_str().unwrap();
        assert_eq!(trace_id.len(), 32);
        assert!(trace_id.bytes().any(|b| b != b'0'));
        assert!(trace_id.bytes().all(|b| b.is_ascii_hexdigit()));
        let root_id = root["spanId"].as_str().unwrap();
        assert_eq!(root_id.len(), 16);
        assert!(root_id.bytes().any(|b| b != b'0'));
        assert!(root["startTimeUnixNano"].is_string());
        assert!(root["endTimeUnixNano"].is_string());
        assert_eq!(root["status"]["code"], 2);
        assert_eq!(root["status"]["message"], "hook failed");

        let syu = spans
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("[syu]"))
            .unwrap();
        let hook = spans
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("[hook]"))
            .unwrap();
        assert_eq!(hook["parentSpanId"], syu["spanId"]);
        assert_eq!(syu["parentSpanId"], root["spanId"]);

        let attrs = v["resourceSpans"][0]["resource"]["attributes"]
            .as_array()
            .unwrap();
        let cpu_attr = attrs.iter().find(|a| a["key"] == "host.cpu.count").unwrap();
        assert!(cpu_attr["value"]["intValue"].is_string());
    }

    #[test]
    fn prune_and_symlink_safety_on_ledger() {
        let dir = crate::testutil::temp_dir("metrics-prune");
        let ledger = dir.join("metrics.jsonl");
        let r1 = serde_json::to_string(&sample_run(1000, true, 100)).unwrap();
        let r2 = serde_json::to_string(&sample_run(2000, true, 200)).unwrap();
        let r3 = serde_json::to_string(&sample_run(3000, true, 300)).unwrap();
        fs::write(&ledger, format!("{}\nnot-json\n{}\n{}\n", r1, r2, r3)).unwrap();

        let stats = prune_ledger(ledger.to_str().unwrap(), 2).unwrap();
        assert_eq!(stats.kept, 2);
        assert_eq!(stats.dropped_old, 1);
        assert_eq!(stats.dropped_malformed, 1);
        let mode = fs::metadata(&ledger).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let loaded = load_runs(ledger.to_str().unwrap()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].duration_ms, 2000);
        assert_eq!(loaded[1].duration_ms, 3000);

        let target = dir.join("target.jsonl");
        fs::write(&target, b"victim").unwrap();
        let symlink = dir.join("sym.jsonl");
        std::os::unix::fs::symlink(&target, &symlink).unwrap();
        assert!(load_runs(symlink.to_str().unwrap()).is_err());
        assert!(prune_ledger(symlink.to_str().unwrap(), 5).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"victim");
    }

    #[test]
    fn tail_capped_read_preserves_newest_lines() {
        let dir = crate::testutil::temp_dir("metrics-tail-cap");
        let ledger = dir.join("big.jsonl");
        let r1 = serde_json::to_string(&sample_run(1111, true, 100)).unwrap();
        let r2 = serde_json::to_string(&sample_run(2222, true, 200)).unwrap();
        let r3 = serde_json::to_string(&sample_run(3333, true, 300)).unwrap();
        fs::write(&ledger, format!("{}\n{}\n{}\n", r1, r2, r3)).unwrap();

        let cap = (r3.len() + r2.len() / 2 + 2) as u64;
        let (tail, full_size) = read_regular_file_capped(ledger.to_str().unwrap(), cap).unwrap();
        assert!(full_size > cap);
        let (valid, malformed) = parse_ledger_bytes(&tail);
        assert_eq!(malformed, 0);
        assert_eq!(valid.len(), 1);
        let rec: RunRecord = serde_json::from_str(&valid[0]).unwrap();
        assert_eq!(rec.duration_ms, 3333);
    }

    #[test]
    fn proc_readers_return_sane_values() {
        assert!(current_rss_kib() > 0);
        assert!(system_load_1m() >= 0.0);
    }

    #[test]
    fn merge_intervals_unions_overlapping_disjoint_and_touching() {
        assert_eq!(merge_intervals_ms(&mut []), 0);
        assert_eq!(
            merge_intervals_ms(&mut [(0, 100), (50, 150), (100, 200)]),
            200
        );
        assert_eq!(merge_intervals_ms(&mut [(0, 10), (20, 30)]), 20);
        assert_eq!(merge_intervals_ms(&mut [(0, 10), (10, 20)]), 20);
        assert_eq!(merge_intervals_ms(&mut [(0, 10), (5, 20), (30, 40)]), 30);
    }

    #[test]
    fn phase_union_per_run_isolates_runs_and_parallel_aur_spans() {
        let mk = |offset: u64| RunRecord {
            timestamp_unix: 1_767_100_000,
            version: "0.3.0".to_string(),
            command: "update".to_string(),
            mode: "full".to_string(),
            success: true,
            duration_ms: 2_000,
            spans: vec![
                SpanRecord {
                    id: "fetch".to_string(),
                    tag: "[fetch]".to_string(),
                    label: "mirrors".to_string(),
                    status: "done".to_string(),
                    start_ms: offset,
                    end_ms: offset + 200,
                    duration_ms: 200,
                    ..Default::default()
                },
                SpanRecord {
                    id: "aur-pkg:a".to_string(),
                    tag: "[L1:aur]".to_string(),
                    label: "a [src]".to_string(),
                    status: "done".to_string(),
                    start_ms: offset,
                    end_ms: offset + 1_000,
                    duration_ms: 1_000,
                    ..Default::default()
                },
                SpanRecord {
                    id: "aur-pkg:b".to_string(),
                    tag: "[L1:aur]".to_string(),
                    label: "b [src]".to_string(),
                    status: "done".to_string(),
                    start_ms: offset + 200,
                    end_ms: offset + 1_200,
                    duration_ms: 1_000,
                    ..Default::default()
                },
                SpanRecord {
                    id: "aur-pkg:c".to_string(),
                    tag: "[L1:aur]".to_string(),
                    label: "c [src]".to_string(),
                    status: "done".to_string(),
                    start_ms: offset + 400,
                    end_ms: offset + 1_400,
                    duration_ms: 1_000,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        // Three parallel AUR spans overlap: union is 1400ms, not 3000ms.
        let one = mk(0);
        let rep = summarize_runs(std::slice::from_ref(&one), "/tmp/m.jsonl");
        let aur = *rep.phase_share_pct.get("aur").unwrap();
        let fetch = *rep.phase_share_pct.get("fetch").unwrap();
        assert!((aur - (1400.0 / 1600.0 * 100.0)).abs() < 0.1, "aur={}", aur);
        assert!(
            (fetch - (200.0 / 1600.0 * 100.0)).abs() < 0.1,
            "fetch={}",
            fetch
        );

        // Two identical-timeline runs accumulate per-run unions (2x1400), never merge across runs.
        let two = mk(0);
        let mut run2 = two.clone();
        for sp in &mut run2.spans {
            if sp.id == "fetch" {
                sp.start_ms = 300;
                sp.end_ms = 500;
            }
        }
        let rep2 = summarize_runs(&[one, run2], "/tmp/m.jsonl");
        let aur2 = *rep2.phase_share_pct.get("aur").unwrap();
        let fetch2 = *rep2.phase_share_pct.get("fetch").unwrap();
        assert!(
            (aur2 - (2800.0 / 3200.0 * 100.0)).abs() < 0.1,
            "aur2={}",
            aur2
        );
        assert!(
            (fetch2 - (400.0 / 3200.0 * 100.0)).abs() < 0.1,
            "fetch2={}",
            fetch2
        );
    }

    #[test]
    fn legacy_end_le_start_falls_back_to_start_plus_duration() {
        let run = RunRecord {
            timestamp_unix: 1_767_100_000,
            version: "0.3.0".to_string(),
            command: "update".to_string(),
            mode: "full".to_string(),
            success: true,
            duration_ms: 900,
            spans: vec![
                SpanRecord {
                    id: "legacy".to_string(),
                    tag: "[legacy]".to_string(),
                    label: "legacy span".to_string(),
                    status: "done".to_string(),
                    start_ms: 100,
                    end_ms: 50,
                    duration_ms: 500,
                    ..Default::default()
                },
                SpanRecord {
                    id: "fetch".to_string(),
                    tag: "[fetch]".to_string(),
                    label: "mirrors".to_string(),
                    status: "done".to_string(),
                    start_ms: 0,
                    end_ms: 400,
                    duration_ms: 400,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let rep = summarize_runs(&[run], "/tmp/m.jsonl");
        let legacy = *rep.phase_share_pct.get("legacy").unwrap();
        assert!(
            (legacy - (500.0 / 900.0 * 100.0)).abs() < 0.1,
            "legacy={}",
            legacy
        );
    }

    #[test]
    fn aur_review_bucket_is_review_and_excluded_from_top_time_costs() {
        let mut run = RunRecord {
            timestamp_unix: 1_767_100_000,
            version: "0.3.0".to_string(),
            command: "update".to_string(),
            mode: "full".to_string(),
            success: true,
            duration_ms: 6_000,
            spans: vec![SpanRecord {
                id: "aur-review".to_string(),
                tag: "[aur:rev]".to_string(),
                label: "PKGBUILD review".to_string(),
                status: "done".to_string(),
                start_ms: 0,
                end_ms: 5_000,
                duration_ms: 5_000,
                ..Default::default()
            }],
            ..Default::default()
        };
        let rep = summarize_runs(std::slice::from_ref(&run), "/tmp/m.jsonl");
        assert!(rep.phase_share_pct.contains_key("review"));
        assert!(!rep.phase_share_pct.contains_key("aur"));
        assert!(rep.top_time_costs.is_empty(), "{:?}", rep.top_time_costs);
        assert!(!rep.top_time_costs.iter().any(|c| c.category == "review"));

        // Ensure fallback phases never pick up review even when slots are free.
        run.spans.push(SpanRecord {
            id: "fetch".to_string(),
            tag: "[fetch]".to_string(),
            label: "mirrors".to_string(),
            status: "done".to_string(),
            start_ms: 0,
            end_ms: 1_000,
            duration_ms: 1_000,
            ..Default::default()
        });
        let rep2 = summarize_runs(&[run], "/tmp/m.jsonl");
        assert!(rep2.top_time_costs.iter().any(|c| c.category == "fetch"));
        assert!(!rep2
            .top_time_costs
            .iter()
            .any(|c| c.subject.contains("aur-review") || c.category == "review"));
    }

    #[test]
    fn mirror_custom_repo_serde_grouping_badge_and_advice_suppression() {
        // Legacy JSON without custom_repo still deserializes (Option defaults to None).
        let legacy: MirrorMetric = serde_json::from_str(
            r#"{"host":"m.example","downloads":1,"failures":0,"bytes":10,"ewma_mbs":1.0,"cooldown":false}"#,
        )
        .unwrap();
        assert_eq!(legacy.custom_repo, None);

        let run = RunRecord {
            timestamp_unix: 1_767_100_000,
            version: "0.3.0".to_string(),
            command: "update".to_string(),
            mode: "full".to_string(),
            success: true,
            duration_ms: 2_000,
            mirror_failovers: 2,
            mirrors: vec![
                MirrorMetric {
                    host: "mirror.example".to_string(),
                    custom_repo: None,
                    downloads: 3,
                    failures: 0,
                    bytes: 30,
                    ewma_mbs: 10.0,
                    cooldown: false,
                    error_counts: BTreeMap::new(),
                },
                MirrorMetric {
                    host: "mirror.example".to_string(),
                    custom_repo: Some("rex".to_string()),
                    downloads: 2,
                    failures: 2,
                    bytes: 50,
                    ewma_mbs: 4.0,
                    cooldown: false,
                    error_counts: BTreeMap::from([("http_5xx".to_string(), 2)]),
                },
            ],
            ..Default::default()
        };
        let rep = summarize_runs(std::slice::from_ref(&run), "/tmp/m.jsonl");
        assert_eq!(rep.top_mirrors.len(), 2);
        let official = rep
            .top_mirrors
            .iter()
            .find(|m| m.custom_repo.is_none())
            .unwrap();
        let custom = rep
            .top_mirrors
            .iter()
            .find(|m| m.custom_repo.as_deref() == Some("rex"))
            .unwrap();
        assert_eq!(official.downloads, 3);
        assert_eq!(custom.downloads, 2);
        assert_eq!(custom.failures, 2);

        let flaky = rep
            .anomalies
            .iter()
            .find(|a| a.kind == "mirror_flaky" && a.subject.contains("[custom:rex]"))
            .expect("custom flaky anomaly");
        assert!(
            !flaky.action.contains("mirrors --apply"),
            "custom repo must not advise reflector: {}",
            flaky.action
        );
        let rendered = format_report(&[run], 5, "/tmp/m.jsonl");
        assert!(rendered.contains("[custom:rex]"), "{}", rendered);
        assert!(rendered
            .lines()
            .any(|l| l.contains("mirror.example [custom:rex]") && l.contains("MiB")));
        let col = mirror_column("very-long-host-name-example.example.com", Some("rex"), 39);
        assert_eq!(col.chars().count(), 39);
        assert!(col.contains("[custom:rex]"), "{}", col);
    }

    #[test]
    fn otlp_parent_lookup_legacy_fallback_run_start_and_chrome_lanes() {
        let rec = RunRecord {
            timestamp_unix: 1_767_100_000,
            version: "0.3.0".to_string(),
            command: "update".to_string(),
            mode: "full".to_string(),
            success: true,
            duration_ms: 10_000,
            spans: vec![
                SpanRecord {
                    id: "aur-review".to_string(),
                    tag: "[aur:rev]".to_string(),
                    label: "PKGBUILD review".to_string(),
                    status: "done".to_string(),
                    start_ms: 0,
                    end_ms: 1_000,
                    duration_ms: 1_000,
                    ..Default::default()
                },
                SpanRecord {
                    id: "syu".to_string(),
                    tag: "[syu]".to_string(),
                    label: "sudo pacman -Syu".to_string(),
                    status: "done".to_string(),
                    start_ms: 1_000,
                    end_ms: 5_000,
                    duration_ms: 4_000,
                    ..Default::default()
                },
                SpanRecord {
                    id: "hook:0:test.hook".to_string(),
                    tag: "[hook]".to_string(),
                    label: "test.hook".to_string(),
                    status: "done".to_string(),
                    start_ms: 1_000,
                    end_ms: 2_000,
                    duration_ms: 1_000,
                    ..Default::default()
                },
                SpanRecord {
                    id: "aur-install-L1".to_string(),
                    tag: "[aur:U]".to_string(),
                    label: "pacman -U L1".to_string(),
                    status: "done".to_string(),
                    start_ms: 5_000,
                    end_ms: 7_000,
                    duration_ms: 2_000,
                    ..Default::default()
                },
                SpanRecord {
                    id: "alpm:txn:L1".to_string(),
                    tag: "[alpm]".to_string(),
                    label: "ALPM unpack L1".to_string(),
                    status: "done".to_string(),
                    start_ms: 5_000,
                    end_ms: 6_500,
                    duration_ms: 1_500,
                    detail: "2 pkg(s)".to_string(),
                    parent_id: Some("aur-install-L1".to_string()),
                },
                SpanRecord {
                    id: "hook:L1:0:test28.hook".to_string(),
                    tag: "[hook]".to_string(),
                    label: "test28.hook".to_string(),
                    status: "done".to_string(),
                    start_ms: 6_000,
                    end_ms: 6_400,
                    duration_ms: 400,
                    detail: "post hook".to_string(),
                    parent_id: Some("aur-install-L1".to_string()),
                },
                SpanRecord {
                    id: "aur-pkg:a".to_string(),
                    tag: "[L1:aur]".to_string(),
                    label: "a [src]".to_string(),
                    status: "done".to_string(),
                    start_ms: 7_000,
                    end_ms: 8_000,
                    duration_ms: 1_000,
                    ..Default::default()
                },
                SpanRecord {
                    id: "aur-pkg:b".to_string(),
                    tag: "[L1:aur]".to_string(),
                    label: "b [src]".to_string(),
                    status: "done".to_string(),
                    start_ms: 7_500,
                    end_ms: 8_500,
                    duration_ms: 1_000,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let json = export_otlp_json(&rec);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let spans = v["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        let root = &spans[0];
        let expected_base = (1_767_100_000u128 - 10) * 1_000_000_000u128;
        let expected_end = 1_767_100_000u128 * 1_000_000_000u128;
        assert_eq!(root["startTimeUnixNano"], expected_base.to_string());
        assert_eq!(root["endTimeUnixNano"], expected_end.to_string());
        let syu = spans
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("[syu]"))
            .unwrap();
        let legacy_hook = spans
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("test.hook"))
            .unwrap();
        assert_eq!(legacy_hook["parentSpanId"], syu["spanId"]);
        let install = spans
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("pacman -U L1"))
            .unwrap();
        let alpm_child = spans
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("ALPM unpack L1"))
            .unwrap();
        let hook_child = spans
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("test28.hook"))
            .unwrap();
        assert_eq!(alpm_child["parentSpanId"], install["spanId"]);
        assert_eq!(hook_child["parentSpanId"], install["spanId"]);

        let trace = export_chrome_trace(&rec);
        let parsed: serde_json::Value = serde_json::from_str(&trace).unwrap();
        let evs = parsed["traceEvents"].as_array().unwrap();
        let review_ev = evs
            .iter()
            .find(|e| e["args"]["id"] == "aur-review")
            .unwrap();
        assert_eq!(review_ev["cat"], "review");
        let alpm_ev = evs
            .iter()
            .find(|e| e["args"]["id"] == "alpm:txn:L1")
            .unwrap();
        let hook_child_ev = evs
            .iter()
            .find(|e| e["args"]["id"] == "hook:L1:0:test28.hook")
            .unwrap();
        assert_eq!(alpm_ev["args"]["parentId"], "aur-install-L1");
        assert_eq!(hook_child_ev["args"]["parentId"], "aur-install-L1");
        assert_eq!(alpm_ev["tid"], hook_child_ev["tid"]);
        let a_ev = evs.iter().find(|e| e["args"]["id"] == "aur-pkg:a").unwrap();
        let b_ev = evs.iter().find(|e| e["args"]["id"] == "aur-pkg:b").unwrap();
        assert!(a_ev["tid"].as_u64().unwrap() >= 100);
        assert!(a_ev["tid"].as_u64().unwrap() < 900);
        assert!(b_ev["tid"].as_u64().unwrap() >= 100);
        assert!(b_ev["tid"].as_u64().unwrap() < 900);
        let trace2 = export_chrome_trace(&rec);
        let parsed2: serde_json::Value = serde_json::from_str(&trace2).unwrap();
        let a_ev2 = parsed2["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["args"]["id"] == "aur-pkg:a")
            .unwrap();
        assert_eq!(a_ev["tid"], a_ev2["tid"]);
    }
}
