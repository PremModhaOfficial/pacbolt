use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::gfx::RendererMode;
use crate::tui::{self, Accent, FinishOutcome, LiveMirror, NodeStatus, UiConfig, UpdateUi};
use crate::util::Cancel;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_TRACE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TRACE_EVENTS: usize = 100_000;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const WRITER_QUEUE_CAP: usize = 512;
const UI_ACCEPT_TIMEOUT: Duration = Duration::from_secs(3);
const UI_ACCEPT_POLL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MirrorProto {
    pub host: String,
    pub status: String,
    pub speed_bps: u64,
    pub active: bool,
    pub failures: usize,
    pub done: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEvent {
    Hello {
        proto: u32,
        app: String,
        version: String,
        title: String,
        ts_ms: u64,
    },
    NodeAdd {
        id: String,
        parent_id: Option<String>,
        tag: String,
        label: String,
        accent: String,
        status: String,
        detail: String,
        after_id: Option<String>,
        ts_ms: u64,
    },
    NodeStart {
        id: String,
        detail: String,
        ts_ms: u64,
    },
    NodeUpdate {
        id: String,
        detail: Option<String>,
        accent: Option<String>,
        speed_bps: Option<u64>,
        ts_ms: u64,
    },
    NodeFinish {
        id: String,
        status: String,
        detail: String,
        ts_ms: u64,
    },
    NodeCollapse {
        id: String,
        collapsed: bool,
        ts_ms: u64,
    },
    Telemetry {
        ts_ms: u64,
        total_pkgs: usize,
        done_pkgs: usize,
        cached_pkgs: usize,
        bytes_done: u64,
        bytes_total: u64,
        speed_bps: u64,
        active_conns: usize,
        mirrors: Vec<MirrorProto>,
        fetch_active: Option<bool>,
        aur_outdated: Option<usize>,
        active_workers: Option<usize>,
        aur_done: Option<usize>,
        aur_total: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aur_layer_cur: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aur_layer_total: Option<usize>,
        aur_failed: Option<usize>,
        aur_skipped: Option<usize>,
        ledger_note: Option<String>,
    },
    Log {
        id: String,
        line: String,
        ts_ms: u64,
    },
    Suspend {
        banner: String,
        ts_ms: u64,
    },
    Resume {
        ts_ms: u64,
    },
    Finish {
        kind: String,
        headline: String,
        lines: Vec<String>,
        exit_code: i32,
        elapsed_ms: u64,
        peak_speed_mbs: f64,
        peak_rss_kib: u64,
        ts_ms: u64,
    },
}

impl UiEvent {
    pub fn ts_ms(&self) -> u64 {
        match self {
            UiEvent::Hello { ts_ms, .. }
            | UiEvent::NodeAdd { ts_ms, .. }
            | UiEvent::NodeStart { ts_ms, .. }
            | UiEvent::NodeUpdate { ts_ms, .. }
            | UiEvent::NodeFinish { ts_ms, .. }
            | UiEvent::NodeCollapse { ts_ms, .. }
            | UiEvent::Telemetry { ts_ms, .. }
            | UiEvent::Log { ts_ms, .. }
            | UiEvent::Suspend { ts_ms, .. }
            | UiEvent::Resume { ts_ms }
            | UiEvent::Finish { ts_ms, .. } => *ts_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiCommand {
    Cancel,
    Suspended,
    ExitHold,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiMode {
    Builtin,
    Ndjson,
    External { name: String, exec_path: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiEntry {
    pub name: String,
    pub version: String,
    pub description: String,
    pub dir: PathBuf,
    pub path: PathBuf,
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (idx, ch) in line.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if in_double && ch == '\\' {
            escape = true;
            continue;
        }
        match ch {
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return line[..idx].trim_end(),
            _ => {}
        }
    }
    line
}

pub fn parse_ui_manifest(text: &str) -> UiManifest {
    let mut manifest = UiManifest::default();
    let mut in_section = false;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let t = strip_toml_comment(t).trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            in_section = true;
            continue;
        }
        if in_section {
            continue;
        }
        let Some((key, value)) = t.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = parse_toml_scalar(value.trim());
        match key {
            "name" => manifest.name = value,
            "version" => manifest.version = value,
            "description" => manifest.description = value,
            "command" => manifest.command = value,
            _ => {}
        }
    }
    manifest
}

fn parse_toml_scalar(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                },
                '"' => break,
                other => out.push(other),
            }
        }
        return out;
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return rest[..end].to_string();
        }
        return rest.to_string();
    }
    match raw.find('#') {
        Some(i) => raw[..i].trim().to_string(),
        None => raw.to_string(),
    }
}

pub fn load_ui_manifest(dir: &Path) -> Option<UiManifest> {
    let path = dir.join("ui.toml");
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    Some(parse_ui_manifest(&text))
}

pub fn validate_ui_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("UI name must not be empty".to_string());
    }
    if name.contains('\0') {
        return Err("UI name must not contain NUL bytes".to_string());
    }
    if name.contains('/') {
        return Err(format!("UI name {:?} must not contain '/'", name));
    }
    if name.starts_with('.') {
        return Err(format!("UI name {:?} must not start with '.'", name));
    }
    if name.contains("..") {
        return Err(format!("UI name {:?} must not contain '..'", name));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "invalid UI name {:?}: expected [A-Za-z0-9._-]+",
            name
        ));
    }
    Ok(())
}

fn ui_search_dirs(euid: u32) -> Vec<PathBuf> {
    if euid == 0 {
        return vec![PathBuf::from("/usr/share/pacbolt/uis")];
    }
    let mut dirs = Vec::new();
    let config_base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        });
    if let Some(base) = config_base {
        dirs.push(base.join("pacbolt").join("uis"));
    }
    let data_base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("share"))
        });
    if let Some(base) = data_base {
        dirs.push(base.join("pacbolt").join("uis"));
    }
    dirs.push(PathBuf::from("/usr/share/pacbolt/uis"));
    dirs.push(PathBuf::from("./examples/uis"));
    dirs
}

fn expand_ui_path(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home);
        }
        return PathBuf::from(raw);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn resolve_skin_executable(dir: &Path, command: &str) -> Result<PathBuf, String> {
    let cmd_path = Path::new(command);
    if cmd_path.is_absolute()
        || cmd_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(format!(
            "ui.toml command {:?} for skin {} must be a relative path inside the skin directory",
            command,
            dir.display()
        ));
    }
    let canon_dir = fs::canonicalize(dir)
        .map_err(|e| format!("resolve skin directory {}: {}", dir.display(), e))?;
    let joined = dir.join(cmd_path);
    let canon_cmd = fs::canonicalize(&joined).map_err(|e| {
        format!(
            "skin {} has no executable {:?} ({}): {}",
            dir.display(),
            command,
            joined.display(),
            e
        )
    })?;
    if !canon_cmd.starts_with(&canon_dir) {
        return Err(format!(
            "ui.toml command {:?} for skin {} escapes the skin directory",
            command,
            dir.display()
        ));
    }
    Ok(canon_cmd)
}

pub fn resolve_ui_mode(cli: Option<&str>, env: Option<&str>) -> Result<UiMode, String> {
    let euid = unsafe { libc::geteuid() };
    let raw = match cli {
        Some(v) => v.trim(),
        None => match env {
            Some(v) if !v.trim().is_empty() => v.trim(),
            _ => return Ok(UiMode::Builtin),
        },
    };
    if raw.is_empty() {
        return Err("--ui value must not be empty".to_string());
    }
    match raw.to_ascii_lowercase().as_str() {
        "builtin" | "default" => return Ok(UiMode::Builtin),
        "ndjson" | "json" | "headless" => return Ok(UiMode::Ndjson),
        _ => {}
    }
    if raw.contains('/') || raw.starts_with('.') || raw.starts_with('~') {
        let path = expand_ui_path(raw);
        let resolved = validate_external_ui_security_with(&path, euid)?;
        let name = resolved
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "custom".to_string());
        return Ok(UiMode::External {
            name,
            exec_path: resolved,
        });
    }
    validate_ui_name(raw)?;
    let dirs = ui_search_dirs(euid);
    let mut last_err: Option<String> = None;
    for base in &dirs {
        let skin = base.join(raw);
        if !skin.is_dir() {
            continue;
        }
        let manifest = load_ui_manifest(&skin).unwrap_or_default();
        let command = if manifest.command.trim().is_empty() {
            "run"
        } else {
            manifest.command.trim()
        };
        let raw_exec = match resolve_skin_executable(&skin, command) {
            Ok(p) => p,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        let exec = validate_external_ui_security_with(&raw_exec, euid)?;
        return Ok(UiMode::External {
            name: raw.to_string(),
            exec_path: exec,
        });
    }
    if let Some(e) = last_err {
        return Err(e);
    }
    let searched = dirs
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "unknown UI mode or skin {:?}; expected builtin, ndjson, or an installed skin name under one of: {} (paths containing '/' are accepted directly)",
        raw, searched
    ))
}

pub fn discover_uis() -> Vec<UiEntry> {
    let euid = unsafe { libc::geteuid() };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for base in ui_search_dirs(euid) {
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let dir = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if validate_ui_name(&name).is_err() || !seen.insert(name.clone()) {
                continue;
            }
            let manifest = load_ui_manifest(&dir).unwrap_or_default();
            let command = if manifest.command.trim().is_empty() {
                "run"
            } else {
                manifest.command.trim()
            };
            let Ok(raw_exec) = resolve_skin_executable(&dir, command) else {
                continue;
            };
            let Ok(exec) = validate_external_ui_security_with(&raw_exec, euid) else {
                continue;
            };
            out.push(UiEntry {
                name,
                version: manifest.version,
                description: manifest.description,
                dir,
                path: exec,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn validate_external_ui_security(path: &Path, euid: u32) -> Result<PathBuf, String> {
    validate_external_ui_security_with(path, euid)
}

fn root_meta_problem(uid: u32, mode: u32) -> Option<String> {
    if uid != 0 {
        return Some(format!("is owned by uid {} (expected 0)", uid));
    }
    if mode & 0o022 != 0 {
        return Some(format!(
            "is group/world-writable (mode {:04o})",
            mode & 0o7777
        ));
    }
    None
}

pub fn validate_external_ui_security_with(path: &Path, euid: u32) -> Result<PathBuf, String> {
    let resolved = fs::canonicalize(path).map_err(|e| {
        format!(
            "external UI executable {} cannot be resolved: {}",
            path.display(),
            e
        )
    })?;
    let meta = fs::metadata(&resolved)
        .map_err(|e| format!("stat external UI {}: {}", resolved.display(), e))?;
    if !meta.is_file() {
        return Err(format!(
            "external UI {} is not a regular file",
            resolved.display()
        ));
    }
    if meta.mode() & 0o111 == 0 {
        return Err(format!(
            "external UI {} is not executable",
            resolved.display()
        ));
    }
    if euid != 0 {
        return Ok(resolved);
    }

    let mut problems: Vec<String> = Vec::new();
    let mut cur = resolved.parent();
    while let Some(dir) = cur {
        let dmeta = fs::metadata(dir)
            .map_err(|e| format!("stat external UI directory {}: {}", dir.display(), e))?;
        if let Some(reason) = root_meta_problem(dmeta.uid(), dmeta.mode()) {
            problems.push(format!("ancestor directory {} {}", dir.display(), reason));
        }
        if dir == Path::new("/") {
            break;
        }
        cur = dir.parent();
    }
    if let Some(reason) = root_meta_problem(meta.uid(), meta.mode()) {
        problems.push(format!("executable {} {}", resolved.display(), reason));
    }
    if !problems.is_empty() {
        return Err(format!(
            "refusing to run external UI {} as root: {}; running a user-writable or group/world-writable external UI as root is unsafe. Run pacbolt as an unprivileged user instead, or install a root-owned UI under /usr/share/pacbolt/uis/.",
            resolved.display(),
            problems.join("; ")
        ));
    }
    Ok(resolved)
}

pub fn validate_record_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("UI trace path must not be empty".to_string());
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() {
            return Err(format!(
                "UI trace path {} exists and is not a regular file",
                path.display()
            ));
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err(format!(
                "UI trace parent directory does not exist: {}",
                parent.display()
            ));
        }
    }
    Ok(())
}

pub struct TraceRecorder {
    out: Mutex<std::io::BufWriter<fs::File>>,
}

impl TraceRecorder {
    pub fn create(path: &Path) -> Result<Self, String> {
        validate_record_path(path)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("open UI trace {}: {}", path.display(), e))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat UI trace {}: {}", path.display(), e))?;
        if !meta.is_file() {
            return Err(format!("UI trace {} is not a regular file", path.display()));
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod UI trace {} to 0600: {}", path.display(), e))?;
        Ok(Self {
            out: Mutex::new(std::io::BufWriter::new(file)),
        })
    }

    pub fn record(&self, ev: &UiEvent) {
        let Ok(mut line) = serde_json::to_string(ev) else {
            return;
        };
        line.push('\n');
        let mut out = self.out.lock().unwrap();
        if let Err(e) = out.write_all(line.as_bytes()) {
            eprintln!("warning: write UI trace: {}", e);
        }
        if matches!(ev, UiEvent::Finish { .. }) {
            let _ = out.flush();
        }
    }

    pub fn flush(&self) {
        let _ = self.out.lock().unwrap().flush();
    }
}

impl Drop for TraceRecorder {
    fn drop(&mut self) {
        let _ = self.out.lock().unwrap().flush();
    }
}

pub struct NdjsonSink {
    out: Mutex<Box<dyn Write + Send>>,
}

impl NdjsonSink {
    pub fn stdout() -> Self {
        Self {
            out: Mutex::new(Box::new(std::io::stdout())),
        }
    }

    #[allow(dead_code)]
    pub fn new_with(writer: Box<dyn Write + Send>) -> Self {
        Self {
            out: Mutex::new(writer),
        }
    }

    pub fn emit(&self, ev: &UiEvent) {
        let Ok(mut line) = serde_json::to_string(ev) else {
            return;
        };
        line.push('\n');
        let mut out = self.out.lock().unwrap();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }
}

#[derive(Default)]
struct FlagState {
    suspended_ack: bool,
    exit_hold: bool,
    disconnected: bool,
}

struct SessionFlags {
    state: Mutex<FlagState>,
    cv: Condvar,
}

impl SessionFlags {
    fn new() -> Self {
        Self {
            state: Mutex::new(FlagState::default()),
            cv: Condvar::new(),
        }
    }

    fn mark_disconnected(&self) {
        let mut st = self.state.lock().unwrap();
        st.disconnected = true;
        self.cv.notify_all();
    }

    fn is_disconnected(&self) -> bool {
        self.state.lock().unwrap().disconnected
    }
}

pub struct ExternalUiSession {
    dir: PathBuf,
    sock_path: PathBuf,
    tx: Mutex<Option<mpsc::SyncSender<UiEvent>>>,
    stream: Mutex<Option<UnixStream>>,
    child: Mutex<Option<Child>>,
    pgid: libc::pid_t,
    reaped: AtomicBool,
    exit_code: Mutex<Option<i32>>,
    flags: Arc<SessionFlags>,
    shutdown_flag: Arc<AtomicBool>,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
    cancel: Cancel,
    shutdown_done: Mutex<bool>,
    tty_fd: libc::c_int,
    orig_pgrp: Option<libc::pid_t>,
}

static UI_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_SESSION_DIR_NAME_LEN: usize = 59;

fn ui_base_fits(path: &Path) -> bool {
    path.is_absolute()
        && path.to_string_lossy().len() + 1 + MAX_SESSION_DIR_NAME_LEN + 1 + "ui.sock".len() < 104
}

fn runtime_ui_base(euid: u32) -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(dir);
        if ui_base_fits(&path) {
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.file_type().is_dir() && meta.uid() == euid && meta.mode() & 0o077 == 0 {
                    return path;
                }
            }
        }
    }
    let fallback = std::env::temp_dir();
    let fallback_ok = if euid == 0 {
        ui_base_fits(&fallback)
            && match fs::symlink_metadata(&fallback) {
                Ok(meta) => {
                    meta.file_type().is_dir()
                        && meta.uid() == 0
                        && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0)
                }
                Err(_) => false,
            }
    } else {
        ui_base_fits(&fallback)
    };
    if fallback_ok {
        fallback
    } else {
        PathBuf::from("/tmp")
    }
}

fn create_private_session_dir(base: &Path) -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    for _ in 0..64 {
        let n = UI_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("pacbolt-ui-{}-{:x}-{}", pid, nanos, n));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                if let Err(e) = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)) {
                    let _ = fs::remove_dir(&dir);
                    return Err(format!("chmod private UI dir {}: {}", dir.display(), e));
                }
                let euid = unsafe { libc::geteuid() };
                let meta = match fs::symlink_metadata(&dir) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = fs::remove_dir(&dir);
                        return Err(format!("stat private UI dir {}: {}", dir.display(), e));
                    }
                };
                if !meta.file_type().is_dir() || meta.uid() != euid || meta.mode() & 0o077 != 0 {
                    let _ = fs::remove_dir(&dir);
                    return Err(format!(
                        "private UI dir {} has unsafe owner/mode (uid={}, mode={:04o})",
                        dir.display(),
                        meta.uid(),
                        meta.mode() & 0o7777
                    ));
                }
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "create private UI dir under {}: {}",
                    base.display(),
                    e
                ))
            }
        }
    }
    Err(format!(
        "failed to create a unique private UI dir under {}",
        base.display()
    ))
}

static TTY_PGRP_LOCK: Mutex<()> = Mutex::new(());

fn set_tty_pgrp(tty_fd: libc::c_int, pgrp: libc::pid_t) -> bool {
    if tty_fd < 0 || pgrp <= 1 {
        return false;
    }
    let _guard = TTY_PGRP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        let mut new: libc::sigaction = std::mem::zeroed();
        new.sa_sigaction = libc::SIG_IGN;
        new.sa_flags = 0;
        libc::sigemptyset(&mut new.sa_mask);
        if libc::sigaction(libc::SIGTTOU, &new, &mut old) != 0 {
            return false;
        }
        let rc = libc::tcsetpgrp(tty_fd, pgrp);
        let _ = libc::sigaction(libc::SIGTTOU, &old, std::ptr::null_mut());
        rc == 0
    }
}

struct TtyForeground {
    tty_fd: libc::c_int,
    orig_pgrp: Option<libc::pid_t>,
    restore_on_drop: bool,
}

impl TtyForeground {
    fn detect(child_pgid: libc::pid_t) -> Self {
        let tty_fd = libc::STDIN_FILENO;
        let mut orig_pgrp = None;
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 0 && libc::isatty(libc::STDOUT_FILENO) != 0 {
                let fg = libc::tcgetpgrp(tty_fd);
                if fg > 1 && fg == libc::getpgrp() {
                    orig_pgrp = Some(fg);
                }
            }
        }
        let guard = Self {
            tty_fd,
            orig_pgrp,
            restore_on_drop: true,
        };
        if guard.orig_pgrp.is_some() {
            let _ = set_tty_pgrp(tty_fd, child_pgid);
        }
        guard
    }

    fn restore(&self) {
        if let Some(orig) = self.orig_pgrp {
            let _ = set_tty_pgrp(self.tty_fd, orig);
        }
    }

    fn disarm(&mut self) {
        self.restore_on_drop = false;
    }
}

impl Drop for TtyForeground {
    fn drop(&mut self) {
        if self.restore_on_drop {
            self.restore();
        }
    }
}

fn signal_process_group(pgid: libc::pid_t, sig: libc::c_int) {
    if pgid > 1 {
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
}

fn kill_and_reap_for_cleanup(
    child: &mut Child,
    pgid: libc::pid_t,
    allow_signal: bool,
) -> Option<i32> {
    match child.try_wait() {
        Ok(Some(status)) => return status.code(),
        Ok(None) => {}
        Err(_) => return None,
    }
    if !allow_signal {
        return None;
    }
    signal_process_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_millis(200);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    signal_process_group(pgid, libc::SIGKILL);
    match child.wait() {
        Ok(status) => status.code(),
        Err(_) => None,
    }
}

impl ExternalUiSession {
    pub fn start(name: &str, exec_path: &Path, cancel: &Cancel) -> Result<Self, String> {
        if cancel.is_cancelled() {
            return Err("external UI startup canceled".to_string());
        }
        let euid = unsafe { libc::geteuid() };
        let base = runtime_ui_base(euid);
        let dir = create_private_session_dir(&base)?;
        let sock_path = dir.join("ui.sock");
        if sock_path.to_string_lossy().len() >= 104 {
            let _ = fs::remove_dir(&dir);
            return Err(format!(
                "external UI socket path {} is too long (max 104 bytes)",
                sock_path.display()
            ));
        }
        let listener = match UnixListener::bind(&sock_path) {
            Ok(l) => l,
            Err(e) => {
                let _ = fs::remove_dir(&dir);
                return Err(format!(
                    "bind external UI socket {}: {}",
                    sock_path.display(),
                    e
                ));
            }
        };
        if let Err(e) = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&sock_path);
            let _ = fs::remove_dir(&dir);
            return Err(format!(
                "chmod external UI socket {}: {}",
                sock_path.display(),
                e
            ));
        }
        if let Err(e) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(&sock_path);
            let _ = fs::remove_dir(&dir);
            return Err(format!("nonblocking UI socket: {}", e));
        }

        let mut cmd = Command::new(exec_path);
        cmd.env("PACBOLT_UI_SOCK", &sock_path)
            .env("PACBOLT_UI_PROTO", PROTOCOL_VERSION.to_string())
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if euid == 0 {
            cmd.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/bin");
            for (key, _) in std::env::vars_os() {
                let key_str = key.to_string_lossy();
                if key_str.starts_with("LD_")
                    || key_str.starts_with("PYTHON")
                    || key_str == "ENV"
                    || key_str == "BASH_ENV"
                {
                    cmd.env_remove(&key);
                }
            }
        }
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_file(&sock_path);
                let _ = fs::remove_dir(&dir);
                return Err(format!(
                    "spawn external UI {:?} ({}): {}",
                    name,
                    exec_path.display(),
                    e
                ));
            }
        };
        let pgid = child.id() as libc::pid_t;
        unsafe {
            let _ = libc::setpgid(pgid, pgid);
        }
        let mut tty_fg = TtyForeground::detect(pgid);

        let accept_deadline = Instant::now() + UI_ACCEPT_TIMEOUT;
        let stream = loop {
            if cancel.is_cancelled() {
                let _ = kill_and_reap_for_cleanup(&mut child, pgid, true);
                drop(listener);
                let _ = fs::remove_file(&sock_path);
                let _ = fs::remove_dir(&dir);
                return Err("external UI startup canceled".to_string());
            }
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = kill_and_reap_for_cleanup(&mut child, pgid, true);
                    drop(listener);
                    let _ = fs::remove_file(&sock_path);
                    let _ = fs::remove_dir(&dir);
                    return Err(format!("accept external UI connection: {}", e));
                }
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    drop(listener);
                    let _ = fs::remove_file(&sock_path);
                    let _ = fs::remove_dir(&dir);
                    return Err(format!(
                        "external UI {:?} exited before connecting (status {})",
                        name, status
                    ));
                }
                Ok(None) => {}
                Err(e) => {
                    // Unsafe to signal an unknown child state (e.g. ECHILD): skip kill(-pgid).
                    drop(listener);
                    let _ = fs::remove_file(&sock_path);
                    let _ = fs::remove_dir(&dir);
                    return Err(format!("external UI {:?} wait failed: {}", name, e));
                }
            }
            if Instant::now() >= accept_deadline {
                let _ = kill_and_reap_for_cleanup(&mut child, pgid, true);
                drop(listener);
                let _ = fs::remove_file(&sock_path);
                let _ = fs::remove_dir(&dir);
                return Err(format!(
                    "external UI {:?} did not connect to {} within {}s",
                    name,
                    sock_path.display(),
                    UI_ACCEPT_TIMEOUT.as_secs()
                ));
            }
            thread::sleep(UI_ACCEPT_POLL);
        };
        drop(listener);

        if let Err(e) = stream.set_nonblocking(false) {
            let _ = kill_and_reap_for_cleanup(&mut child, pgid, true);
            let _ = fs::remove_file(&sock_path);
            let _ = fs::remove_dir(&dir);
            return Err(format!("configure external UI socket: {}", e));
        }
        let mut writer_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                let _ = kill_and_reap_for_cleanup(&mut child, pgid, true);
                let _ = fs::remove_file(&sock_path);
                let _ = fs::remove_dir(&dir);
                return Err(format!("clone external UI writer socket: {}", e));
            }
        };
        let mut reader_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                let _ = kill_and_reap_for_cleanup(&mut child, pgid, true);
                let _ = fs::remove_file(&sock_path);
                let _ = fs::remove_dir(&dir);
                return Err(format!("clone external UI reader socket: {}", e));
            }
        };
        let _ = writer_stream.set_write_timeout(Some(Duration::from_millis(200)));
        let _ = reader_stream.set_read_timeout(Some(Duration::from_millis(50)));

        let flags = Arc::new(SessionFlags::new());
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel::<UiEvent>(WRITER_QUEUE_CAP);

        let writer_flags = flags.clone();
        let writer_shutdown = shutdown_flag.clone();
        let writer_handle = thread::spawn(move || {
            loop {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(ev) => {
                        let Ok(mut line) = serde_json::to_string(&ev) else {
                            continue;
                        };
                        line.push('\n');
                        let res = writer_stream
                            .write_all(line.as_bytes())
                            .and_then(|_| writer_stream.flush());
                        if res.is_err() {
                            let _ = writer_stream.shutdown(std::net::Shutdown::Both);
                            writer_flags.mark_disconnected();
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if writer_shutdown.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            if writer_stream.flush().is_err() {
                let _ = writer_stream.shutdown(std::net::Shutdown::Both);
                writer_flags.mark_disconnected();
            }
        });

        let reader_flags = flags.clone();
        let reader_shutdown = shutdown_flag.clone();
        let reader_cancel = cancel.clone();
        let reader_handle = thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut discard = false;
            let mut chunk = [0u8; 4096];
            loop {
                if reader_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                match reader_stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        for &b in &chunk[..n] {
                            if b == b'\n' {
                                if discard {
                                    discard = false;
                                    buf.clear();
                                    continue;
                                }
                                let line = String::from_utf8_lossy(&buf);
                                process_ui_command_line(&line, &reader_cancel, &reader_flags);
                                buf.clear();
                            } else if b == b'\r' {
                                if !discard && buf.len() < MAX_LINE_BYTES {
                                    buf.push(b);
                                } else if !discard {
                                    discard = true;
                                    buf.clear();
                                }
                            } else if !discard {
                                if buf.len() >= MAX_LINE_BYTES {
                                    discard = true;
                                    buf.clear();
                                } else {
                                    buf.push(b);
                                }
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => break,
                }
            }
            reader_flags.mark_disconnected();
        });

        let tty_fd = tty_fg.tty_fd;
        let orig_pgrp = tty_fg.orig_pgrp;
        tty_fg.disarm();
        Ok(Self {
            dir,
            sock_path,
            tx: Mutex::new(Some(tx)),
            stream: Mutex::new(Some(stream)),
            child: Mutex::new(Some(child)),
            pgid,
            reaped: AtomicBool::new(false),
            exit_code: Mutex::new(None),
            flags,
            shutdown_flag,
            writer_thread: Mutex::new(Some(writer_handle)),
            reader_thread: Mutex::new(Some(reader_handle)),
            cancel: cancel.clone(),
            shutdown_done: Mutex::new(false),
            tty_fd,
            orig_pgrp,
        })
    }

    #[allow(dead_code)]
    pub fn socket_path(&self) -> &Path {
        &self.sock_path
    }

    #[allow(dead_code)]
    pub fn session_dir(&self) -> &Path {
        &self.dir
    }

    #[allow(dead_code)]
    pub fn exit_code(&self) -> Option<i32> {
        *self.exit_code.lock().unwrap()
    }

    pub fn send(&self, ev: UiEvent) -> bool {
        if self.shutdown_flag.load(Ordering::SeqCst) || self.flags.is_disconnected() {
            return false;
        }
        let tx = self.tx.lock().unwrap().clone();
        let Some(tx) = tx else {
            return false;
        };
        let transient = matches!(
            ev,
            UiEvent::Telemetry { .. } | UiEvent::Log { .. } | UiEvent::NodeUpdate { .. }
        );
        if transient {
            match tx.try_send(ev) {
                Ok(()) => true,
                Err(mpsc::TrySendError::Full(_)) => false,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.flags.mark_disconnected();
                    false
                }
            }
        } else {
            match tx.send(ev) {
                Ok(()) => true,
                Err(_) => {
                    self.flags.mark_disconnected();
                    false
                }
            }
        }
    }

    pub fn suspend(&self, banner: &str, ts_ms: u64, timeout: Duration) {
        {
            let mut st = self.flags.state.lock().unwrap();
            st.suspended_ack = false;
        }
        if !self.send(UiEvent::Suspend {
            banner: banner.to_string(),
            ts_ms,
        }) {
            self.restore_tty_foreground();
            return;
        }
        let deadline = Instant::now() + timeout;
        let mut st = self.flags.state.lock().unwrap();
        loop {
            if st.suspended_ack
                || st.disconnected
                || self.cancel.is_cancelled()
                || self.shutdown_flag.load(Ordering::SeqCst)
            {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, _) = self
                .flags
                .cv
                .wait_timeout(st, remaining.min(Duration::from_millis(100)))
                .unwrap();
            st = guard;
        }
        drop(st);
        self.restore_tty_foreground();
    }

    fn is_reaped(&self) -> bool {
        self.reaped.load(Ordering::SeqCst)
    }

    fn session_alive(&self) -> bool {
        !self.shutdown_flag.load(Ordering::SeqCst)
            && !self.flags.is_disconnected()
            && !self.is_reaped()
            && !self.cancel.is_cancelled()
    }

    pub fn resume(&self, ts_ms: u64) {
        if self.session_alive() {
            self.hand_tty_to_child();
        }
        if !self.send(UiEvent::Resume { ts_ms }) {
            self.restore_tty_foreground();
        }
    }

    pub fn finish(&self, ev: UiEvent, hold: bool) {
        if hold {
            let mut st = self.flags.state.lock().unwrap();
            st.exit_hold = false;
        }
        if self.session_alive() {
            self.hand_tty_to_child();
        }
        if !self.send(ev) {
            self.restore_tty_foreground();
            return;
        }
        if !hold {
            return;
        }
        let mut st = self.flags.state.lock().unwrap();
        loop {
            if st.exit_hold
                || st.disconnected
                || self.cancel.is_cancelled()
                || self.shutdown_flag.load(Ordering::SeqCst)
            {
                break;
            }
            let (guard, _) = self
                .flags
                .cv
                .wait_timeout(st, Duration::from_millis(100))
                .unwrap();
            st = guard;
        }
    }

    fn record_exit(&self, status: std::process::ExitStatus) {
        self.reaped.store(true, Ordering::SeqCst);
        *self.exit_code.lock().unwrap() = Some(status.code().unwrap_or(1));
    }

    fn signal_group(&self, sig: libc::c_int) {
        if self.reaped.load(Ordering::SeqCst) || self.pgid <= 1 {
            return;
        }
        signal_process_group(self.pgid, sig);
    }

    fn restore_tty_foreground(&self) {
        if let Some(orig) = self.orig_pgrp {
            let _ = set_tty_pgrp(self.tty_fd, orig);
        }
    }

    fn hand_tty_to_child(&self) {
        if self.orig_pgrp.is_some() && self.pgid > 1 {
            let _ = set_tty_pgrp(self.tty_fd, self.pgid);
        }
    }

    pub fn shutdown(&self) {
        let mut done = self.shutdown_done.lock().unwrap();
        if *done {
            return;
        }
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.tx.lock().unwrap().take();
        if self.cancel.is_cancelled() {
            if let Some(stream) = self.stream.lock().unwrap().as_ref() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        if let Some(h) = self.writer_thread.lock().unwrap().take() {
            if h.thread().id() != thread::current().id() {
                let _ = h.join();
            }
        }
        if let Some(stream) = self.stream.lock().unwrap().take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(h) = self.reader_thread.lock().unwrap().take() {
            if h.thread().id() != thread::current().id() {
                let _ = h.join();
            }
        }

        let mut child_guard = self.child.lock().unwrap();
        if let Some(child) = child_guard.as_mut() {
            let mut reaped_now = self.reaped.load(Ordering::SeqCst);
            let mut unsafe_to_signal = false;
            if !reaped_now {
                let deadline = Instant::now() + Duration::from_millis(1500);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            self.record_exit(status);
                            reaped_now = true;
                            break;
                        }
                        Ok(None) => {}
                        Err(_) => {
                            unsafe_to_signal = true;
                            break;
                        }
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            if !reaped_now && !unsafe_to_signal {
                self.signal_group(libc::SIGTERM);
                let deadline = Instant::now() + Duration::from_millis(500);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            self.record_exit(status);
                            reaped_now = true;
                            break;
                        }
                        Ok(None) => {}
                        Err(_) => {
                            unsafe_to_signal = true;
                            break;
                        }
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
            if !reaped_now && !unsafe_to_signal {
                self.signal_group(libc::SIGKILL);
                if let Ok(status) = child.wait() {
                    self.record_exit(status);
                }
            }
        }
        drop(child_guard);
        self.restore_tty_foreground();
        let _ = fs::remove_file(&self.sock_path);
        let _ = fs::remove_dir(&self.dir);
        *done = true;
    }
}

impl Drop for ExternalUiSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn process_ui_command_line(line: &str, cancel: &Cancel, flags: &SessionFlags) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let Ok(cmd) = serde_json::from_str::<UiCommand>(trimmed) else {
        return;
    };
    match cmd {
        UiCommand::Cancel => {
            cancel.cancel();
            let _guard = flags.state.lock().unwrap();
            flags.cv.notify_all();
        }
        UiCommand::Suspended => {
            let mut st = flags.state.lock().unwrap();
            st.suspended_ack = true;
            flags.cv.notify_all();
        }
        UiCommand::ExitHold => {
            let mut st = flags.state.lock().unwrap();
            st.exit_hold = true;
            flags.cv.notify_all();
        }
    }
}

pub fn demo_events() -> Vec<UiEvent> {
    vec![
        UiEvent::Hello {
            proto: PROTOCOL_VERSION,
            app: "pacbolt".to_string(),
            version: crate::VERSION.to_string(),
            title: "pacbolt update".to_string(),
            ts_ms: 0,
        },
        UiEvent::NodeAdd {
            id: "sync".to_string(),
            parent_id: None,
            tag: "[sync]".to_string(),
            label: "isolated DB sync".to_string(),
            accent: "cyan".to_string(),
            status: "running".to_string(),
            detail: "fakeroot pacman -Sy --disable-sandbox...".to_string(),
            after_id: None,
            ts_ms: 120,
        },
        UiEvent::NodeStart {
            id: "sync".to_string(),
            detail: "syncing core, extra, multilib...".to_string(),
            ts_ms: 180,
        },
        UiEvent::NodeFinish {
            id: "sync".to_string(),
            status: "done".to_string(),
            detail: "6 repo(s) synced cleanly".to_string(),
            ts_ms: 640,
        },
        UiEvent::NodeAdd {
            id: "fetch".to_string(),
            parent_id: None,
            tag: "[fetch]".to_string(),
            label: "official downloads".to_string(),
            accent: "cyan".to_string(),
            status: "running".to_string(),
            detail: "0/14 pkgs · starting mirrors...".to_string(),
            after_id: None,
            ts_ms: 700,
        },
        UiEvent::NodeAdd {
            id: "fetch:pkg:0".to_string(),
            parent_id: Some("fetch".to_string()),
            tag: "[pkg]".to_string(),
            label: "linux-6.12.2".to_string(),
            accent: "cyan".to_string(),
            status: "running".to_string(),
            detail: String::new(),
            after_id: None,
            ts_ms: 760,
        },
        UiEvent::NodeAdd {
            id: "fetch:pkg:0:try1".to_string(),
            parent_id: Some("fetch:pkg:0".to_string()),
            tag: "[try 1]".to_string(),
            label: "geo.mirror.pkgbuild.com".to_string(),
            accent: "amber".to_string(),
            status: "running".to_string(),
            detail: "HTTP 206 resume from 48.0 MiB".to_string(),
            after_id: None,
            ts_ms: 800,
        },
        UiEvent::Telemetry {
            ts_ms: 1100,
            total_pkgs: 14,
            done_pkgs: 2,
            cached_pkgs: 1,
            bytes_done: 48 * 1024 * 1024,
            bytes_total: 390 * 1024 * 1024,
            speed_bps: 4_200_000,
            active_conns: 4,
            mirrors: vec![
                MirrorProto {
                    host: "geo.mirror.pkgbuild.com".to_string(),
                    status: "active".to_string(),
                    speed_bps: 2_600_000,
                    active: true,
                    failures: 0,
                    done: 1,
                },
                MirrorProto {
                    host: "mirror.rackspace.com".to_string(),
                    status: "active".to_string(),
                    speed_bps: 1_600_000,
                    active: true,
                    failures: 0,
                    done: 1,
                },
                MirrorProto {
                    host: "mirror.leaseweb.net".to_string(),
                    status: "cooldown".to_string(),
                    speed_bps: 0,
                    active: false,
                    failures: 2,
                    done: 0,
                },
            ],
            fetch_active: Some(true),
            aur_outdated: Some(1),
            active_workers: Some(4),
            aur_done: None,
            aur_total: None,
            aur_layer_cur: None,
            aur_layer_total: None,
            aur_failed: None,
            aur_skipped: None,
            ledger_note: None,
        },
        UiEvent::Log {
            id: "fetch".to_string(),
            line: "==> [pacman] Downloading into /var/cache/pacman/pkg".to_string(),
            ts_ms: 1150,
        },
        UiEvent::NodeAdd {
            id: "fetch:pkg:0:sig".to_string(),
            parent_id: Some("fetch:pkg:0".to_string()),
            tag: "[sig]".to_string(),
            label: "linux-6.12.2.sig".to_string(),
            accent: "green".to_string(),
            status: "done".to_string(),
            detail: "signature verified".to_string(),
            after_id: None,
            ts_ms: 1320,
        },
        UiEvent::NodeFinish {
            id: "fetch:pkg:0:try1".to_string(),
            status: "done".to_string(),
            detail: "128.0 MiB in 1.4s (91.4 MiB/s)".to_string(),
            ts_ms: 1450,
        },
        UiEvent::NodeFinish {
            id: "fetch:pkg:0".to_string(),
            status: "done".to_string(),
            detail: "downloaded 128.0 MiB".to_string(),
            ts_ms: 1470,
        },
        UiEvent::NodeAdd {
            id: "fetch:pkg:1".to_string(),
            parent_id: Some("fetch".to_string()),
            tag: "[cache]".to_string(),
            label: "mesa-25.0.1".to_string(),
            accent: "amber".to_string(),
            status: "done".to_string(),
            detail: "cached · 42.1 MiB".to_string(),
            after_id: None,
            ts_ms: 1500,
        },
        UiEvent::NodeCollapse {
            id: "fetch:pkg:1".to_string(),
            collapsed: true,
            ts_ms: 1520,
        },
        UiEvent::Telemetry {
            ts_ms: 1900,
            total_pkgs: 14,
            done_pkgs: 7,
            cached_pkgs: 3,
            bytes_done: 214 * 1024 * 1024,
            bytes_total: 390 * 1024 * 1024,
            speed_bps: 12_600_000,
            active_conns: 4,
            mirrors: vec![
                MirrorProto {
                    host: "geo.mirror.pkgbuild.com".to_string(),
                    status: "active".to_string(),
                    speed_bps: 7_800_000,
                    active: true,
                    failures: 0,
                    done: 4,
                },
                MirrorProto {
                    host: "mirror.rackspace.com".to_string(),
                    status: "active".to_string(),
                    speed_bps: 4_800_000,
                    active: true,
                    failures: 0,
                    done: 3,
                },
            ],
            fetch_active: Some(true),
            aur_outdated: Some(1),
            active_workers: Some(4),
            aur_done: None,
            aur_total: None,
            aur_layer_cur: None,
            aur_layer_total: None,
            aur_failed: None,
            aur_skipped: None,
            ledger_note: None,
        },
        UiEvent::NodeUpdate {
            id: "fetch".to_string(),
            detail: Some("7/14 pkgs (50.0%) · 214.0/390.0 MiB · 12.02 MiB/s".to_string()),
            accent: None,
            speed_bps: Some(12_600_000),
            ts_ms: 1900,
        },
        UiEvent::Telemetry {
            ts_ms: 2400,
            total_pkgs: 14,
            done_pkgs: 14,
            cached_pkgs: 4,
            bytes_done: 390 * 1024 * 1024,
            bytes_total: 390 * 1024 * 1024,
            speed_bps: 25_200_000,
            active_conns: 2,
            mirrors: vec![MirrorProto {
                host: "geo.mirror.pkgbuild.com".to_string(),
                status: "active".to_string(),
                speed_bps: 12_400_000,
                active: true,
                failures: 0,
                done: 10,
            }],
            fetch_active: Some(true),
            aur_outdated: Some(1),
            active_workers: Some(2),
            aur_done: None,
            aur_total: None,
            aur_layer_cur: None,
            aur_layer_total: None,
            aur_failed: None,
            aur_skipped: None,
            ledger_note: None,
        },
        UiEvent::NodeFinish {
            id: "fetch".to_string(),
            status: "done".to_string(),
            detail: "14/14 pkgs · 4 cached · 390.0 MiB".to_string(),
            ts_ms: 2480,
        },
        UiEvent::Telemetry {
            ts_ms: 2500,
            total_pkgs: 14,
            done_pkgs: 14,
            cached_pkgs: 4,
            bytes_done: 390 * 1024 * 1024,
            bytes_total: 390 * 1024 * 1024,
            speed_bps: 0,
            active_conns: 0,
            mirrors: vec![],
            fetch_active: Some(false),
            aur_outdated: Some(1),
            active_workers: Some(0),
            aur_done: None,
            aur_total: None,
            aur_layer_cur: None,
            aur_layer_total: None,
            aur_failed: None,
            aur_skipped: None,
            ledger_note: None,
        },
        UiEvent::NodeAdd {
            id: "syu".to_string(),
            parent_id: None,
            tag: "[syu]".to_string(),
            label: "sudo pacman -Syu --needed".to_string(),
            accent: "orange".to_string(),
            status: "running".to_string(),
            detail: "awaiting interactive sudo pacman -Syu...".to_string(),
            after_id: None,
            ts_ms: 2600,
        },
        UiEvent::NodeStart {
            id: "syu".to_string(),
            detail: "sudo pacman -Syu --needed".to_string(),
            ts_ms: 2620,
        },
        UiEvent::Suspend {
            banner: "[pacman] Running interactive sudo pacman -Syu --needed...".to_string(),
            ts_ms: 2650,
        },
        UiEvent::Resume { ts_ms: 3400 },
        UiEvent::NodeAdd {
            id: "alpm:linux".to_string(),
            parent_id: Some("syu".to_string()),
            tag: "[alpm]".to_string(),
            label: "linux 6.12.1-1 -> 6.12.2-1".to_string(),
            accent: "orange".to_string(),
            status: "done".to_string(),
            detail: "upgrade · 136.0 MiB".to_string(),
            after_id: Some("syu".to_string()),
            ts_ms: 3410,
        },
        UiEvent::NodeAdd {
            id: "hook:mkinitcpio".to_string(),
            parent_id: Some("syu".to_string()),
            tag: "[hook]".to_string(),
            label: "mkinitcpio".to_string(),
            accent: "orange".to_string(),
            status: "done".to_string(),
            detail: "initcpio · 1.2s".to_string(),
            after_id: Some("syu".to_string()),
            ts_ms: 3420,
        },
        UiEvent::NodeFinish {
            id: "syu".to_string(),
            status: "done".to_string(),
            detail: "3 pkg(s) upgraded · 1 hook".to_string(),
            ts_ms: 3500,
        },
        UiEvent::NodeAdd {
            id: "aur-check".to_string(),
            parent_id: None,
            tag: "[aur-check]".to_string(),
            label: "AUR precheck".to_string(),
            accent: "magenta".to_string(),
            status: "running".to_string(),
            detail: "1 foreign · 1 outdated".to_string(),
            after_id: None,
            ts_ms: 3600,
        },
        UiEvent::NodeFinish {
            id: "aur-check".to_string(),
            status: "done".to_string(),
            detail: "1 foreign · 1 outdated".to_string(),
            ts_ms: 3680,
        },
        UiEvent::NodeAdd {
            id: "aur-pkg:paru-bin".to_string(),
            parent_id: None,
            tag: "[L1:aur]".to_string(),
            label: "paru-bin 2.0.1→2.1.0".to_string(),
            accent: "magenta".to_string(),
            status: "running".to_string(),
            detail: String::new(),
            after_id: None,
            ts_ms: 3800,
        },
        UiEvent::NodeStart {
            id: "aur-pkg:paru-bin".to_string(),
            detail: "verifysource · fetching & verifying sources...".to_string(),
            ts_ms: 3850,
        },
        UiEvent::NodeUpdate {
            id: "aur-pkg:paru-bin".to_string(),
            detail: Some("verifysource · validating checksums".to_string()),
            accent: Some("amber".to_string()),
            speed_bps: None,
            ts_ms: 4100,
        },
        UiEvent::NodeStart {
            id: "aur-pkg:paru-bin".to_string(),
            detail: "build · makepkg -j4...".to_string(),
            ts_ms: 4250,
        },
        UiEvent::NodeUpdate {
            id: "aur-pkg:paru-bin".to_string(),
            detail: Some("build() · compiling go sources...".to_string()),
            accent: Some("magenta".to_string()),
            speed_bps: Some(0),
            ts_ms: 4700,
        },
        UiEvent::NodeStart {
            id: "aur-pkg:paru-bin".to_string(),
            detail: "package() · creating .pkg.tar".to_string(),
            ts_ms: 5200,
        },
        UiEvent::Log {
            id: "aur-pkg:paru-bin".to_string(),
            line: "==> Starting build()...".to_string(),
            ts_ms: 5210,
        },
        UiEvent::Log {
            id: "aur-pkg:paru-bin".to_string(),
            line: "==> Finished making: paru-bin 2.1.0-1".to_string(),
            ts_ms: 5600,
        },
        UiEvent::NodeFinish {
            id: "aur-pkg:paru-bin".to_string(),
            status: "done".to_string(),
            detail: "built · 2.3s".to_string(),
            ts_ms: 5700,
        },
        UiEvent::Telemetry {
            ts_ms: 5800,
            total_pkgs: 14,
            done_pkgs: 14,
            cached_pkgs: 4,
            bytes_done: 390 * 1024 * 1024,
            bytes_total: 390 * 1024 * 1024,
            speed_bps: 0,
            active_conns: 0,
            mirrors: vec![],
            fetch_active: Some(false),
            aur_outdated: Some(1),
            active_workers: Some(1),
            aur_done: Some(1),
            aur_total: Some(1),
            aur_layer_cur: Some(1),
            aur_layer_total: Some(1),
            aur_failed: Some(0),
            aur_skipped: Some(0),
            ledger_note: Some(
                "telemetry recorded (latest.jsonl) · inspect with `pacbolt metrics`".to_string(),
            ),
        },
        UiEvent::Finish {
            kind: "complete".to_string(),
            headline: "Upgrade complete · 3 pacman ops · 1 AUR package built".to_string(),
            lines: vec![
                "official: 10 downloaded · 4 cached · 3 ops in 0.9s".to_string(),
                "AUR: 1 built · 0 cached · 0 failed".to_string(),
                "peak download speed 24.0 MiB/s · peak RSS 48.2 MiB".to_string(),
            ],
            exit_code: 0,
            elapsed_ms: 5900,
            peak_speed_mbs: 24.8,
            peak_rss_kib: 49_400,
            ts_ms: 5900,
        },
    ]
}

pub fn load_trace(path: &Path) -> Result<Vec<UiEvent>, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open UI trace {}: {}", path.display(), e))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("stat UI trace {}: {}", path.display(), e))?;
    if !meta.is_file() {
        return Err(format!("UI trace {} is not a regular file", path.display()));
    }
    let mut reader = BufReader::new(file);
    let mut events = Vec::new();
    let mut line_no = 0usize;
    let mut total_bytes = 0u64;
    loop {
        let limit = (MAX_LINE_BYTES + 1) as u64;
        let mut line = Vec::new();
        let read = {
            let mut limited = (&mut reader).take(limit);
            limited
                .read_until(b'\n', &mut line)
                .map_err(|e| format!("{}:{}: read UI trace: {}", path.display(), line_no + 1, e))?
        };
        if read == 0 {
            break;
        }
        line_no += 1;
        total_bytes = total_bytes.saturating_add(read as u64);
        if total_bytes > MAX_TRACE_BYTES {
            return Err(format!(
                "{}:{}: UI trace exceeds maximum size of {} bytes",
                path.display(),
                line_no,
                MAX_TRACE_BYTES
            ));
        }
        if (read as u64) >= limit && !line.ends_with(b"\n") {
            return Err(format!(
                "{}:{}: UI trace line exceeds {} bytes",
                path.display(),
                line_no,
                MAX_LINE_BYTES
            ));
        }
        let line_str = std::str::from_utf8(&line).map_err(|e| {
            format!(
                "{}:{}: invalid UTF-8 in UI trace: {}",
                path.display(),
                line_no,
                e
            )
        })?;
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        if events.len() >= MAX_TRACE_EVENTS {
            return Err(format!(
                "{}:{}: UI trace exceeds maximum of {} events",
                path.display(),
                line_no,
                MAX_TRACE_EVENTS
            ));
        }
        let ev = serde_json::from_str::<UiEvent>(trimmed).map_err(|e| {
            format!(
                "{}:{}: invalid UI event JSON: {}",
                path.display(),
                line_no,
                e
            )
        })?;
        events.push(ev);
    }
    Ok(events)
}

fn sleep_cancelable(cancel: &Cancel, dur: Duration) -> bool {
    let deadline = Instant::now() + dur;
    loop {
        if cancel.is_cancelled() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

fn validate_replay_speed(speed: f64) -> Result<(), String> {
    if !speed.is_finite() || speed < 0.0 {
        return Err(format!(
            "invalid replay speed {:?}: expected a finite value >= 0",
            speed
        ));
    }
    Ok(())
}

#[derive(Default)]
struct AfterSpanInfo {
    after_id: String,
    start_ms: u64,
    tag: String,
    label: String,
    accent: String,
}

#[derive(Default)]
struct BuiltinReplayState {
    done_pkgs: usize,
    cached_pkgs: usize,
    aur_outdated: usize,
    aur_built: usize,
    aur_cached: usize,
    aur_failed: usize,
    bytes_done: u64,
    after_spans: HashMap<String, AfterSpanInfo>,
}

fn build_builtin_outcome(
    kind: &str,
    headline: &str,
    lines: &[String],
    exit_code: i32,
    state: &BuiltinReplayState,
) -> FinishOutcome {
    let failed = kind == "failed" || exit_code != 0;
    let up_to_date = kind == "up_to_date";
    let error = if failed {
        lines
            .iter()
            .find_map(|line| {
                let trimmed = line.trim();
                trimmed
                    .strip_prefix("error:")
                    .or_else(|| trimmed.strip_prefix("Error:"))
                    .map(|rest| rest.trim().to_string())
            })
            .unwrap_or_else(|| headline.trim().to_string())
    } else {
        String::new()
    };
    FinishOutcome {
        success: !failed,
        up_to_date,
        error,
        official_downloaded: state.done_pkgs.saturating_sub(state.cached_pkgs),
        official_cached: state.cached_pkgs,
        bytes_downloaded: state.bytes_done as i64,
        aur_outdated: state.aur_outdated,
        aur_built: state.aur_built,
        aur_cached: state.aur_cached,
        aur_failed: state.aur_failed,
        ..Default::default()
    }
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
fn apply_builtin_event(ui: &UpdateUi, ev: &UiEvent) -> bool {
    let mut state = BuiltinReplayState::default();
    apply_builtin_event_with_state(ui, ev, &mut state)
}

#[allow(clippy::too_many_arguments)]
fn apply_builtin_event_with_state(
    ui: &UpdateUi,
    ev: &UiEvent,
    state: &mut BuiltinReplayState,
) -> bool {
    match ev {
        UiEvent::Hello { .. } => false,
        UiEvent::NodeAdd {
            id,
            parent_id,
            tag,
            label,
            accent,
            status,
            detail,
            after_id,
            ts_ms,
        } => {
            let acc = Accent::parse(accent).unwrap_or(Accent::Cyan);
            let st = NodeStatus::parse(status).unwrap_or(NodeStatus::Queued);
            if let Some(after) = after_id {
                state.after_spans.insert(
                    id.clone(),
                    AfterSpanInfo {
                        after_id: after.clone(),
                        start_ms: *ts_ms,
                        tag: tag.clone(),
                        label: label.clone(),
                        accent: accent.clone(),
                    },
                );
                ui.add_child_span_after(after, id, tag, label, acc, st, *ts_ms, *ts_ms, detail);
                if st == NodeStatus::Running {
                    ui.start_node(id, detail);
                }
            } else if let Some(pid) = parent_id {
                ui.add_child_node(Some(pid), id, tag, label, acc, st);
                if !detail.is_empty() {
                    ui.update_detail(id, detail);
                }
            } else {
                ui.add_node(id, tag, label, acc, st);
                if !detail.is_empty() {
                    ui.update_detail(id, detail);
                }
            }
            false
        }
        UiEvent::NodeStart { id, detail, .. } => {
            ui.start_node(id, detail);
            false
        }
        UiEvent::NodeUpdate {
            id,
            detail,
            accent,
            speed_bps,
            ..
        } => {
            if let Some(d) = detail {
                ui.update_detail(id, d);
            }
            if let Some(a) = accent {
                if let Some(info) = state.after_spans.get_mut(id) {
                    info.accent = a.clone();
                }
                if let Some(acc) = Accent::parse(a) {
                    ui.set_node_accent(id, acc);
                }
            }
            if let Some(bps) = speed_bps {
                ui.record_node_speed(id, *bps);
            }
            false
        }
        UiEvent::NodeFinish {
            id,
            status,
            detail,
            ts_ms,
        } => {
            let st = NodeStatus::parse(status).unwrap_or(NodeStatus::Done);
            if let Some(info) = state.after_spans.remove(id) {
                let acc = Accent::parse(&info.accent).unwrap_or(Accent::Cyan);
                let end_ms = (*ts_ms).max(info.start_ms);
                ui.add_child_span_after(
                    &info.after_id,
                    id,
                    &info.tag,
                    &info.label,
                    acc,
                    st,
                    info.start_ms,
                    end_ms,
                    detail,
                );
            } else {
                ui.finish_node(id, st, detail);
            }
            false
        }
        UiEvent::NodeCollapse { id, collapsed, .. } => {
            ui.set_node_collapsed(id, *collapsed);
            false
        }
        UiEvent::Telemetry {
            total_pkgs,
            done_pkgs,
            cached_pkgs,
            bytes_done,
            bytes_total,
            speed_bps,
            active_conns,
            mirrors,
            fetch_active,
            aur_outdated,
            active_workers,
            aur_done,
            aur_total,
            aur_layer_cur,
            aur_layer_total,
            aur_failed,
            aur_skipped,
            ledger_note,
            ..
        } => {
            state.done_pkgs = *done_pkgs;
            state.cached_pkgs = *cached_pkgs;
            state.bytes_done = *bytes_done;
            if let Some(v) = aur_outdated {
                state.aur_outdated = *v;
            } else if let Some(v) = aur_total {
                state.aur_outdated = *v;
            }
            if let Some(v) = aur_done {
                state.aur_built = *v;
            }
            if let Some(v) = aur_skipped {
                state.aur_cached = *v;
            }
            if let Some(v) = aur_failed {
                state.aur_failed = *v;
            }
            let speed_mbs = *speed_bps as f64 / (1024.0 * 1024.0);
            let live_mirrors: Vec<LiveMirror> = mirrors
                .iter()
                .map(|m| LiveMirror {
                    host: tui::sanitize_display_text(&m.host),
                    custom_repo: None,
                    downloads: m.done,
                    failures: m.failures,
                    ewma_mbs: m.speed_bps as f64 / (1024.0 * 1024.0),
                    cooldown: m.status.eq_ignore_ascii_case("cooldown"),
                })
                .collect();
            let failovers: usize = mirrors.iter().map(|m| m.failures).sum();
            ui.set_download_telemetry(
                *done_pkgs,
                *total_pkgs,
                *cached_pkgs,
                *bytes_done as i64,
                *bytes_total as i64,
                speed_mbs,
                0,
                *active_conns,
                failovers,
                live_mirrors,
            );
            if let Some(false) = fetch_active {
                ui.finish_fetch_telemetry();
            }
            if let Some(v) = aur_outdated {
                ui.set_aur_outdated(*v);
            }
            if let Some(v) = active_workers {
                ui.set_active_workers(*v);
            }
            if aur_done.is_some()
                || aur_total.is_some()
                || aur_failed.is_some()
                || aur_skipped.is_some()
                || aur_layer_cur.is_some()
                || aur_layer_total.is_some()
            {
                ui.set_aur_progress(
                    aur_layer_cur.unwrap_or(0),
                    aur_layer_total.unwrap_or(0),
                    aur_done.unwrap_or(0),
                    aur_skipped.unwrap_or(0),
                    aur_failed.unwrap_or(0),
                    active_workers.unwrap_or(0),
                );
            }
            if let Some(note) = ledger_note {
                ui.set_ledger_note(note);
            }
            false
        }
        UiEvent::Log { id, line, .. } => {
            ui.push_log(id, line);
            false
        }
        UiEvent::Suspend { banner, .. } => {
            ui.suspend(banner);
            false
        }
        UiEvent::Resume { .. } => {
            ui.resume();
            false
        }
        UiEvent::Finish {
            kind,
            headline,
            lines,
            exit_code,
            ..
        } => {
            ui.finish_with_outcome(build_builtin_outcome(
                kind, headline, lines, *exit_code, state,
            ));
            true
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn replay_events(
    events: &[UiEvent],
    cancel: &Cancel,
    mode: UiMode,
    renderer: RendererMode,
    record_path: Option<&Path>,
    speed: f64,
    no_hold: bool,
) -> Result<(), String> {
    validate_replay_speed(speed)?;

    let trace = match record_path {
        Some(p) => Some(TraceRecorder::create(p)?),
        None => None,
    };

    if matches!(mode, UiMode::Builtin) {
        let title = events
            .iter()
            .find_map(|e| match e {
                UiEvent::Hello { title, .. } => Some(title.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "pacbolt ui replay".to_string());
        let interactive = tui::should_enable_tui(false, false);
        let ui = UpdateUi::start_with_config(
            cancel,
            interactive,
            &title,
            UiConfig {
                renderer,
                ui_mode: UiMode::Builtin,
                record_path: None,
            },
        )?;
        ui.set_no_hold(no_hold || !interactive);
        let mut state = BuiltinReplayState::default();
        let mut prev_ts: Option<u64> = None;
        for ev in events {
            if let Some(prev) = prev_ts {
                let delta = ev.ts_ms().saturating_sub(prev);
                if delta > 0 && speed > 0.0 {
                    let secs = ((delta as f64) / 1000.0) / speed;
                    if secs.is_finite()
                        && secs > 0.0
                        && sleep_cancelable(cancel, Duration::from_secs_f64(secs.min(86_400.0)))
                    {
                        break;
                    }
                }
            }
            if cancel.is_cancelled() {
                break;
            }
            if let Some(tr) = &trace {
                tr.record(ev);
            }
            prev_ts = Some(ev.ts_ms());
            if apply_builtin_event_with_state(&ui, ev, &mut state) {
                break;
            }
        }
        if let Some(tr) = &trace {
            tr.flush();
        }
        return Ok(());
    }

    let ndjson = if matches!(mode, UiMode::Ndjson) {
        Some(NdjsonSink::stdout())
    } else {
        None
    };
    let session = match &mode {
        UiMode::External { name, exec_path } => {
            let resolved = validate_external_ui_security(exec_path, unsafe { libc::geteuid() })?;
            Some(ExternalUiSession::start(name, &resolved, cancel)?)
        }
        _ => None,
    };
    let no_hold_env = std::env::var("PACBOLT_NO_HOLD").ok();
    let hold = !no_hold
        && !cancel.is_cancelled()
        && tui::should_enable_tui(false, false)
        && !tui::parse_env_truthy(no_hold_env.as_deref());

    let mut prev_ts: Option<u64> = None;
    for ev in events {
        if let Some(prev) = prev_ts {
            let delta = ev.ts_ms().saturating_sub(prev);
            if delta > 0 && speed > 0.0 {
                let secs = ((delta as f64) / 1000.0) / speed;
                if secs.is_finite()
                    && secs > 0.0
                    && sleep_cancelable(cancel, Duration::from_secs_f64(secs.min(86_400.0)))
                {
                    break;
                }
            }
        }
        if cancel.is_cancelled() {
            break;
        }
        if let Some(tr) = &trace {
            tr.record(ev);
        }
        prev_ts = Some(ev.ts_ms());
        if let Some(sink) = &ndjson {
            sink.emit(ev);
        }
        if let Some(sess) = &session {
            match ev {
                UiEvent::Suspend { banner, .. } => {
                    sess.suspend(banner, ev.ts_ms(), Duration::from_secs(2));
                }
                UiEvent::Resume { .. } => {
                    sess.resume(ev.ts_ms());
                }
                UiEvent::Finish { .. } => {
                    sess.finish(ev.clone(), hold);
                    break;
                }
                _ => {
                    sess.send(ev.clone());
                }
            }
        }
        if matches!(ev, UiEvent::Finish { .. }) {
            break;
        }
    }
    if let Some(tr) = &trace {
        tr.flush();
    }
    if let Some(sess) = &session {
        sess.shutdown();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;
    use std::os::unix::fs::PermissionsExt;

    fn sample_all_events() -> Vec<UiEvent> {
        vec![
            UiEvent::Hello {
                proto: PROTOCOL_VERSION,
                app: "pacbolt".to_string(),
                version: "0.3.0".to_string(),
                title: "pacbolt update".to_string(),
                ts_ms: 0,
            },
            UiEvent::NodeAdd {
                id: "fetch:pkg:0".to_string(),
                parent_id: Some("fetch".to_string()),
                tag: "[pkg]".to_string(),
                label: "linux".to_string(),
                accent: "cyan".to_string(),
                status: "running".to_string(),
                detail: "starting".to_string(),
                after_id: Some("fetch:pkg:anchor".to_string()),
                ts_ms: 10,
            },
            UiEvent::NodeStart {
                id: "fetch:pkg:0".to_string(),
                detail: "downloading".to_string(),
                ts_ms: 20,
            },
            UiEvent::NodeUpdate {
                id: "fetch:pkg:0".to_string(),
                detail: Some("halfway".to_string()),
                accent: Some("amber".to_string()),
                speed_bps: Some(12_345_678),
                ts_ms: 30,
            },
            UiEvent::NodeFinish {
                id: "fetch:pkg:0".to_string(),
                status: "done".to_string(),
                detail: "1.0 MiB".to_string(),
                ts_ms: 40,
            },
            UiEvent::NodeCollapse {
                id: "fetch".to_string(),
                collapsed: true,
                ts_ms: 50,
            },
            UiEvent::Telemetry {
                ts_ms: 60,
                total_pkgs: 14,
                done_pkgs: 7,
                cached_pkgs: 2,
                bytes_done: 1000,
                bytes_total: 2000,
                speed_bps: 4_000_000,
                active_conns: 4,
                mirrors: vec![MirrorProto {
                    host: "geo.mirror.pkgbuild.com".to_string(),
                    status: "active".to_string(),
                    speed_bps: 2_000_000,
                    active: true,
                    failures: 0,
                    done: 4,
                }],
                fetch_active: Some(true),
                aur_outdated: Some(1),
                active_workers: Some(4),
                aur_done: Some(0),
                aur_total: Some(1),
                aur_layer_cur: Some(1),
                aur_layer_total: Some(1),
                aur_failed: Some(0),
                aur_skipped: Some(0),
                ledger_note: Some("recorded".to_string()),
            },
            UiEvent::Log {
                id: "fetch".to_string(),
                line: "==> line".to_string(),
                ts_ms: 70,
            },
            UiEvent::Suspend {
                banner: "==> sudo prompt".to_string(),
                ts_ms: 80,
            },
            UiEvent::Resume { ts_ms: 90 },
            UiEvent::Finish {
                kind: "complete".to_string(),
                headline: "Upgrade complete".to_string(),
                lines: vec!["line one".to_string()],
                exit_code: 0,
                elapsed_ms: 100,
                peak_speed_mbs: 24.8,
                peak_rss_kib: 49_400,
                ts_ms: 100,
            },
        ]
    }

    #[test]
    fn ndjson_round_trip_all_events_and_commands() {
        for ev in sample_all_events() {
            let line = serde_json::to_string(&ev).unwrap();
            assert!(line.contains("\"type\""), "{}", line);
            let parsed: UiEvent = serde_json::from_str(&line).unwrap();
            assert_eq!(parsed, ev);
        }
        for cmd in [UiCommand::Cancel, UiCommand::Suspended, UiCommand::ExitHold] {
            let line = serde_json::to_string(&cmd).unwrap();
            let parsed: UiCommand = serde_json::from_str(&line).unwrap();
            assert_eq!(parsed, cmd);
        }
        assert_eq!(
            serde_json::to_string(&UiCommand::Cancel).unwrap(),
            "{\"type\":\"cancel\"}"
        );
        assert_eq!(
            serde_json::to_string(&UiCommand::Suspended).unwrap(),
            "{\"type\":\"suspended\"}"
        );
        assert_eq!(
            serde_json::to_string(&UiCommand::ExitHold).unwrap(),
            "{\"type\":\"exit_hold\"}"
        );

        let demo = demo_events();
        assert!(demo.windows(2).all(|w| w[0].ts_ms() <= w[1].ts_ms()));
        assert!(demo.iter().any(|e| matches!(e, UiEvent::Hello { .. })));
        assert!(demo.iter().any(|e| matches!(
            e,
            UiEvent::NodeAdd {
                parent_id: Some(_),
                ..
            }
        )));
        assert!(demo.iter().any(|e| matches!(
            e,
            UiEvent::NodeAdd {
                after_id: Some(_),
                ..
            }
        )));
        assert!(demo.iter().any(|e| matches!(e, UiEvent::NodeStart { .. })));
        assert!(demo.iter().any(|e| matches!(
            e,
            UiEvent::NodeUpdate {
                speed_bps: Some(_),
                ..
            }
        )));
        assert!(demo.iter().any(|e| matches!(e, UiEvent::NodeFinish { .. })));
        assert!(demo
            .iter()
            .any(|e| matches!(e, UiEvent::NodeCollapse { .. })));
        assert!(demo
            .iter()
            .any(|e| matches!(e, UiEvent::Telemetry { mirrors, .. } if !mirrors.is_empty())));
        assert!(demo.iter().any(|e| matches!(e, UiEvent::Log { .. })));
        assert!(demo.iter().any(|e| matches!(e, UiEvent::Suspend { .. })));
        assert!(demo.iter().any(|e| matches!(e, UiEvent::Resume { .. })));
        assert!(demo
            .iter()
            .any(|e| matches!(e, UiEvent::Finish { lines, .. } if !lines.is_empty())));
    }

    #[test]
    fn manifest_parser_and_loader() {
        let text = r#"
# comment
name = "mission-control"
version = "0.1.0"
description = "Zero-dep \"NASA\" skin"
command = "run"

[metadata]
ignored = "x"
"#;
        let m = parse_ui_manifest(text);
        assert_eq!(m.name, "mission-control");
        assert_eq!(m.version, "0.1.0");
        assert_eq!(m.description, "Zero-dep \"NASA\" skin");
        assert_eq!(m.command, "run");

        let dir = temp_dir("ui-manifest");
        fs::write(
            dir.join("ui.toml"),
            "name = 'slim'\nversion = 1.2.3\ndescription = plain # trimmed\n",
        )
        .unwrap();
        let loaded = load_ui_manifest(&dir).unwrap();
        assert_eq!(loaded.name, "slim");
        assert_eq!(loaded.version, "1.2.3");
        assert_eq!(loaded.description, "plain");
        assert_eq!(loaded.command, "");

        let section = parse_ui_manifest(
            "name = \"good\"\nversion = \"1\"\n[other]\nname = \"bad\"\nversion = \"9\"\ncommand = \"evil\"\n",
        );
        assert_eq!(section.name, "good");
        assert_eq!(section.version, "1");
        assert_eq!(section.command, "");
        let section_comment =
            parse_ui_manifest("name = \"good\"\n[other] # trailing comment\nname = \"bad\"\n");
        assert_eq!(section_comment.name, "good");
        let quoted_hash = parse_ui_manifest("description = \"a # b\"\n");
        assert_eq!(quoted_hash.description, "a # b");

        let oversized = format!(
            "name = \"big\"\ndescription = \"{}\"\n",
            "x".repeat(70 * 1024)
        );
        fs::write(dir.join("ui.toml"), oversized).unwrap();
        assert!(load_ui_manifest(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_ui_mode_precedence_literals_names_and_paths() {
        assert_eq!(resolve_ui_mode(None, None).unwrap(), UiMode::Builtin);
        assert_eq!(resolve_ui_mode(None, Some("")).unwrap(), UiMode::Builtin);
        assert_eq!(
            resolve_ui_mode(Some("builtin"), None).unwrap(),
            UiMode::Builtin
        );
        assert_eq!(
            resolve_ui_mode(Some("DEFAULT"), None).unwrap(),
            UiMode::Builtin
        );
        assert_eq!(
            resolve_ui_mode(Some("NdJson"), None).unwrap(),
            UiMode::Ndjson
        );
        assert_eq!(resolve_ui_mode(Some("json"), None).unwrap(), UiMode::Ndjson);
        assert_eq!(
            resolve_ui_mode(Some("HEADLESS"), None).unwrap(),
            UiMode::Ndjson
        );
        assert_eq!(
            resolve_ui_mode(Some("ndjson"), Some("builtin")).unwrap(),
            UiMode::Ndjson
        );
        assert_eq!(
            resolve_ui_mode(Some("builtin"), Some("ndjson")).unwrap(),
            UiMode::Builtin
        );
        assert_eq!(
            resolve_ui_mode(None, Some("ndjson")).unwrap(),
            UiMode::Ndjson
        );

        for bad in ["..", "a/b", ".hidden", "", "bad name", "a\0b"] {
            assert!(validate_ui_name(bad).is_err(), "bad={:?}", bad);
        }
        assert!(validate_ui_name("mission-control_1.0").is_ok());
        assert!(resolve_ui_mode(Some(""), None).is_err());
        assert!(resolve_ui_mode(Some("bad name"), None).is_err());
        assert!(resolve_ui_mode(Some("no-such-skin-xyz-123"), None)
            .unwrap_err()
            .contains("unknown UI mode or skin"));

        let dir = temp_dir("ui-resolve-path");
        let script = dir.join("my-ui");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let raw = script.to_string_lossy().into_owned();
        if unsafe { libc::geteuid() } == 0 {
            let err = resolve_ui_mode(Some(&raw), None).unwrap_err();
            assert!(err.contains("as root"), "{}", err);
        } else {
            let mode = resolve_ui_mode(Some(&raw), None).unwrap();
            match mode {
                UiMode::External { exec_path, .. } => {
                    assert_eq!(exec_path, fs::canonicalize(&script).unwrap());
                }
                other => panic!("unexpected mode {:?}", other),
            }
            let plain = dir.join("plain");
            fs::write(&plain, "data").unwrap();
            fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
            let err = resolve_ui_mode(Some(&plain.to_string_lossy()), None).unwrap_err();
            assert!(err.contains("not executable"), "{}", err);
            let err = resolve_ui_mode(Some(&dir.to_string_lossy()), None).unwrap_err();
            assert!(err.contains("not a regular file"), "{}", err);
        }
        let missing = dir.join("missing");
        assert!(resolve_ui_mode(Some(&missing.to_string_lossy()), None).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_ui_security_validation_and_root_safety() {
        let dir = temp_dir("ui-security");
        let script = dir.join("run");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            validate_external_ui_security_with(&script, 1000).unwrap(),
            fs::canonicalize(&script).unwrap()
        );

        let missing = dir.join("missing");
        assert!(validate_external_ui_security_with(&missing, 1000).is_err());

        let err = validate_external_ui_security_with(&dir, 1000).unwrap_err();
        assert!(err.contains("not a regular file"), "{}", err);

        let plain = dir.join("plain");
        fs::write(&plain, "data").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        let err = validate_external_ui_security_with(&plain, 1000).unwrap_err();
        assert!(err.contains("not executable"), "{}", err);

        assert!(root_meta_problem(1000, 0o755)
            .unwrap()
            .contains("owned by uid 1000"));
        assert!(root_meta_problem(0, 0o775)
            .unwrap()
            .contains("group/world-writable"));
        assert!(root_meta_problem(0, 0o666)
            .unwrap()
            .contains("group/world-writable"));
        assert!(root_meta_problem(0, 0o755).is_none());

        let err_root = validate_external_ui_security_with(&script, 0).unwrap_err();
        assert!(err_root.contains("as root"), "{}", err_root);
        assert!(err_root.contains("unsafe"), "{}", err_root);
        assert!(err_root.contains("unprivileged"), "{}", err_root);
        assert!(err_root.contains("/usr/share/pacbolt/uis/"), "{}", err_root);
        if let Ok(meta) = fs::metadata(&dir) {
            if meta.mode() & 0o022 != 0 || meta.uid() != 0 {
                assert!(
                    err_root.contains("ancestor directory"),
                    "expected ancestor directory refusal, got: {}",
                    err_root
                );
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn wait_until<F: FnMut() -> bool>(mut f: F, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if f() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn external_session_round_trip_permissions_protocol_and_cleanup() {
        let dir = temp_dir("ui-session");
        let pidfile = dir.join("helper.pid");
        let script = dir.join("helper.py");
        let pid_repr = format!("{:?}", pidfile.to_string_lossy());
        let body = r#"#!/usr/bin/env python3
import os, socket, sys, json
with open(__PIDFILE__, "w") as f:
    f.write(str(os.getpid()))
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(os.environ["PACBOLT_UI_SOCK"])
f = s.makefile("r", encoding="utf-8")
for line in f:
    line = line.strip()
    if not line:
        continue
    ev = json.loads(line)
    t = ev.get("type")
    if t == "suspend":
        s.sendall(b'{"type":"suspended"}\n')
    elif t == "finish":
        s.sendall(b'{"type":"exit_hold"}\n')
"#
        .replace("__PIDFILE__", &pid_repr);
        write_script(&script, &body);

        let cancel = Cancel::new();
        let session = ExternalUiSession::start("roundtrip", &script, &cancel).unwrap();
        let session_dir = session.session_dir().to_path_buf();
        let sock_path = session.socket_path().to_path_buf();
        let dir_meta = fs::metadata(&session_dir).unwrap();
        assert_eq!(dir_meta.mode() & 0o777, 0o700);
        let sock_meta = fs::symlink_metadata(&sock_path).unwrap();
        assert_eq!(sock_meta.mode() & 0o777, 0o600);
        assert!(sock_path.starts_with(&session_dir));

        session.send(UiEvent::Hello {
            proto: PROTOCOL_VERSION,
            app: "pacbolt".to_string(),
            version: "0.3.0".to_string(),
            title: "test".to_string(),
            ts_ms: 0,
        });
        session.send(UiEvent::NodeAdd {
            id: "sync".to_string(),
            parent_id: None,
            tag: "[sync]".to_string(),
            label: "sync".to_string(),
            accent: "cyan".to_string(),
            status: "running".to_string(),
            detail: "go".to_string(),
            after_id: None,
            ts_ms: 1,
        });
        let started = Instant::now();
        session.suspend("banner test", 111, Duration::from_secs(2));
        assert!(started.elapsed() < Duration::from_millis(1500));
        session.resume(222);
        let finish_ev = UiEvent::Finish {
            kind: "complete".to_string(),
            headline: "done".to_string(),
            lines: vec![],
            exit_code: 0,
            elapsed_ms: 10,
            peak_speed_mbs: 1.0,
            peak_rss_kib: 1000,
            ts_ms: 10,
        };
        let started = Instant::now();
        session.finish(finish_ev, true);
        assert!(started.elapsed() < Duration::from_millis(1500));

        let pid: i32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        session.shutdown();
        session.shutdown();
        assert!(!sock_path.exists());
        assert!(!session_dir.exists());
        assert_eq!(session.exit_code(), Some(0));
        assert!(
            wait_until(
                || unsafe { libc::kill(pid, 0) } != 0,
                Duration::from_secs(2)
            ),
            "helper pid {} still alive",
            pid
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_session_cancel_command_and_oversized_lines() {
        let dir = temp_dir("ui-session-cmd");
        let cancel_script = dir.join("cancel.py");
        write_script(
            &cancel_script,
            "#!/usr/bin/env python3\nimport os, socket, time\ns = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\ns.connect(os.environ['PACBOLT_UI_SOCK'])\ns.sendall(b'{\"type\":\"cancel\"}\\n')\ntime.sleep(0.4)\n",
        );
        let cancel = Cancel::new();
        let session = ExternalUiSession::start("cancel", &cancel_script, &cancel).unwrap();
        assert!(
            wait_until(|| cancel.is_cancelled(), Duration::from_secs(2)),
            "cancel command was not dispatched"
        );
        session.send(UiEvent::Finish {
            kind: "failed".to_string(),
            headline: "cancelled".to_string(),
            lines: vec![],
            exit_code: 1,
            elapsed_ms: 1,
            peak_speed_mbs: 0.0,
            peak_rss_kib: 0,
            ts_ms: 1,
        });
        session.shutdown();

        let big_script = dir.join("big.py");
        write_script(
            &big_script,
            r#"#!/usr/bin/env python3
import os, socket, json
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(os.environ["PACBOLT_UI_SOCK"])
f = s.makefile("r", encoding="utf-8")
for line in f:
    line = line.strip()
    if not line:
        continue
    ev = json.loads(line)
    if ev.get("type") == "suspend":
        s.sendall(b"x" * 70000 + b"\n")
        s.sendall(b'{"type":"suspended"}\n')
    elif ev.get("type") == "finish":
        s.sendall(b'{"type":"exit_hold"}\n')
"#,
        );
        let cancel2 = Cancel::new();
        let session2 = ExternalUiSession::start("bigline", &big_script, &cancel2).unwrap();
        let started = Instant::now();
        session2.suspend("big", 1, Duration::from_secs(2));
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "oversized line blocked reader for {:?}",
            started.elapsed()
        );
        session2.finish(
            UiEvent::Finish {
                kind: "complete".to_string(),
                headline: "done".to_string(),
                lines: vec![],
                exit_code: 0,
                elapsed_ms: 1,
                peak_speed_mbs: 0.0,
                peak_rss_kib: 0,
                ts_ms: 1,
            },
            true,
        );
        session2.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_session_startup_crash_fails_fast_and_cleans_up() {
        let dir = temp_dir("ui-crash");
        let sockfile = dir.join("sock.txt");
        let script = dir.join("crash.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s' \"$PACBOLT_UI_SOCK\" > '{}'\nexit 7\n",
            sockfile.display()
        );
        write_script(&script, &body);
        let cancel = Cancel::new();
        let started = Instant::now();
        let err = match ExternalUiSession::start("crash", &script, &cancel) {
            Ok(_) => panic!("expected startup crash to fail"),
            Err(e) => e,
        };
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "crash took too long: {:?}",
            started.elapsed()
        );
        assert!(err.contains("exited before connecting"), "{}", err);
        let recorded = fs::read_to_string(&sockfile).unwrap();
        let recorded_path = PathBuf::from(recorded.trim());
        assert!(!recorded_path.exists());
        if let Some(parent) = recorded_path.parent() {
            assert!(
                !parent.exists(),
                "session dir {} survived",
                parent.display()
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mission_control_skin_smoke_over_real_external_session() {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/uis/mission-control/run");
        let script = fs::canonicalize(&script).expect("mission-control skin exists");
        assert!(script.is_file());
        let cancel = Cancel::new();
        let session = ExternalUiSession::start("mission-control", &script, &cancel).unwrap();
        let session_dir = session.session_dir().to_path_buf();
        for ev in demo_events() {
            match &ev {
                UiEvent::Suspend { banner, .. } => {
                    session.suspend(banner, ev.ts_ms(), Duration::from_secs(2));
                }
                UiEvent::Resume { .. } => session.resume(ev.ts_ms()),
                UiEvent::Finish { .. } => {
                    session.finish(ev.clone(), false);
                    break;
                }
                _ => {
                    let _ = session.send(ev.clone());
                }
            }
        }
        session.shutdown();
        assert_eq!(session.exit_code(), Some(0));
        assert!(!session_dir.exists());
    }

    #[test]
    fn trace_recorder_load_and_replay_ndjson_and_builtin() {
        let dir = temp_dir("ui-trace");
        let trace = dir.join("trace.jsonl");
        let events = demo_events();
        let rec = TraceRecorder::create(&trace).unwrap();
        assert_eq!(fs::metadata(&trace).unwrap().mode() & 0o777, 0o600);
        for ev in &events {
            rec.record(ev);
        }
        rec.flush();
        drop(rec);
        assert_eq!(load_trace(&trace).unwrap(), events);

        let bad = dir.join("bad.jsonl");
        fs::write(
            &bad,
            "\n{\"type\":\"hello\",\"proto\":1,\"app\":\"a\",\"version\":\"1\",\"title\":\"t\",\"ts_ms\":0}\n\n{\"type\":\"not_real\"}\n",
        )
        .unwrap();
        let err = load_trace(&bad).unwrap_err();
        assert!(err.contains(":4:"), "{}", err);

        let replayed = dir.join("replayed.jsonl");
        let cancel = Cancel::new();
        replay_events(
            &events,
            &cancel,
            UiMode::Ndjson,
            RendererMode::Auto,
            Some(&replayed),
            0.0,
            true,
        )
        .unwrap();
        assert_eq!(load_trace(&replayed).unwrap(), events);

        assert!(replay_events(
            &events,
            &cancel,
            UiMode::Ndjson,
            RendererMode::Auto,
            None,
            -1.0,
            true
        )
        .is_err());
        assert!(replay_events(
            &events,
            &cancel,
            UiMode::Ndjson,
            RendererMode::Auto,
            None,
            f64::NAN,
            true
        )
        .is_err());

        let cancel2 = Cancel::new();
        replay_events(
            &events,
            &cancel2,
            UiMode::Builtin,
            RendererMode::Auto,
            None,
            0.0,
            true,
        )
        .unwrap();

        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let shared = Arc::new(Mutex::new(Vec::new()));
        let sink = NdjsonSink::new_with(Box::new(SharedWriter(shared.clone())));
        sink.emit(&UiEvent::Hello {
            proto: PROTOCOL_VERSION,
            app: "pacbolt".to_string(),
            version: "0.3.0".to_string(),
            title: "t".to_string(),
            ts_ms: 0,
        });
        sink.emit(&UiEvent::Finish {
            kind: "complete".to_string(),
            headline: "h".to_string(),
            lines: vec!["l".to_string()],
            exit_code: 0,
            elapsed_ms: 5,
            peak_speed_mbs: 1.0,
            peak_rss_kib: 10,
            ts_ms: 5,
        });
        let text = String::from_utf8(shared.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v0: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let v1: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v0["type"], "hello");
        assert_eq!(v1["type"], "finish");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_search_dirs_and_socket_base_fit_hardening() {
        assert_eq!(
            ui_search_dirs(0),
            vec![PathBuf::from("/usr/share/pacbolt/uis")]
        );
        assert!(ui_base_fits(Path::new("/run/user/1000")));
        assert!(ui_base_fits(Path::new("/tmp")));
        assert!(!ui_base_fits(Path::new("relative/dir")));
        let long = PathBuf::from(format!("/{}", "a".repeat(80)));
        assert!(!ui_base_fits(&long));
    }

    #[test]
    fn trace_recorder_tightens_mode_and_rejects_symlink() {
        let dir = temp_dir("ui-trace-sec");
        let path = dir.join("trace.jsonl");
        fs::write(&path, "old\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let rec = TraceRecorder::create(&path).unwrap();
        rec.record(&UiEvent::Resume { ts_ms: 1 });
        rec.flush();
        drop(rec);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        let target = dir.join("target.jsonl");
        fs::write(&target, "x\n").unwrap();
        let link = dir.join("link.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = match TraceRecorder::create(&link) {
            Ok(_) => panic!("expected symlink trace to be rejected"),
            Err(e) => e,
        };
        assert!(err.contains("not a regular file"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_trace_rejects_oversized_line_and_non_regular_file() {
        let dir = temp_dir("ui-trace-bounds");
        let big = dir.join("big.jsonl");
        let mut data = String::new();
        data.push_str("{\"type\":\"resume\",\"ts_ms\":1}\n");
        data.push_str(&"x".repeat(MAX_LINE_BYTES + 16));
        data.push('\n');
        fs::write(&big, data).unwrap();
        let err = load_trace(&big).unwrap_err();
        assert!(err.contains(":2:"), "{}", err);
        assert!(err.contains("exceeds"), "{}", err);
        let err = load_trace(&dir).unwrap_err();
        assert!(err.contains("not a regular file"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_disconnect_unblocks_finish_hold_promptly() {
        let dir = temp_dir("ui-writer-disconnect");
        let script = dir.join("close.py");
        write_script(
            &script,
            "#!/usr/bin/python3 -I\nimport os, socket\ns = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\ns.connect(os.environ['PACBOLT_UI_SOCK'])\ns.close()\n",
        );
        let cancel = Cancel::new();
        let session = ExternalUiSession::start("disconnect", &script, &cancel).unwrap();
        let started = Instant::now();
        session.finish(
            UiEvent::Finish {
                kind: "complete".to_string(),
                headline: "done".to_string(),
                lines: vec![],
                exit_code: 0,
                elapsed_ms: 1,
                peak_speed_mbs: 0.0,
                peak_rss_kib: 0,
                ts_ms: 1,
            },
            true,
        );
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "finish hold waited {:?} after writer disconnect",
            started.elapsed()
        );
        session.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_session_preserves_ts_ms_on_suspend_resume() {
        let dir = temp_dir("ui-ts-ms");
        let logfile = dir.join("events.log");
        let script = dir.join("log.py");
        let log_repr = format!("{:?}", logfile.to_string_lossy());
        let body = r#"#!/usr/bin/python3 -I
import os, socket, json
out = open(__LOGFILE__, "w", encoding="utf-8")
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(os.environ["PACBOLT_UI_SOCK"])
f = s.makefile("r", encoding="utf-8")
for line in f:
    line = line.strip()
    if not line:
        continue
    out.write(line + "\n")
    out.flush()
    ev = json.loads(line)
    t = ev.get("type")
    if t == "suspend":
        s.sendall(b'{"type":"suspended"}\n')
    elif t == "finish":
        s.sendall(b'{"type":"exit_hold"}\n')
"#
        .replace("__LOGFILE__", &log_repr);
        write_script(&script, &body);
        let cancel = Cancel::new();
        let session = ExternalUiSession::start("ts-ms", &script, &cancel).unwrap();
        session.suspend("ts test", 1234, Duration::from_secs(2));
        session.resume(5678);
        session.finish(
            UiEvent::Finish {
                kind: "complete".to_string(),
                headline: "done".to_string(),
                lines: vec![],
                exit_code: 0,
                elapsed_ms: 1,
                peak_speed_mbs: 0.0,
                peak_rss_kib: 0,
                ts_ms: 999,
            },
            true,
        );
        session.shutdown();
        let logged = fs::read_to_string(&logfile).unwrap();
        let events: Vec<serde_json::Value> = logged
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let suspend = events
            .iter()
            .find(|e| e["type"] == "suspend")
            .expect("suspend logged");
        assert_eq!(suspend["ts_ms"], 1234);
        let resume = events
            .iter()
            .find(|e| e["type"] == "resume")
            .expect("resume logged");
        assert_eq!(resume["ts_ms"], 5678);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_outcome_reconstructs_official_and_aur_counts_and_error() {
        let state = BuiltinReplayState {
            done_pkgs: 14,
            cached_pkgs: 4,
            bytes_done: 12345,
            aur_outdated: 3,
            aur_built: 2,
            aur_cached: 1,
            aur_failed: 0,
            after_spans: HashMap::new(),
        };
        let lines = vec![
            "error: real failure".to_string(),
            "official: 14 downloaded · 4 cached".to_string(),
        ];
        let outcome = build_builtin_outcome("failed", "Upgrade failed", &lines, 1, &state);
        assert!(!outcome.success);
        assert_eq!(outcome.official_downloaded, 10);
        assert_eq!(outcome.official_cached, 4);
        assert_eq!(outcome.aur_outdated, 3);
        assert_eq!(outcome.aur_built, 2);
        assert_eq!(outcome.aur_cached, 1);
        assert_eq!(outcome.error, "real failure");
        assert_eq!(outcome.bytes_downloaded, 12345);
        let ok = build_builtin_outcome(
            "complete",
            "Upgrade complete",
            &["only summary".to_string()],
            0,
            &state,
        );
        assert!(ok.success);
        assert_eq!(ok.error, "");
    }

    #[test]
    fn builtin_replay_after_id_span_preserves_trace_duration() {
        let cancel = Cancel::new();
        let ui = UpdateUi::start_with_config(
            &cancel,
            false,
            "span replay",
            UiConfig {
                renderer: RendererMode::Auto,
                ui_mode: UiMode::Builtin,
                record_path: None,
            },
        )
        .unwrap();
        let mut state = BuiltinReplayState::default();
        assert!(!apply_builtin_event_with_state(
            &ui,
            &UiEvent::NodeAdd {
                id: "syu".to_string(),
                parent_id: None,
                tag: "[syu]".to_string(),
                label: "syu".to_string(),
                accent: "orange".to_string(),
                status: "done".to_string(),
                detail: String::new(),
                after_id: None,
                ts_ms: 10,
            },
            &mut state,
        ));
        assert!(!apply_builtin_event_with_state(
            &ui,
            &UiEvent::NodeAdd {
                id: "alpm:linux".to_string(),
                parent_id: Some("syu".to_string()),
                tag: "[alpm]".to_string(),
                label: "linux".to_string(),
                accent: "orange".to_string(),
                status: "running".to_string(),
                detail: String::new(),
                after_id: Some("syu".to_string()),
                ts_ms: 100,
            },
            &mut state,
        ));
        assert!(!apply_builtin_event_with_state(
            &ui,
            &UiEvent::NodeFinish {
                id: "alpm:linux".to_string(),
                status: "done".to_string(),
                detail: "upgraded".to_string(),
                ts_ms: 500,
            },
            &mut state,
        ));
        let spans = ui.snapshot_spans();
        let span = spans
            .iter()
            .find(|s| s.id == "alpm:linux")
            .expect("alpm span present");
        assert_eq!(span.start_ms, 100);
        assert_eq!(span.end_ms, 500);
        assert_eq!(span.duration_ms, 400);
        drop(ui);
    }

    #[test]
    fn mission_control_plain_strips_injected_escapes_and_controls() {
        use std::os::unix::net::UnixListener;
        use std::process::{Command, Stdio};
        let dir = temp_dir("ui-mc-sanitize");
        let sock_path = dir.join("ui.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let script = fs::canonicalize(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/uis/mission-control/run"),
        )
        .unwrap();
        let child = Command::new(&script)
            .env("PACBOLT_UI_SOCK", &sock_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let events = vec![
            UiEvent::Hello {
                proto: PROTOCOL_VERSION,
                app: "pacbolt".to_string(),
                version: "0.3.0".to_string(),
                title: "X\x1b]0;pwned\x07Y\x1b[31mZ\x00".to_string(),
                ts_ms: 0,
            },
            UiEvent::Log {
                id: "sync".to_string(),
                line: "log\x1b[2Jevil\x1b]0;osc\x07tail\x07".to_string(),
                ts_ms: 1,
            },
            UiEvent::Finish {
                kind: "failed".to_string(),
                headline: "H\x1b]0;osp\x07I\x07".to_string(),
                lines: vec!["L\x1b]0;bad\x07M\x1b[31mN".to_string()],
                exit_code: 1,
                elapsed_ms: 10,
                peak_speed_mbs: 1.0,
                peak_rss_kib: 10,
                ts_ms: 2,
            },
        ];
        for ev in &events {
            stream
                .write_all(format!("{}\n", serde_json::to_string(ev).unwrap()).as_bytes())
                .unwrap();
        }
        drop(stream);
        drop(listener);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "child status {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(stdout.contains("HI"), "{}", stdout);
        assert!(stdout.contains("LM") || stdout.contains("MN"), "{}", stdout);
        for bad in ["pwned", "osc", "osp", "bad", "\x1b]"] {
            assert!(!stdout.contains(bad), "leaked {:?} in {:?}", bad, stdout);
        }
        assert!(!stdout.contains('\x1b'), "raw escape leaked: {:?}", stdout);
        assert!(!stdout.chars().any(|c| {
            let code = c as u32;
            code < 32 && c != '\n' && c != '\r'
        }));
        let _ = fs::remove_dir_all(&dir);
    }
}
