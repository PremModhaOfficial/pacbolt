use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::config::{append_before_query_fragment, append_url_path, expand_repo_url};
use crate::net::{
    header_str, io_error_is_timeout, read_limited, status_u16, HttpClient, RequestOptions,
};
use crate::util::{
    clean_path, create_dir_all_mode, create_temp_file, euid, fix_duration_round_secs, fsync_dir,
    io_err_string, join_paths, path_dir,
};

const MAX_UNBOUNDED_PKG_BYTES: i64 = 8 << 30;
const MAX_SIG_BYTES: u64 = 64 << 10;
const WORKER_BUF_SIZE: usize = 128 << 10;
const MIN_DRIP_BYTES_PER_SEC: f64 = 32.0 * 1024.0;

#[derive(Clone, Debug, Default)]
pub struct Task {
    pub repo: String,
    pub custom_repo: Option<String>,
    pub arch: String,
    pub file_name: String,
    pub expected_size: i64,
    pub primary_url: String,
    pub mirrors: Vec<String>,
    pub download_sig: bool,
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferEvent {
    PkgCached {
        task_idx: usize,
        file_name: String,
        repo: String,
        bytes: i64,
    },
    PkgStart {
        task_idx: usize,
        file_name: String,
        repo: String,
        expected_bytes: i64,
    },
    PkgAttemptStart {
        task_idx: usize,
        attempt: usize,
        mirror: String,
        resume_from: i64,
    },
    PkgAttemptProgress {
        task_idx: usize,
        attempt: usize,
        bytes_done: i64,
        expected_bytes: i64,
        speed_bps: u64,
    },
    PkgAttemptDone {
        task_idx: usize,
        attempt: usize,
        mirror: String,
        http_status: u16,
        ok: bool,
        bytes: i64,
        err: String,
    },
    PkgSigStart {
        task_idx: usize,
        file_name: String,
    },
    PkgSigDone {
        task_idx: usize,
        file_name: String,
        ok: bool,
        detail: String,
    },
    PkgDone {
        task_idx: usize,
        file_name: String,
        ok: bool,
        bytes: i64,
        mirror: String,
        err: String,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub done_packages: usize,
    pub total_packages: usize,
    pub skipped_cached: usize,
    pub failed: usize,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub speed_mbs: f64,
    pub active_workers: usize,
    pub mirror_failovers: usize,
    pub top_mirrors: Vec<MirrorStat>,
}

#[derive(Clone, Debug, Default)]
pub struct MirrorStat {
    pub url: String,
    pub custom_repo: Option<String>,
    pub downloads: usize,
    pub failures: usize,
    pub bytes: i64,
    pub ewma_speed: f64,
    pub cooldown: bool,
    pub error_counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug)]
pub struct TaskError {
    pub task: Task,
    pub err: String,
}

#[derive(Clone, Debug, Default)]
pub struct BatchResult {
    pub downloaded: usize,
    pub skipped: usize,
    pub failed: Vec<TaskError>,
    pub bytes: i64,
    pub elapsed_ns: i64,
    pub mirrors: Vec<MirrorStat>,
}

#[derive(Default)]
pub struct Options {
    pub cache_dir: String,
    pub extra_cache_dirs: Vec<String>,
    pub concurrency: i64,
    pub max_retries: i64,
    pub stall_timeout_ns: i64,
    pub user_agent: String,
    pub on_progress: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
    pub on_event: Option<Arc<dyn Fn(TransferEvent) + Send + Sync>>,
}

#[derive(Clone, Debug, Default)]
struct CandidatePair {
    mirror_key: String,
    repo_key: String,
    custom_repo: Option<String>,
    full_url: String,
}

#[derive(Default)]
struct MirrorEntry {
    custom_repo: Option<String>,
    ewma_bytes_sec: f64,
    downloads: usize,
    failures: usize,
    consec_fails: usize,
    inflight: usize,
    total_bytes: i64,
    cooldown_at: Option<Instant>,
    error_counts: BTreeMap<String, usize>,
}

fn has_http_status_class(lower: &str, prefix: &str) -> bool {
    let bytes = lower.as_bytes();
    let pb = prefix.as_bytes();
    if bytes.len() < pb.len() + 2 {
        return false;
    }
    for i in 0..=(bytes.len() - pb.len() - 2) {
        if &bytes[i..i + pb.len()] == pb
            && bytes[i + pb.len()].is_ascii_digit()
            && bytes[i + pb.len() + 1].is_ascii_digit()
        {
            return true;
        }
    }
    false
}

/// Classify a mirror transfer error into a stable low-cardinality taxonomy key.
pub fn classify_mirror_error(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("captive portal")
        || lower.contains("text/html")
        || lower.contains("html response")
        || lower.contains("refused https->")
    {
        return "captive_portal";
    }
    if lower.contains("slow mirror") {
        return "slow_drip";
    }
    if lower.contains("http 404") {
        return "http_404";
    }
    if lower.contains("http 401") || lower.contains("http 403") {
        return "auth_required";
    }
    if has_http_status_class(&lower, "http 5") {
        return "http_5xx";
    }
    if has_http_status_class(&lower, "http 4") {
        return "http_4xx";
    }
    if lower.contains("size mismatch") || lower.contains("invalid 206 content-range") {
        return "size_mismatch";
    }
    if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("certificate")
        || lower.contains("handshake")
        || lower.contains("rustls")
        || lower.contains("webpki")
    {
        return "tls";
    }
    if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("stalled")
        || lower.contains("deadline")
    {
        return "connect_timeout";
    }
    if lower.contains("dns")
        || lower.contains("failed to lookup")
        || lower.contains("lookup address")
        || lower.contains("no such host")
        || lower.contains("could not resolve host")
        || lower.contains("name or service not known")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("failed to resolve")
        || lower.contains("nodename nor servname")
    {
        return "dns";
    }
    "other"
}

#[derive(Default)]
struct PoolState {
    entries: HashMap<(String, String), MirrorEntry>,
    order: Vec<(String, String)>,
}

struct MirrorPool {
    state: Mutex<PoolState>,
}

fn candidate_pool_key(c: &CandidatePair) -> (String, String) {
    (c.mirror_key.clone(), c.repo_key.clone())
}

fn redact_url(raw: &str) -> String {
    if let Ok(u) = crate::net::parse_url(raw) {
        return format!("{}://{}{}", u.scheme, u.host_port(), u.path);
    }
    let cut = match raw.find(['?', '#']) {
        Some(i) => &raw[..i],
        None => raw,
    };
    if let Some(pos) = cut.find("://") {
        let scheme = &cut[..pos + 3];
        let rest = &cut[pos + 3..];
        let auth_end = rest.find('/').unwrap_or(rest.len());
        let auth = &rest[..auth_end];
        let hostpart = auth.rsplit_once('@').map(|(_, h)| h).unwrap_or(auth);
        let path = &rest[auth_end..];
        format!("{}{}{}", scheme, hostpart, path)
    } else {
        cut.to_string()
    }
}

fn redact_urls_in_text(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        if lower[i..].starts_with("http://") || lower[i..].starts_with("https://") {
            let mut end = i;
            for (off, ch) in text[i..].char_indices() {
                if ch.is_whitespace() || matches!(ch, '\'' | '"' | '`' | '<' | '>' | ')' | '(') {
                    end = i + off;
                    break;
                }
                end = i + off + ch.len_utf8();
            }
            out.push_str(&redact_url(&text[i..end]));
            i = end;
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

impl MirrorPool {
    fn new() -> Self {
        MirrorPool {
            state: Mutex::new(PoolState::default()),
        }
    }

    fn ensure(&self, candidates: &[CandidatePair]) {
        let mut st = self.state.lock().unwrap();
        for c in candidates {
            let key = candidate_pool_key(c);
            if !st.entries.contains_key(&key) {
                st.entries.insert(
                    key.clone(),
                    MirrorEntry {
                        custom_repo: c.custom_repo.clone(),
                        ..Default::default()
                    },
                );
                st.order.push(key);
            }
        }
    }

    fn pick(
        &self,
        candidates: &[CandidatePair],
        tried: &HashSet<String>,
        auth_blocked: &HashSet<String>,
    ) -> Option<CandidatePair> {
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();
        let mut best: Option<CandidatePair> = None;
        let mut best_score = -1.0f64;
        let mut fallback: Option<CandidatePair> = None;

        for (idx, c) in candidates.iter().enumerate() {
            if tried.contains(&c.full_url) || auth_blocked.contains(&c.full_url) {
                continue;
            }
            if fallback.is_none() {
                fallback = Some(c.clone());
            }
            let key = candidate_pool_key(c);
            if !st.entries.contains_key(&key) {
                st.entries.insert(
                    key.clone(),
                    MirrorEntry {
                        custom_repo: c.custom_repo.clone(),
                        ..Default::default()
                    },
                );
                st.order.push(key.clone());
            }
            let skip = matches!(
                st.entries.get(&key).unwrap().cooldown_at,
                Some(t) if now < t
            );
            if skip {
                continue;
            }
            let e = st.entries.get(&key).unwrap();
            let base_score = if e.ewma_bytes_sec > 0.0 {
                e.ewma_bytes_sec
            } else {
                (10_000_000.0 - idx as f64 * 150_000.0).max(1_000_000.0)
            };
            let effective = base_score / (1.0 + e.inflight as f64);
            if best.is_none() || effective > best_score {
                best_score = effective;
                best = Some(c.clone());
            }
        }
        if let Some(b) = best {
            if let Some(e) = st.entries.get_mut(&candidate_pool_key(&b)) {
                e.inflight += 1;
            }
            return Some(b);
        }
        if let Some(f) = fallback {
            if let Some(e) = st.entries.get_mut(&candidate_pool_key(&f)) {
                e.inflight += 1;
            }
            return Some(f);
        }
        None
    }

    fn record_success(&self, c: &CandidatePair, bytes: i64, dur: Duration) {
        let mut st = self.state.lock().unwrap();
        let e = match st.entries.get_mut(&candidate_pool_key(c)) {
            Some(e) => e,
            None => return,
        };
        if e.inflight > 0 {
            e.inflight -= 1;
        }
        e.downloads += 1;
        e.total_bytes += bytes;
        e.consec_fails = 0;
        e.cooldown_at = None;
        let secs = dur.as_secs_f64();
        if secs > 0.0 && bytes > 0 {
            let sample = bytes as f64 / secs;
            if e.ewma_bytes_sec == 0.0 {
                e.ewma_bytes_sec = sample;
            } else {
                e.ewma_bytes_sec = e.ewma_bytes_sec * 0.6 + sample * 0.4;
            }
        }
    }

    fn record_failure(&self, c: &CandidatePair, err: &str) {
        let mut st = self.state.lock().unwrap();
        let e = match st.entries.get_mut(&candidate_pool_key(c)) {
            Some(e) => e,
            None => return,
        };
        if e.inflight > 0 {
            e.inflight -= 1;
        }
        e.failures += 1;
        e.consec_fails += 1;
        let cat = classify_mirror_error(err);
        *e.error_counts.entry(cat.to_string()).or_insert(0) += 1;
        e.ewma_bytes_sec *= 0.35;
        if e.consec_fails >= 2 {
            let cooldown_secs = (e.consec_fails as u64 * 15).min(120);
            e.cooldown_at = Some(Instant::now() + Duration::from_secs(cooldown_secs));
        }
    }

    fn record_auth_failure(&self, c: &CandidatePair) {
        let mut st = self.state.lock().unwrap();
        let e = match st.entries.get_mut(&candidate_pool_key(c)) {
            Some(e) => e,
            None => return,
        };
        if e.inflight > 0 {
            e.inflight -= 1;
        }
        e.failures += 1;
        *e.error_counts
            .entry("auth_required".to_string())
            .or_insert(0) += 1;
    }

    fn failure_total(&self) -> usize {
        let st = self.state.lock().unwrap();
        st.entries.values().map(|e| e.failures).sum()
    }

    fn active_inflight(&self) -> usize {
        let st = self.state.lock().unwrap();
        st.entries.values().map(|e| e.inflight).sum()
    }

    fn stats(&self) -> Vec<MirrorStat> {
        let st = self.state.lock().unwrap();
        let now = Instant::now();
        let mut out: Vec<MirrorStat> = Vec::new();
        for k in &st.order {
            if let Some(e) = st.entries.get(k) {
                if e.downloads == 0 && e.failures == 0 {
                    continue;
                }
                out.push(MirrorStat {
                    url: k.0.clone(),
                    custom_repo: e.custom_repo.clone(),
                    downloads: e.downloads,
                    failures: e.failures,
                    bytes: e.total_bytes,
                    ewma_speed: e.ewma_bytes_sec,
                    cooldown: matches!(e.cooldown_at, Some(t) if now < t),
                    error_counts: e.error_counts.clone(),
                });
            }
        }
        drop(st);
        out.sort_by(|a, b| {
            if a.bytes != b.bytes {
                b.bytes.cmp(&a.bytes)
            } else {
                b.downloads.cmp(&a.downloads)
            }
        });
        out
    }
}

fn mirror_origin(raw_url: &str) -> String {
    match crate::net::parse_url(raw_url) {
        Ok(u) if !u.host.is_empty() => {
            format!(
                "{}://{}",
                u.scheme.to_ascii_lowercase(),
                u.host_port().to_ascii_lowercase()
            )
        }
        _ => redact_url(raw_url),
    }
}

pub fn validate_file_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("invalid package filename \"{}\"", name));
    }
    if name.contains(['/', '\\', '\0']) {
        return Err(format!(
            "package filename \"{}\" contains path separator",
            name
        ));
    }
    Ok(())
}

fn build_candidate_pairs(t: &Task) -> Vec<CandidatePair> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<CandidatePair> = Vec::new();
    let repo_key = match &t.custom_repo {
        Some(r) => format!("custom:{}", r),
        None => format!("repo:{}", t.repo),
    };
    let custom_repo = t.custom_repo.clone();
    let mut add = |u: &str| {
        let u = u.trim();
        if u.is_empty() || seen.contains(u) {
            return;
        }
        seen.insert(u.to_string());
        out.push(CandidatePair {
            mirror_key: mirror_origin(u),
            repo_key: repo_key.clone(),
            custom_repo: custom_repo.clone(),
            full_url: u.to_string(),
        });
    };
    for m in &t.mirrors {
        let base = expand_repo_url(m, &t.repo, &t.arch);
        add(&append_url_path(&base, &t.file_name));
    }
    add(&t.primary_url);
    out
}

fn find_cached_file(
    primary_dir: &str,
    extra_dirs: &[String],
    file_name: &str,
    expected_size: i64,
) -> Option<(String, i64)> {
    let mut dirs: Vec<&str> = Vec::with_capacity(1 + extra_dirs.len());
    dirs.push(primary_dir);
    for d in extra_dirs {
        dirs.push(d);
    }
    for dir in dirs {
        if dir.is_empty() {
            continue;
        }
        let p = join_paths(&[dir, file_name]);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.is_file() {
                let sz = meta.len() as i64;
                if expected_size <= 0 || sz == expected_size {
                    return Some((p, sz));
                }
            }
        }
    }
    None
}

fn file_exists_non_empty(path: &str) -> bool {
    match fs::metadata(path) {
        Ok(m) => !m.is_dir() && m.len() > 0,
        Err(_) => false,
    }
}

fn prioritize_candidate(cands: &[CandidatePair], first: &CandidatePair) -> Vec<CandidatePair> {
    let mut out = Vec::with_capacity(cands.len());
    if !first.full_url.is_empty() {
        out.push(first.clone());
    }
    for c in cands {
        if c.full_url != first.full_url {
            out.push(c.clone());
        }
    }
    out
}

struct AttemptEmit<'a> {
    task_idx: usize,
    attempt: usize,
    expected_bytes: i64,
    on_event: &'a dyn Fn(TransferEvent),
    last_emit: Instant,
    emitted_bytes: i64,
}

struct ProgressTracker<'a> {
    tracked: i64,
    on_bytes: &'a dyn Fn(i64, i64),
    emit: Option<AttemptEmit<'a>>,
}

impl<'a> ProgressTracker<'a> {
    fn new(on_bytes: &'a dyn Fn(i64, i64)) -> Self {
        ProgressTracker {
            tracked: 0,
            on_bytes,
            emit: None,
        }
    }

    fn add(&mut self, net_delta: i64, prog_delta: i64) {
        self.tracked += prog_delta;
        (self.on_bytes)(net_delta, prog_delta);
    }

    fn record_progress(&mut self, now: Instant, bytes_done: i64) {
        let Some(em) = self.emit.as_mut() else {
            return;
        };
        if now.duration_since(em.last_emit) < Duration::from_millis(150) {
            return;
        }
        let dt = now
            .duration_since(em.last_emit)
            .as_secs_f64()
            .max(0.000_001);
        let delta = (bytes_done - em.emitted_bytes).max(0) as f64;
        let speed_bps = (delta / dt).round() as u64;
        em.last_emit = now;
        em.emitted_bytes = bytes_done;
        (em.on_event)(TransferEvent::PkgAttemptProgress {
            task_idx: em.task_idx,
            attempt: em.attempt,
            bytes_done,
            expected_bytes: em.expected_bytes,
            speed_bps,
        });
    }

    fn reset_partial(&mut self) {
        if self.tracked > 0 {
            let d = -self.tracked;
            self.tracked = 0;
            (self.on_bytes)(0, d);
        }
    }
}

fn emit_transfer(opts: &Options, ev: TransferEvent) {
    if let Some(cb) = &opts.on_event {
        cb(ev);
    }
}

#[derive(Debug)]
struct DownloadError {
    msg: String,
    http_status: u16,
}

impl DownloadError {
    fn new(msg: impl Into<String>, http_status: u16) -> Self {
        Self {
            msg: msg.into(),
            http_status,
        }
    }
}

fn open_safe_part_file(path: &str, append: bool, create_trunc: bool) -> Result<File, String> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    if append {
        opts.append(true).create(false).truncate(false);
    } else if create_trunc {
        opts.create(true).truncate(true);
    } else {
        opts.write(true);
    }
    opts.custom_flags(libc::O_NOFOLLOW).mode(0o644);
    let f = opts
        .open(path)
        .map_err(|e| format!("open partial {}: {}", path, io_err_string(&e)))?;
    let meta = f.metadata().map_err(|e| io_err_string(&e))?;
    if !meta.is_file() {
        return Err(format!("refusing non-regular file {}", path));
    }
    if meta.uid() != euid() {
        return Err(format!(
            "refusing partial file {} not owned by current user",
            path
        ));
    }
    Ok(f)
}

#[allow(clippy::too_many_arguments)]
fn fetch_task(
    cancel: &crate::util::Cancel,
    client: &HttpClient,
    pool: &MirrorPool,
    pt: &PreparedTask,
    dst: &str,
    opts: &Options,
    buf: &mut [u8],
    on_bytes: &dyn Fn(i64, i64),
) -> Result<CandidatePair, String> {
    let t = &pt.task;
    let candidates = &pt.candidates;
    if candidates.is_empty() {
        return Err(format!("no download URLs for {}", t.file_name));
    }
    let part_path = format!("{}.pacbolt.part", dst);
    let mut tracker = ProgressTracker::new(on_bytes);
    if let Ok(info) = fs::symlink_metadata(&part_path) {
        if info.is_file() {
            let sz = info.len() as i64;
            if t.expected_size > 0 && sz > t.expected_size {
                let _ = fs::remove_file(&part_path);
            } else if sz > 0 {
                tracker.add(0, sz);
            }
        } else {
            return Err(format!("refusing non-regular partial file {}", part_path));
        }
    }

    let max_attempts: i64 = if opts.max_retries > 0 {
        opts.max_retries
    } else {
        let n = candidates.len() as i64;
        n.clamp(3, 64)
    };
    let stall = Duration::from_nanos(opts.stall_timeout_ns.max(1) as u64);
    let mut tried: HashSet<String> = HashSet::new();
    let mut auth_blocked: HashSet<String> = HashSet::new();
    let mut last_err: Option<String> = None;

    for attempt_zero in 0..max_attempts {
        let attempt = (attempt_zero + 1) as usize;
        if cancel.is_cancelled() {
            let _ = fs::remove_file(&part_path);
            return Err("context canceled".to_string());
        }
        let cp = match pool.pick(candidates, &tried, &auth_blocked) {
            Some(cp) => cp,
            None => {
                if !candidates
                    .iter()
                    .any(|c| !auth_blocked.contains(&c.full_url))
                {
                    break;
                }
                tried.clear();
                let start = Instant::now();
                while start.elapsed() < Duration::from_millis(400) {
                    if cancel.is_cancelled() {
                        let _ = fs::remove_file(&part_path);
                        return Err("context canceled".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                match pool.pick(candidates, &tried, &auth_blocked) {
                    Some(cp) => cp,
                    None => break,
                }
            }
        };
        tried.insert(cp.full_url.clone());
        let attempt_start = Instant::now();
        let resume_from = fs::symlink_metadata(&part_path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        tracker.emit = opts.on_event.as_deref().map(|cb| AttemptEmit {
            task_idx: pt.orig_idx,
            attempt,
            expected_bytes: t.expected_size,
            on_event: cb,
            last_emit: attempt_start,
            emitted_bytes: resume_from,
        });
        emit_transfer(
            opts,
            TransferEvent::PkgAttemptStart {
                task_idx: pt.orig_idx,
                attempt,
                mirror: mirror_origin(&cp.full_url),
                resume_from,
            },
        );
        let result = download_file_with_resume(
            cancel,
            client,
            &cp.full_url,
            &part_path,
            t.expected_size,
            stall,
            &opts.user_agent,
            buf,
            &mut tracker,
        );
        let mirror = mirror_origin(&cp.full_url);
        match result {
            Ok((delta, http_status)) => {
                if t.download_sig {
                    let _ = fs::remove_file(format!("{}.sig", dst));
                }
                if let Err(e) = fs::rename(&part_path, dst) {
                    let msg = format!("rename {}: {}", t.file_name, io_err_string(&e));
                    pool.record_failure(&cp, &msg);
                    let _ = fs::remove_file(&part_path);
                    emit_transfer(
                        opts,
                        TransferEvent::PkgAttemptDone {
                            task_idx: pt.orig_idx,
                            attempt,
                            mirror,
                            http_status,
                            ok: false,
                            bytes: 0,
                            err: msg.clone(),
                        },
                    );
                    return Err(msg);
                }
                pool.record_success(&cp, delta, attempt_start.elapsed());
                emit_transfer(
                    opts,
                    TransferEvent::PkgAttemptDone {
                        task_idx: pt.orig_idx,
                        attempt,
                        mirror,
                        http_status,
                        ok: true,
                        bytes: delta,
                        err: String::new(),
                    },
                );
                return Ok(cp);
            }
            Err(e) => {
                let http_status = e.http_status;
                let msg = e.msg;
                if classify_mirror_error(&msg) == "auth_required" {
                    auth_blocked.insert(cp.full_url.clone());
                    pool.record_auth_failure(&cp);
                } else {
                    pool.record_failure(&cp, &msg);
                }
                emit_transfer(
                    opts,
                    TransferEvent::PkgAttemptDone {
                        task_idx: pt.orig_idx,
                        attempt,
                        mirror,
                        http_status,
                        ok: false,
                        bytes: 0,
                        err: redact_urls_in_text(&msg),
                    },
                );
                last_err = Some(format!(
                    "{}: {}",
                    redact_url(&cp.full_url),
                    redact_urls_in_text(&msg)
                ));
            }
        }
    }
    let _ = fs::remove_file(&part_path);
    Err(last_err.unwrap_or_else(|| format!("download failed for {}", t.file_name)))
}

#[allow(clippy::too_many_arguments)]
fn download_file_with_resume(
    cancel: &crate::util::Cancel,
    client: &HttpClient,
    raw_url: &str,
    part_path: &str,
    expected_size: i64,
    stall: Duration,
    user_agent: &str,
    buf: &mut [u8],
    tracker: &mut ProgressTracker,
) -> Result<(i64, u16), DownloadError> {
    let mut existing: i64 = 0;
    if let Ok(info) = fs::symlink_metadata(part_path) {
        if !info.is_file() {
            return Err(DownloadError::new(
                format!("refusing non-regular file {}", part_path),
                0,
            ));
        }
        existing = info.len() as i64;
        if expected_size > 0 && existing == expected_size {
            return Ok((0, 0));
        }
        if expected_size > 0 && existing > expected_size {
            let _ = fs::remove_file(part_path);
            tracker.reset_partial();
            existing = 0;
        }
    }

    let mut headers: Vec<(&str, &str)> = Vec::new();
    let range_val;
    if existing > 0 {
        range_val = format!("bytes={}-", existing);
        headers.push(("Range", &range_val));
    }
    if user_agent.is_empty() || user_agent == "pacbolt/0.3" {
        // Agent config already carries the default User-Agent.
    } else {
        headers.push(("User-Agent", user_agent));
    }
    let req_opts = RequestOptions::stalled(stall);
    let mut resp = match client.get(raw_url, &headers, &req_opts) {
        Ok(r) => r,
        Err(e) => {
            if e.to_ascii_lowercase().contains("timed out")
                || e.to_ascii_lowercase().contains("timeout")
            {
                return Err(DownloadError::new(
                    format!(
                        "timeout waiting for headers ({})",
                        fix_duration_round_secs(stall)
                    ),
                    0,
                ));
            }
            return Err(DownloadError::new(e, 0));
        }
    };
    let code = status_u16(&resp);
    let mut reset_now = false;
    let mut append = false;
    let mut create_trunc = false;
    match code {
        206 => {
            if existing > 0 {
                let cr = header_str(&resp, "content-range").unwrap_or_default();
                let want_prefix = format!("bytes {}-", existing);
                if !cr.starts_with(&want_prefix) {
                    let _ = fs::remove_file(part_path);
                    tracker.reset_partial();
                    return Err(DownloadError::new(
                        format!(
                            "invalid 206 Content-Range \"{}\" (expected \"{}\")",
                            cr, want_prefix
                        ),
                        code,
                    ));
                }
                append = true;
            } else {
                create_trunc = true;
            }
        }
        200 => {
            if existing > 0 {
                reset_now = true;
            }
            create_trunc = true;
        }
        416 => {
            if expected_size > 0 && existing == expected_size {
                return Ok((0, code));
            }
            let _ = fs::remove_file(part_path);
            tracker.reset_partial();
            return Err(DownloadError::new("HTTP 416 (reset partial)", code));
        }
        _ => return Err(DownloadError::new(format!("HTTP {}", code), code)),
    }
    if let Some(ct) = header_str(&resp, "content-type") {
        if crate::net::is_html_content_type(&ct) {
            return Err(DownloadError::new("captive portal / HTML response", code));
        }
    }
    if reset_now {
        let _ = fs::remove_file(part_path);
        tracker.reset_partial();
        existing = 0;
    }
    let mut f = open_safe_part_file(part_path, append, create_trunc)
        .map_err(|m| DownloadError::new(m, code))?;

    let mut read_cap: i64 = MAX_UNBOUNDED_PKG_BYTES;
    if expected_size > 0 {
        read_cap = (expected_size - existing) + 1;
    }
    let reset_interval = (stall / 4).max(Duration::from_millis(250));
    let mut last_reset = Instant::now();
    let mut window_start = last_reset;
    let mut window_bytes: i64 = 0;
    let mut total_read: i64 = 0;
    let mut written: i64 = 0;
    let mut read_error: Option<String> = None;

    {
        let mut reader = resp.body_mut().as_reader();
        loop {
            if total_read >= read_cap {
                break;
            }
            let want = (((read_cap - total_read) as usize).min(buf.len())).max(1);
            match reader.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = f.write_all(&buf[..n]) {
                        return Err(DownloadError::new(io_err_string(&e), code));
                    }
                    let n64 = n as i64;
                    written += n64;
                    total_read += n64;
                    window_bytes += n64;
                    tracker.add(n64, n64);
                    let now = Instant::now();
                    tracker.record_progress(now, existing + written);
                    if now.duration_since(last_reset) >= reset_interval {
                        if cancel.is_cancelled() {
                            return Err(DownloadError::new("transfer stalled", code));
                        }
                        if now.duration_since(window_start) >= stall {
                            let dur = now.duration_since(window_start).as_secs_f64();
                            if dur > 0.0 {
                                let rate = window_bytes as f64 / dur;
                                if rate < MIN_DRIP_BYTES_PER_SEC {
                                    return Err(DownloadError::new(
                                        format!("slow mirror ({:.1} KiB/s)", rate / 1024.0),
                                        code,
                                    ));
                                }
                            }
                            window_start = now;
                            window_bytes = 0;
                        }
                        last_reset = now;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if io_error_is_timeout(&e) {
                        read_error = Some(format!(
                            "read stalled for {}",
                            fix_duration_round_secs(stall)
                        ));
                    } else {
                        read_error = Some(e.to_string());
                    }
                    break;
                }
            }
        }
    }
    if let Err(e) = f.sync_data() {
        return Err(DownloadError::new(io_err_string(&e), code));
    }
    drop(f);
    if let Some(e) = read_error {
        return Err(DownloadError::new(e, code));
    }

    let total = existing + written;
    if expected_size > 0 && total != expected_size {
        let _ = fs::remove_file(part_path);
        tracker.reset_partial();
        return Err(DownloadError::new(
            format!("size mismatch: got {}, expected {}", total, expected_size),
            code,
        ));
    }
    Ok((written, code))
}

fn verify_root_cache_dir_safety(dir: &str) -> Result<(), String> {
    let info = fs::symlink_metadata(dir).map_err(|e| io_err_string(&e))?;
    if !info.is_dir() {
        return Err(format!("cache dir {} is not a directory", dir));
    }
    if info.mode() & 0o002 != 0 {
        return Err(format!(
            "refusing world-writable cache directory {} when running as root",
            dir
        ));
    }
    if info.uid() != 0 {
        return Err(format!(
            "refusing non-root-owned cache directory {} when running as root",
            dir
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct PreparedTask {
    orig_idx: usize,
    task: Task,
    candidates: Vec<CandidatePair>,
}

#[derive(Clone)]
struct SigJob {
    orig_idx: usize,
    file_name: String,
    dst: String,
    candidates: Vec<CandidatePair>,
}

struct SigQueue {
    inner: Mutex<(VecDeque<SigJob>, bool)>,
    cv: Condvar,
}

impl SigQueue {
    fn new() -> Self {
        SigQueue {
            inner: Mutex::new((VecDeque::new(), false)),
            cv: Condvar::new(),
        }
    }

    fn push(&self, job: SigJob) {
        let mut guard = self.inner.lock().unwrap();
        guard.0.push_back(job);
        self.cv.notify_one();
    }

    fn close(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.1 = true;
        self.cv.notify_all();
    }

    fn pop(&self) -> Option<SigJob> {
        let mut guard = self.inner.lock().unwrap();
        loop {
            if let Some(job) = guard.0.pop_front() {
                return Some(job);
            }
            if guard.1 {
                return None;
            }
            guard = self.cv.wait(guard).unwrap();
        }
    }
}

fn download_optional_sig_with_failover(
    cancel: &crate::util::Cancel,
    client: &HttpClient,
    pool: &MirrorPool,
    candidates: &[CandidatePair],
    dst: &str,
    stall: Duration,
) -> Result<(), String> {
    if file_exists_non_empty(dst) {
        return Ok(());
    }
    let mut last_err: Option<String> = None;
    let mut auth_blocked: HashSet<String> = HashSet::new();
    for c in candidates.iter().take(3) {
        if cancel.is_cancelled() {
            return Err("context canceled".to_string());
        }
        if auth_blocked.contains(&c.full_url) {
            continue;
        }
        let sig_url = append_before_query_fragment(&c.full_url, ".sig");
        match download_optional_sig(client, &sig_url, dst, stall) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if classify_mirror_error(&e) == "auth_required" {
                    auth_blocked.insert(c.full_url.clone());
                    pool.record_auth_failure(c);
                }
                last_err = Some(e);
            }
        }
    }
    match last_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn download_optional_sig(
    client: &HttpClient,
    sig_url: &str,
    dst: &str,
    stall: Duration,
) -> Result<(), String> {
    let opts = RequestOptions::total(stall);
    let safe_sig_url = redact_url(sig_url);
    let mut resp = client
        .get(sig_url, &[], &opts)
        .map_err(|e| format!("sig fetch {}: {}", safe_sig_url, redact_urls_in_text(&e)))?;
    let code = status_u16(&resp);
    if code != 200 {
        return Err(format!("sig HTTP {} for {}", code, safe_sig_url));
    }
    let (body, _) = {
        let mut reader = resp.body_mut().as_reader();
        read_limited(&mut reader, MAX_SIG_BYTES + 1).map_err(|e| {
            format!(
                "sig read {}: {}",
                safe_sig_url,
                redact_urls_in_text(&e.to_string())
            )
        })?
    };
    if body.is_empty() || body.len() as u64 > MAX_SIG_BYTES {
        return Err(format!(
            "invalid sig size {} from {}",
            body.len(),
            safe_sig_url
        ));
    }
    let parent = path_dir(dst);
    let (mut tmp, tmp_path) = create_temp_file(Path::new(&parent), ".pacbolt-sig-", 0o644)
        .map_err(|e| io_err_string(&e))?;
    if let Err(e) = tmp.write_all(&body) {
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
    if let Err(e) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return Err(io_err_string(&e));
    }
    fsync_dir(Path::new(&parent));
    Ok(())
}

struct Stats {
    progress_bytes: AtomicI64,
    net_bytes: AtomicI64,
    done_pkgs: AtomicUsize,
    skipped: AtomicUsize,
    downloaded: AtomicUsize,
    failed_cnt: AtomicUsize,
}

pub fn run(
    cancel: &crate::util::Cancel,
    tasks: Vec<Task>,
    mut opts: Options,
) -> Result<BatchResult, String> {
    let mut res = BatchResult::default();
    if opts.cache_dir.is_empty() {
        return Err("cache directory is required".to_string());
    }
    let clean_cache = clean_path(&opts.cache_dir);
    if clean_cache == "/var/cache/pacman/pkg" {
        create_dir_all_mode(Path::new(&clean_cache), 0o755)
            .map_err(|e| format!("create cache dir {}: {}", opts.cache_dir, io_err_string(&e)))?;
    } else {
        crate::util::ensure_private_dir(&clean_cache, "cache dir")?;
    }
    if euid() == 0 {
        verify_root_cache_dir_safety(&opts.cache_dir)?;
    }
    if opts.concurrency <= 0 {
        opts.concurrency = 12;
    }
    if opts.stall_timeout_ns <= 0 {
        opts.stall_timeout_ns = 8 * crate::util::NS_PER_SEC;
    }
    if opts.user_agent.is_empty() {
        opts.user_agent = "pacbolt/0.3".to_string();
    }
    let concurrency = opts.concurrency as usize;
    let stall = Duration::from_nanos(opts.stall_timeout_ns as u64);

    let mut ordered: Vec<PreparedTask> = tasks
        .iter()
        .enumerate()
        .map(|(idx, t)| PreparedTask {
            orig_idx: idx,
            task: t.clone(),
            candidates: build_candidate_pairs(t),
        })
        .collect();
    ordered.sort_by_key(|p| std::cmp::Reverse(p.task.expected_size));

    let mut total_bytes: i64 = 0;
    let pool = Arc::new(MirrorPool::new());
    for pt in &ordered {
        total_bytes += pt.task.expected_size;
        pool.ensure(&pt.candidates);
    }

    let client = HttpClient::new();
    let start = Instant::now();
    let stats = Arc::new(Stats {
        progress_bytes: AtomicI64::new(0),
        net_bytes: AtomicI64::new(0),
        done_pkgs: AtomicUsize::new(0),
        skipped: AtomicUsize::new(0),
        downloaded: AtomicUsize::new(0),
        failed_cnt: AtomicUsize::new(0),
    });

    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let ticker_handle = if let Some(ref cb) = opts.on_progress {
        let cb = cb.clone();
        let stats = stats.clone();
        let pool_t = pool.clone();
        let total_pkgs = ordered.len();
        Some(std::thread::spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                stop_rx.recv_timeout(Duration::from_millis(200))
            {
                let elapsed = start.elapsed();
                let nb = stats.net_bytes.load(Ordering::SeqCst);
                let spd = if !elapsed.is_zero() {
                    (nb as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64()
                } else {
                    0.0
                };
                let mut top_m = pool_t.stats();
                top_m.truncate(3);
                cb(Progress {
                    done_packages: stats.done_pkgs.load(Ordering::SeqCst),
                    total_packages: total_pkgs,
                    skipped_cached: stats.skipped.load(Ordering::SeqCst),
                    failed: stats.failed_cnt.load(Ordering::SeqCst),
                    bytes_done: stats.progress_bytes.load(Ordering::SeqCst),
                    bytes_total: total_bytes,
                    speed_mbs: spd,
                    active_workers: pool_t.active_inflight(),
                    mirror_failovers: pool_t.failure_total(),
                    top_mirrors: top_m,
                });
            }
        }))
    } else {
        None
    };

    let sig_queue = Arc::new(SigQueue::new());
    let sig_workers = ordered.len().min(4);
    let mut sig_handles = Vec::new();
    for _ in 0..sig_workers {
        let queue = sig_queue.clone();
        let client = client.clone();
        let cancel = cancel.clone();
        let pool = pool.clone();
        let on_event = opts.on_event.clone();
        sig_handles.push(std::thread::spawn(move || {
            while let Some(job) = queue.pop() {
                if cancel.is_cancelled() {
                    continue;
                }
                if let Some(cb) = &on_event {
                    cb(TransferEvent::PkgSigStart {
                        task_idx: job.orig_idx,
                        file_name: job.file_name.clone(),
                    });
                }
                let existed = file_exists_non_empty(&job.dst);
                let res = download_optional_sig_with_failover(
                    &cancel,
                    &client,
                    pool.as_ref(),
                    &job.candidates,
                    &job.dst,
                    stall,
                );
                if let Some(cb) = &on_event {
                    match res {
                        Ok(()) => cb(TransferEvent::PkgSigDone {
                            task_idx: job.orig_idx,
                            file_name: job.file_name.clone(),
                            ok: true,
                            detail: if existed {
                                "present".to_string()
                            } else {
                                "saved".to_string()
                            },
                        }),
                        Err(e) => cb(TransferEvent::PkgSigDone {
                            task_idx: job.orig_idx,
                            file_name: job.file_name.clone(),
                            ok: false,
                            detail: redact_urls_in_text(&e),
                        }),
                    }
                }
            }
        }));
    }

    let failed_mutex: Mutex<Vec<TaskError>> = Mutex::new(Vec::new());
    let next_idx = AtomicUsize::new(0);
    let worker_count = concurrency.min(ordered.len());
    let opts_ref = &opts;
    let clean_cache_ref = &clean_cache;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let stats = stats.clone();
            let pool = &pool;
            let client = &client;
            let sig_queue = &sig_queue;
            let failed_mutex = &failed_mutex;
            let ordered = &ordered;
            let next_idx = &next_idx;
            let clean_cache = clean_cache_ref;
            scope.spawn(move || {
                let mut buf = vec![0u8; WORKER_BUF_SIZE];
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::SeqCst);
                    if idx >= ordered.len() || cancel.is_cancelled() {
                        break;
                    }
                    let pt = &ordered[idx];
                    let t = &pt.task;
                    if let Err(e) = validate_file_name(&t.file_name) {
                        emit_transfer(
                            opts_ref,
                            TransferEvent::PkgDone {
                                task_idx: pt.orig_idx,
                                file_name: t.file_name.clone(),
                                ok: false,
                                bytes: 0,
                                mirror: String::new(),
                                err: e.clone(),
                            },
                        );
                        stats.failed_cnt.fetch_add(1, Ordering::SeqCst);
                        failed_mutex.lock().unwrap().push(TaskError {
                            task: t.clone(),
                            err: e,
                        });
                        stats.done_pkgs.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    if let Some((cached_path, sz)) = find_cached_file(
                        clean_cache,
                        &opts_ref.extra_cache_dirs,
                        &t.file_name,
                        t.expected_size,
                    ) {
                        emit_transfer(
                            opts_ref,
                            TransferEvent::PkgCached {
                                task_idx: pt.orig_idx,
                                file_name: t.file_name.clone(),
                                repo: t.repo.clone(),
                                bytes: sz,
                            },
                        );
                        stats.skipped.fetch_add(1, Ordering::SeqCst);
                        stats.progress_bytes.fetch_add(sz, Ordering::SeqCst);
                        if t.download_sig
                            && path_dir(&cached_path) == clean_cache.as_str()
                            && !file_exists_non_empty(&format!("{}.sig", cached_path))
                        {
                            sig_queue.push(SigJob {
                                orig_idx: pt.orig_idx,
                                file_name: t.file_name.clone(),
                                dst: format!("{}.sig", cached_path),
                                candidates: pt.candidates.clone(),
                            });
                        }
                        stats.done_pkgs.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }

                    let dst = join_paths(&[clean_cache, &t.file_name]);
                    let on_bytes = |net_delta: i64, prog_delta: i64| {
                        if net_delta != 0 {
                            stats.net_bytes.fetch_add(net_delta, Ordering::SeqCst);
                        }
                        if prog_delta != 0 {
                            stats.progress_bytes.fetch_add(prog_delta, Ordering::SeqCst);
                        }
                    };
                    emit_transfer(
                        opts_ref,
                        TransferEvent::PkgStart {
                            task_idx: pt.orig_idx,
                            file_name: t.file_name.clone(),
                            repo: t.repo.clone(),
                            expected_bytes: t.expected_size,
                        },
                    );
                    match fetch_task(
                        cancel,
                        client,
                        pool.as_ref(),
                        pt,
                        &dst,
                        opts_ref,
                        &mut buf,
                        &on_bytes,
                    ) {
                        Ok(chosen) => {
                            stats.downloaded.fetch_add(1, Ordering::SeqCst);
                            let final_bytes = if t.expected_size > 0 {
                                t.expected_size
                            } else {
                                fs::metadata(&dst).map(|m| m.len() as i64).unwrap_or(0)
                            };
                            emit_transfer(
                                opts_ref,
                                TransferEvent::PkgDone {
                                    task_idx: pt.orig_idx,
                                    file_name: t.file_name.clone(),
                                    ok: true,
                                    bytes: final_bytes,
                                    mirror: mirror_origin(&chosen.full_url),
                                    err: String::new(),
                                },
                            );
                            if t.download_sig {
                                let ordered_cands = prioritize_candidate(&pt.candidates, &chosen);
                                sig_queue.push(SigJob {
                                    orig_idx: pt.orig_idx,
                                    file_name: t.file_name.clone(),
                                    dst: format!("{}.sig", dst),
                                    candidates: ordered_cands,
                                });
                            }
                        }
                        Err(e) => {
                            emit_transfer(
                                opts_ref,
                                TransferEvent::PkgDone {
                                    task_idx: pt.orig_idx,
                                    file_name: t.file_name.clone(),
                                    ok: false,
                                    bytes: 0,
                                    mirror: String::new(),
                                    err: e.clone(),
                                },
                            );
                            stats.failed_cnt.fetch_add(1, Ordering::SeqCst);
                            failed_mutex.lock().unwrap().push(TaskError {
                                task: t.clone(),
                                err: e,
                            });
                        }
                    }
                    stats.done_pkgs.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    sig_queue.close();
    for h in sig_handles {
        let _ = h.join();
    }
    drop(stop_tx);
    if let Some(h) = ticker_handle {
        let _ = h.join();
    }

    res.downloaded = stats.downloaded.load(Ordering::SeqCst);
    res.skipped = stats.skipped.load(Ordering::SeqCst);
    res.failed = failed_mutex.into_inner().unwrap();
    res.bytes = stats.net_bytes.load(Ordering::SeqCst);
    res.elapsed_ns = start.elapsed().as_nanos() as i64;
    res.mirrors = pool.stats();
    if let Some(ref cb) = opts.on_progress {
        let spd = if res.elapsed_ns > 0 {
            (res.bytes as f64 / (1024.0 * 1024.0)) / (res.elapsed_ns as f64 / 1e9)
        } else {
            0.0
        };
        let mut top_m = res.mirrors.clone();
        top_m.truncate(3);
        cb(Progress {
            done_packages: stats.done_pkgs.load(Ordering::SeqCst),
            total_packages: ordered.len(),
            skipped_cached: res.skipped,
            failed: res.failed.len(),
            bytes_done: stats.progress_bytes.load(Ordering::SeqCst),
            bytes_total: total_bytes,
            speed_mbs: spd,
            active_workers: 0,
            mirror_failovers: pool.failure_total(),
            top_mirrors: top_m,
        });
    }
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{temp_dir, TestResponse, TestServer};
    use std::sync::atomic::AtomicUsize as StdAtomicUsize;

    #[test]
    fn mirror_pool_circuit_breaker_resume_and_race() {
        let pkg_data = "ARCHPKGDATA".repeat(4096).into_bytes();
        let sig_data = b"MOCKSIG".to_vec();
        let bad_hits = Arc::new(StdAtomicUsize::new(0));
        let bad_hits2 = bad_hits.clone();
        let bad_mirror = TestServer::start(move |_p, _h, _| {
            bad_hits2.fetch_add(1, Ordering::SeqCst);
            TestResponse::text(503, "mirror busy")
        });
        let corrupt_mirror = TestServer::start(|_p, _h, _| {
            TestResponse::new(200, "text/html", b"<html>oops</html>".to_vec())
        });
        let pkg_clone = pkg_data.clone();
        let sig_clone = sig_data.clone();
        let good_hits = Arc::new(StdAtomicUsize::new(0));
        let good_hits2 = good_hits.clone();
        let good_mirror = TestServer::start(move |path, headers, _| {
            good_hits2.fetch_add(1, Ordering::SeqCst);
            if path.ends_with(".sig") {
                return TestResponse::new(200, "application/octet-stream", sig_clone.clone());
            }
            if let Some(range) = headers.get("range") {
                if let Some(spec) = range.strip_prefix("bytes=") {
                    if let Some(start_str) = spec.split('-').next() {
                        if let Ok(start) = start_str.parse::<usize>() {
                            if start <= pkg_clone.len() {
                                let body = pkg_clone[start..].to_vec();
                                let cr = format!(
                                    "bytes {}-{}/{}",
                                    start,
                                    pkg_clone.len() - 1,
                                    pkg_clone.len()
                                );
                                return TestResponse::new(206, "application/octet-stream", body)
                                    .with_header("Content-Range", &cr);
                            }
                        }
                    }
                }
            }
            TestResponse::new(200, "application/octet-stream", pkg_clone.clone())
        });

        let cache_dir = temp_dir("dl-cache");
        let extra_cache = temp_dir("dl-extra");
        fs::write(
            extra_cache.join("extra-cached-1.0-1-x86_64.pkg.tar.zst"),
            &pkg_data,
        )
        .unwrap();
        fs::write(
            cache_dir.join("pkg-0-1.0-1-x86_64.pkg.tar.zst.pacbolt.part"),
            &pkg_data[..1000],
        )
        .unwrap();

        let mirrors = vec![
            format!("{}/$repo/os/$arch", bad_mirror.url),
            format!("{}/$repo/os/$arch", corrupt_mirror.url),
            format!("{}/$repo/os/$arch", good_mirror.url),
        ];
        let mut tasks: Vec<Task> = Vec::new();
        for i in 0..6 {
            tasks.push(Task {
                repo: "extra".to_string(),
                arch: "x86_64".to_string(),
                file_name: format!("pkg-{}-1.0-1-x86_64.pkg.tar.zst", i),
                expected_size: pkg_data.len() as i64,
                mirrors: mirrors.clone(),
                download_sig: true,
                ..Default::default()
            });
        }
        tasks.push(Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: "extra-cached-1.0-1-x86_64.pkg.tar.zst".to_string(),
            expected_size: pkg_data.len() as i64,
            mirrors: vec![format!("{}/$repo/os/$arch", good_mirror.url)],
            ..Default::default()
        });
        tasks.push(Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: "../escape.pkg.tar.zst".to_string(),
            mirrors: vec![format!("{}/$repo/os/$arch", good_mirror.url)],
            ..Default::default()
        });

        let neg_seen = Arc::new(StdAtomicUsize::new(0));
        let neg_seen2 = neg_seen.clone();
        let cancel = crate::util::Cancel::new();
        let res = run(
            &cancel,
            tasks,
            Options {
                cache_dir: cache_dir.to_string_lossy().into_owned(),
                extra_cache_dirs: vec![extra_cache.to_string_lossy().into_owned()],
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                on_progress: Some(Arc::new(move |p: Progress| {
                    if p.bytes_done < 0 {
                        neg_seen2.fetch_add(1, Ordering::SeqCst);
                    }
                })),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(neg_seen.load(Ordering::SeqCst), 0);
        assert_eq!(res.downloaded, 6, "res={:?}", res);
        assert_eq!(res.skipped, 1);
        assert_eq!(res.failed.len(), 1);
        assert!(
            bad_hits.load(Ordering::SeqCst) <= 2,
            "bad hits={}",
            bad_hits.load(Ordering::SeqCst)
        );
        for i in 0..6 {
            let p = cache_dir.join(format!("pkg-{}-1.0-1-x86_64.pkg.tar.zst", i));
            assert_eq!(fs::read(&p).unwrap(), pkg_data);
            assert_eq!(
                fs::read(format!("{}.sig", p.to_string_lossy())).unwrap(),
                sig_data
            );
        }
        assert!(res.mirrors.len() <= 3);
        let bad_stat = res
            .mirrors
            .iter()
            .find(|m| m.url == bad_mirror.url)
            .expect("bad mirror stat recorded");
        assert!(
            bad_stat.error_counts.get("http_5xx").copied().unwrap_or(0) >= 1,
            "bad_stat={:?}",
            bad_stat
        );
        let corrupt_stat = res
            .mirrors
            .iter()
            .find(|m| m.url == corrupt_mirror.url)
            .expect("corrupt mirror stat recorded");
        assert!(
            corrupt_stat
                .error_counts
                .get("captive_portal")
                .copied()
                .unwrap_or(0)
                >= 1,
            "corrupt_stat={:?}",
            corrupt_stat
        );
        let meta = fs::metadata(&cache_dir).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o700);
        let _ = good_hits.load(Ordering::SeqCst);
    }

    #[test]
    fn resume_against_range_ignoring_200_and_size_mismatch_reset() {
        let data = b"ABCDEFGHIJ".to_vec();
        let srv = TestServer::start(move |_p, _h, _| {
            TestResponse::new(200, "application/octet-stream", data.clone())
        });
        let cache = temp_dir("dl-resume");
        fs::write(cache.join("x.pacbolt.part"), b"ABCD").unwrap();
        let mut tracker = ProgressTracker::new(&|_n, _p| {});
        let cancel = crate::util::Cancel::new();
        let client = HttpClient::new();
        let mut buf = vec![0u8; WORKER_BUF_SIZE];
        let url = format!("{}/x", srv.url);
        let delta = download_file_with_resume(
            &cancel,
            &client,
            &url,
            &cache.join("y.pacbolt.part").to_string_lossy(),
            11,
            Duration::from_secs(2),
            "pacbolt/0.3",
            &mut buf,
            &mut tracker,
        );
        // expected size mismatch -> error and partial is removed
        assert!(delta.is_err());
        assert!(!cache.join("y.pacbolt.part").exists());
        // now test 200 reset with existing partial
        let dst_part = cache.join("y.pacbolt.part");
        fs::write(&dst_part, b"XXXX").unwrap();
        let mut tracker = ProgressTracker::new(&|_n, _p| {});
        let ok = download_file_with_resume(
            &cancel,
            &client,
            &url,
            &dst_part.to_string_lossy(),
            10,
            Duration::from_secs(2),
            "pacbolt/0.3",
            &mut buf,
            &mut tracker,
        );
        assert_eq!(ok.unwrap(), (10, 200));
        assert_eq!(fs::read(&dst_part).unwrap(), b"ABCDEFGHIJ");
    }

    #[test]
    fn cached_symlink_is_not_reused_and_root_safety_checks() {
        let dir = temp_dir("dl-symlink-cache");
        let outside = temp_dir("dl-outside");
        let real = outside.join("pkg-1.0-1-x86_64.pkg.tar.zst");
        fs::write(&real, b"data").unwrap();
        std::os::unix::fs::symlink(&real, dir.join("pkg-1.0-1-x86_64.pkg.tar.zst")).unwrap();
        let cached = find_cached_file(
            dir.to_str().unwrap(),
            &[],
            "pkg-1.0-1-x86_64.pkg.tar.zst",
            4,
        );
        assert!(
            cached.is_none(),
            "symlinked cache entry must not be trusted"
        );

        let world = temp_dir("dl-world");
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&world, fs::Permissions::from_mode(0o777)).unwrap();
        }
        assert!(verify_root_cache_dir_safety(world.to_str().unwrap()).is_err());
    }

    #[test]
    fn bad_content_range_resets_partial() {
        let srv = TestServer::start(|_p, _h, _| {
            TestResponse::new(206, "application/octet-stream", b"TAIL".to_vec())
                .with_header("Content-Range", "bytes 999-1002/1003")
        });
        let cache = temp_dir("dl-badrange");
        let part = cache.join("z.pacbolt.part");
        fs::write(&part, b"HEAD").unwrap();
        let cancel = crate::util::Cancel::new();
        let client = HttpClient::new();
        let mut buf = vec![0u8; WORKER_BUF_SIZE];
        let mut tracker = ProgressTracker::new(&|_n, _p| {});
        let url = format!("{}/z", srv.url);
        let res = download_file_with_resume(
            &cancel,
            &client,
            &url,
            &part.to_string_lossy(),
            8,
            Duration::from_secs(2),
            "pacbolt/0.3",
            &mut buf,
            &mut tracker,
        );
        assert!(res.is_err());
        assert!(res.unwrap_err().msg.contains("invalid 206 Content-Range"));
        assert!(!part.exists());
    }

    #[test]
    fn filename_and_candidate_pair_helpers() {
        assert!(validate_file_name("").is_err());
        assert!(validate_file_name(".").is_err());
        assert!(validate_file_name("..").is_err());
        assert!(validate_file_name("../x").is_err());
        assert!(validate_file_name("a\\b").is_err());
        assert!(validate_file_name("a\0b").is_err());
        assert!(validate_file_name("pkg-1.0-1-x86_64.pkg.tar.zst").is_ok());

        let task = Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: "p.pkg.tar.zst".to_string(),
            mirrors: vec![
                "https://M.Example/$repo/os/$arch/".to_string(),
                "https://M.Example/$repo/os/$arch/".to_string(),
                "".to_string(),
                "http://host:8080/x".to_string(),
            ],
            primary_url: "https://m.example/extra/os/x86_64/p.pkg.tar.zst".to_string(),
            ..Default::default()
        };
        let pairs = build_candidate_pairs(&task);
        // Go parity: an empty mirror template still yields "/<filename>".
        assert_eq!(pairs.len(), 4, "{:?}", pairs);
        assert_eq!(
            pairs[0].full_url,
            "https://M.Example/extra/os/x86_64/p.pkg.tar.zst"
        );
        assert_eq!(pairs[0].mirror_key, "https://m.example");
        assert_eq!(pairs[1].full_url, "/p.pkg.tar.zst");
        assert_eq!(pairs[2].mirror_key, "http://host:8080");
        assert_eq!(
            pairs[3].full_url,
            "https://m.example/extra/os/x86_64/p.pkg.tar.zst"
        );
        assert_eq!(
            mirror_origin("HTTPS://A.Example:443/x"),
            "https://a.example:443"
        );
        assert_eq!(mirror_origin("not a url"), "not a url");

        let a = CandidatePair {
            mirror_key: "a".to_string(),
            full_url: "a".to_string(),
            ..Default::default()
        };
        let b = CandidatePair {
            mirror_key: "b".to_string(),
            full_url: "b".to_string(),
            ..Default::default()
        };
        let c = CandidatePair {
            mirror_key: "c".to_string(),
            full_url: "c".to_string(),
            ..Default::default()
        };
        let reordered = prioritize_candidate(&[a.clone(), b.clone(), c.clone()], &c);
        assert_eq!(
            reordered
                .iter()
                .map(|x| x.full_url.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "a", "b"]
        );
        let empty_pair = CandidatePair {
            mirror_key: String::new(),
            full_url: String::new(),
            ..Default::default()
        };
        let unchanged = prioritize_candidate(&[a.clone(), b.clone()], &empty_pair);
        assert_eq!(unchanged.len(), 2);
        assert_eq!(unchanged[0].full_url, "a");
    }

    #[test]
    fn progress_tracker_reset_events_are_balanced() {
        let events: std::sync::Mutex<Vec<(i64, i64)>> = std::sync::Mutex::new(Vec::new());
        {
            let cb = |n: i64, p: i64| {
                events.lock().unwrap().push((n, p));
            };
            let mut tracker = ProgressTracker::new(&cb);
            tracker.add(100, 100);
            tracker.add(20, 20);
            tracker.reset_partial();
            tracker.reset_partial(); // second reset emits nothing
            tracker.add(5, 5);
            assert_eq!(tracker.tracked, 5);
        }
        let ev = events.into_inner().unwrap();
        assert_eq!(ev, vec![(100, 100), (20, 20), (0, -120), (5, 5)]);
    }

    #[test]
    fn partial_symlink_is_refused_and_target_untouched() {
        let cache = temp_dir("dl-part-link");
        let outside = temp_dir("dl-part-target");
        let target = outside.join("victim");
        fs::write(&target, b"precious").unwrap();
        let name = "x-1.0-1-x86_64.pkg.tar.zst";
        std::os::unix::fs::symlink(&target, cache.join(format!("{}.pacbolt.part", name))).unwrap();
        let srv = TestServer::start(|_p, _h, _| {
            TestResponse::new(200, "application/octet-stream", b"DATA".to_vec())
        });
        let tasks = vec![Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: name.to_string(),
            expected_size: 4,
            primary_url: format!("{}/{}", srv.url, name),
            ..Default::default()
        }];
        let cancel = crate::util::Cancel::new();
        let res = run(
            &cancel,
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.downloaded, 0);
        assert_eq!(res.failed.len(), 1);
        assert!(res.failed[0]
            .err
            .contains("refusing non-regular partial file"));
        assert_eq!(fs::read(&target).unwrap(), b"precious");
        assert!(!cache.join(name).exists());
    }

    #[test]
    fn downloader_tries_all_candidates_beyond_eight() {
        let data = b"ARCHPKGDATA".to_vec();
        let payload = data.clone();
        let srv = TestServer::start(move |path, _h, _| {
            if path.starts_with("/bad") {
                TestResponse::text(503, "mirror busy")
            } else {
                TestResponse::new(200, "application/octet-stream", payload.clone())
            }
        });
        let cache = temp_dir("dl-all-mirrors");
        let mut mirrors: Vec<String> = Vec::new();
        for i in 0..9 {
            mirrors.push(format!("{}/bad{}", srv.url, i));
        }
        mirrors.push(format!("{}/good", srv.url));
        let tasks = vec![Task {
            repo: "extra".to_string(),
            custom_repo: None,
            arch: "x86_64".to_string(),
            file_name: "pkg-1.0-1-x86_64.pkg.tar.zst".to_string(),
            expected_size: data.len() as i64,
            primary_url: String::new(),
            mirrors,
            download_sig: false,
        }];
        let cancel = crate::util::Cancel::new();
        let res = run(
            &cancel,
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.downloaded, 1, "res={:?}", res);
        assert!(res.failed.is_empty(), "failed={:?}", res.failed);
        assert_eq!(
            fs::read(cache.join("pkg-1.0-1-x86_64.pkg.tar.zst")).unwrap(),
            data
        );
    }

    #[test]
    fn classify_mirror_error_covers_all_categories() {
        assert_eq!(
            classify_mirror_error("captive portal / HTML response"),
            "captive_portal"
        );
        assert_eq!(
            classify_mirror_error("refused HTTPS->http redirect to mirror.example"),
            "captive_portal"
        );
        assert_eq!(
            classify_mirror_error("slow mirror (12.3 KiB/s)"),
            "slow_drip"
        );
        assert_eq!(classify_mirror_error("HTTP 404"), "http_404");
        assert_eq!(classify_mirror_error("HTTP 401"), "auth_required");
        assert_eq!(classify_mirror_error("HTTP 403"), "auth_required");
        assert_eq!(classify_mirror_error("HTTP 503"), "http_5xx");
        assert_eq!(classify_mirror_error("HTTP 502"), "http_5xx");
        assert_eq!(classify_mirror_error("HTTP 429"), "http_4xx");
        assert_eq!(
            classify_mirror_error("size mismatch: got 10, expected 20"),
            "size_mismatch"
        );
        assert_eq!(
            classify_mirror_error("invalid 206 Content-Range \"bytes 1-2/3\""),
            "size_mismatch"
        );
        assert_eq!(
            classify_mirror_error("rustls invalid peer certificate"),
            "tls"
        );
        assert_eq!(
            classify_mirror_error("failed to lookup address information"),
            "dns"
        );
        assert_eq!(
            classify_mirror_error("Could not resolve host: mirror.example"),
            "dns"
        );
        assert_eq!(
            classify_mirror_error("timeout waiting for headers (8s)"),
            "connect_timeout"
        );
        assert_eq!(
            classify_mirror_error("read stalled for 8s"),
            "connect_timeout"
        );
        assert_eq!(classify_mirror_error("connection reset by peer"), "other");
        assert_eq!(classify_mirror_error("cannot resolve path"), "other");
        assert_eq!(
            classify_mirror_error("timeout resolving host"),
            "connect_timeout"
        );
    }

    #[test]
    fn auth_errors_single_mirror_no_retry_and_url_redacted() {
        let hits = Arc::new(StdAtomicUsize::new(0));
        let hits2 = hits.clone();
        let srv = TestServer::start(move |_p, _h, _| {
            hits2.fetch_add(1, Ordering::SeqCst);
            TestResponse::text(401, "unauthorized")
        });
        let cache = temp_dir("dl-auth401");
        let tasks = vec![Task {
            repo: "extra".to_string(),
            custom_repo: None,
            arch: "x86_64".to_string(),
            file_name: "pkg-1.0-1-x86_64.pkg.tar.zst".to_string(),
            expected_size: 0,
            primary_url: String::new(),
            mirrors: vec![format!("{}/$repo/os/$arch?token=secret", srv.url)],
            download_sig: false,
        }];
        let cancel = crate::util::Cancel::new();
        let res = run(
            &cancel,
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(res.downloaded, 0);
        assert_eq!(res.failed.len(), 1);
        assert!(
            !res.failed[0].err.contains("secret"),
            "{}",
            res.failed[0].err
        );
        assert!(res.failed[0]
            .err
            .contains("/extra/os/x86_64/pkg-1.0-1-x86_64.pkg.tar.zst"));
        let stat = res.mirrors.iter().find(|m| m.url == srv.url).unwrap();
        assert_eq!(stat.error_counts.get("auth_required").copied(), Some(1));
        assert_eq!(stat.failures, 1);
        assert!(!stat.cooldown);
    }

    #[test]
    fn mirror_pool_separates_same_host_official_and_custom_repo() {
        let build = |custom: Option<&str>| Task {
            repo: "extra".to_string(),
            custom_repo: custom.map(|s| s.to_string()),
            arch: "x86_64".to_string(),
            file_name: "p.pkg.tar.zst".to_string(),
            mirrors: vec!["https://shared.example/$repo/os/$arch".to_string()],
            ..Default::default()
        };
        let official = build_candidate_pairs(&build(None));
        let custom = build_candidate_pairs(&build(Some("archlinuxcn")));
        assert_eq!(official[0].mirror_key, custom[0].mirror_key);
        assert_ne!(official[0].repo_key, custom[0].repo_key);
        let pool = MirrorPool::new();
        pool.ensure(&official);
        pool.ensure(&custom);
        pool.record_success(&official[0], 1000, Duration::from_secs(1));
        pool.record_failure(&custom[0], "HTTP 503");
        let stats = pool.stats();
        assert_eq!(stats.len(), 2, "{:?}", stats);
        let off = stats.iter().find(|m| m.custom_repo.is_none()).unwrap();
        let cus = stats
            .iter()
            .find(|m| m.custom_repo.as_deref() == Some("archlinuxcn"))
            .unwrap();
        assert_eq!(off.downloads, 1);
        assert_eq!(off.failures, 0);
        assert_eq!(cus.downloads, 0);
        assert_eq!(cus.failures, 1);
    }

    #[test]
    fn redact_url_and_query_safe_joins() {
        assert_eq!(
            redact_url("https://user:pass@mirror.example:8443/repo/pkg?token=secret#frag"),
            "https://mirror.example:8443/repo/pkg"
        );
        assert_eq!(
            mirror_origin("https://user:pass@Mirror.Example/x?token=secret#f"),
            "https://mirror.example"
        );
        assert_eq!(mirror_origin("not a url?token=secret"), "not a url");
        assert_eq!(
            crate::config::expand_repo_url(
                "https://m.example/$repo/os/$arch/?token=abc#frag",
                "extra",
                "x86_64"
            ),
            "https://m.example/extra/os/x86_64?token=abc#frag"
        );
        assert_eq!(
            crate::config::append_before_query_fragment(
                "https://m.example/p.pkg.tar.zst?token=abc#frag",
                ".sig"
            ),
            "https://m.example/p.pkg.tar.zst.sig?token=abc#frag"
        );
        let task = Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: "p.pkg.tar.zst".to_string(),
            mirrors: vec![
                "https://m.example/$repo/os/$arch?token=abc".to_string(),
                "https://m2.example/$repo/os/$arch#frag".to_string(),
            ],
            ..Default::default()
        };
        let pairs = build_candidate_pairs(&task);
        assert_eq!(
            pairs[0].full_url,
            "https://m.example/extra/os/x86_64/p.pkg.tar.zst?token=abc"
        );
        assert_eq!(
            pairs[1].full_url,
            "https://m2.example/extra/os/x86_64/p.pkg.tar.zst#frag"
        );

        let srv = TestServer::start(|path, _h, _| {
            if path == "/p.pkg.tar.zst.sig?token=abc" {
                TestResponse::new(200, "application/octet-stream", b"SIG".to_vec())
            } else {
                TestResponse::text(404, "not found")
            }
        });
        let cache = temp_dir("dl-sig-query");
        let dst = cache.join("p.pkg.tar.zst.sig");
        let pair = CandidatePair {
            mirror_key: srv.url.clone(),
            repo_key: "repo:extra".to_string(),
            custom_repo: None,
            full_url: format!("{}/p.pkg.tar.zst?token=abc", srv.url),
        };
        let pool = MirrorPool::new();
        pool.ensure(std::slice::from_ref(&pair));
        let cancel = crate::util::Cancel::new();
        let client = HttpClient::new();
        download_optional_sig_with_failover(
            &cancel,
            &client,
            &pool,
            &[pair],
            dst.to_str().unwrap(),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"SIG");
    }

    fn collect_events() -> (
        Arc<std::sync::Mutex<Vec<TransferEvent>>>,
        impl Fn(TransferEvent) + Send + Sync + 'static,
    ) {
        let events = Arc::new(std::sync::Mutex::new(Vec::<TransferEvent>::new()));
        let events2 = events.clone();
        let cb = move |ev: TransferEvent| {
            events2.lock().unwrap().push(ev);
        };
        (events, cb)
    }

    #[test]
    fn transfer_events_cached_hit_emits_pkg_cached_only() {
        let data = "ARCHPKGDATA".repeat(4096).into_bytes();
        let cache = temp_dir("dl-ev-cached");
        let name = "linux-6.12.1-1-x86_64.pkg.tar.zst";
        fs::write(cache.join(name), &data).unwrap();
        let (events, cb) = collect_events();
        let tasks = vec![Task {
            repo: "core".to_string(),
            arch: "x86_64".to_string(),
            file_name: name.to_string(),
            expected_size: data.len() as i64,
            mirrors: vec!["https://unused.invalid/$repo/os/$arch".to_string()],
            download_sig: false,
            ..Default::default()
        }];
        let res = run(
            &crate::util::Cancel::new(),
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                on_event: Some(Arc::new(cb)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.skipped, 1);
        let evs = events.lock().unwrap().clone();
        assert_eq!(evs.len(), 1, "evs={:?}", evs);
        match &evs[0] {
            TransferEvent::PkgCached {
                task_idx,
                file_name,
                repo,
                bytes,
            } => {
                assert_eq!(*task_idx, 0);
                assert_eq!(file_name, name);
                assert_eq!(repo, "core");
                assert_eq!(*bytes, data.len() as i64);
            }
            other => panic!("expected PkgCached, got {:?}", other),
        }
    }

    #[test]
    fn transfer_events_clean_download_progress_and_sig_events() {
        let pkg_data = "ARCHPKGDATA".repeat(4096).into_bytes();
        let sig_data = b"MOCKSIG".to_vec();
        let pkg_c = pkg_data.clone();
        let sig_c = sig_data.clone();
        let srv = TestServer::start(move |path, _h, _| {
            let mut resp = if path.ends_with(".sig") {
                TestResponse::new(200, "application/octet-stream", sig_c.clone())
            } else {
                TestResponse::new(200, "application/octet-stream", pkg_c.clone())
            };
            resp.delay = Some(Duration::from_millis(180));
            resp
        });
        let cache = temp_dir("dl-ev-clean");
        let (events, cb) = collect_events();
        let name = "linux-6.12.1-1-x86_64.pkg.tar.zst";
        let tasks = vec![Task {
            repo: "core".to_string(),
            arch: "x86_64".to_string(),
            file_name: name.to_string(),
            expected_size: pkg_data.len() as i64,
            mirrors: vec![format!("{}/$repo/os/$arch", srv.url)],
            download_sig: true,
            ..Default::default()
        }];
        let res = run(
            &crate::util::Cancel::new(),
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                on_event: Some(Arc::new(cb)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.downloaded, 1);
        let evs = events.lock().unwrap().clone();
        let idx_of = |f: &dyn Fn(&TransferEvent) -> bool| -> usize {
            evs.iter()
                .position(f)
                .unwrap_or_else(|| panic!("missing event in {:?}", evs))
        };
        let pkg_start = idx_of(&|e| matches!(e, TransferEvent::PkgStart { .. }));
        let attempt_start =
            idx_of(&|e| matches!(e, TransferEvent::PkgAttemptStart { attempt: 1, .. }));
        let progress = evs.iter().find_map(|e| match e {
            TransferEvent::PkgAttemptProgress {
                task_idx,
                attempt,
                bytes_done,
                expected_bytes,
                speed_bps,
            } => Some((
                *task_idx,
                *attempt,
                *bytes_done,
                *expected_bytes,
                *speed_bps,
            )),
            _ => None,
        });
        let attempt_done = idx_of(&|e| {
            matches!(
                e,
                TransferEvent::PkgAttemptDone {
                    attempt: 1,
                    ok: true,
                    ..
                }
            )
        });
        let pkg_done = idx_of(&|e| matches!(e, TransferEvent::PkgDone { ok: true, .. }));
        assert!(
            pkg_start < attempt_start && attempt_start < attempt_done && attempt_done < pkg_done,
            "evs={:?}",
            evs
        );
        match &evs[pkg_start] {
            TransferEvent::PkgStart {
                task_idx,
                file_name,
                repo,
                expected_bytes,
            } => {
                assert_eq!(*task_idx, 0);
                assert_eq!(file_name, name);
                assert_eq!(repo, "core");
                assert_eq!(*expected_bytes, pkg_data.len() as i64);
            }
            _ => unreachable!(),
        }
        match &evs[attempt_start] {
            TransferEvent::PkgAttemptStart {
                task_idx,
                attempt,
                mirror,
                resume_from,
            } => {
                assert_eq!(*task_idx, 0);
                assert_eq!(*attempt, 1);
                assert!(!mirror.is_empty());
                assert_eq!(*resume_from, 0);
            }
            _ => unreachable!(),
        }
        let (ti, at, bd, eb, speed) = progress.expect("progress event emitted");
        assert_eq!((ti, at, eb), (0, 1, pkg_data.len() as i64));
        assert!(bd > 0 && speed > 0, "progress={:?}", progress);
        match &evs[attempt_done] {
            TransferEvent::PkgAttemptDone {
                ok,
                bytes,
                err,
                http_status,
                ..
            } => {
                assert!(*ok);
                assert_eq!(*http_status, 200);
                assert_eq!(*bytes, pkg_data.len() as i64);
                assert!(err.is_empty());
            }
            _ => unreachable!(),
        }
        match &evs[pkg_done] {
            TransferEvent::PkgDone {
                ok,
                bytes,
                mirror,
                err,
                ..
            } => {
                assert!(*ok);
                assert_eq!(*bytes, pkg_data.len() as i64);
                assert!(!mirror.is_empty());
                assert!(err.is_empty());
            }
            _ => unreachable!(),
        }
        assert!(evs
            .iter()
            .any(|e| matches!(e, TransferEvent::PkgSigStart { task_idx: 0, .. })));
        assert!(evs.iter().any(|e| matches!(
            e,
            TransferEvent::PkgSigDone {
                task_idx: 0,
                ok: true,
                ..
            }
        )));
        assert_eq!(fs::read(cache.join(name)).unwrap(), pkg_data);
        assert_eq!(
            fs::read(cache.join(format!("{}.sig", name))).unwrap(),
            sig_data
        );
    }

    #[test]
    fn transfer_events_http_206_resume_reports_resume_offset_and_delta() {
        let pkg_data = "RESUMEDATA".repeat(2048).into_bytes();
        let data_c = pkg_data.clone();
        let srv = TestServer::start(move |_path, headers, _| {
            if let Some(range) = headers.get("range") {
                if let Some(spec) = range.strip_prefix("bytes=") {
                    if let Some(start_str) = spec.split('-').next() {
                        if let Ok(start) = start_str.parse::<usize>() {
                            if start <= data_c.len() {
                                let body = data_c[start..].to_vec();
                                let cr = format!(
                                    "bytes {}-{}/{}",
                                    start,
                                    data_c.len() - 1,
                                    data_c.len()
                                );
                                return TestResponse::new(206, "application/octet-stream", body)
                                    .with_header("Content-Range", &cr);
                            }
                        }
                    }
                }
            }
            TestResponse::new(200, "application/octet-stream", data_c.clone())
        });
        let cache = temp_dir("dl-ev-resume");
        let name = "resume-1.0-1-x86_64.pkg.tar.zst";
        let prefix = 4096usize;
        fs::write(
            cache.join(format!("{}.pacbolt.part", name)),
            &pkg_data[..prefix],
        )
        .unwrap();
        let (events, cb) = collect_events();
        let tasks = vec![Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: name.to_string(),
            expected_size: pkg_data.len() as i64,
            mirrors: vec![format!("{}/$repo/os/$arch", srv.url)],
            download_sig: false,
            ..Default::default()
        }];
        let res = run(
            &crate::util::Cancel::new(),
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                on_event: Some(Arc::new(cb)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.downloaded, 1);
        let evs = events.lock().unwrap().clone();
        let attempt_start = evs
            .iter()
            .find_map(|e| match e {
                TransferEvent::PkgAttemptStart {
                    attempt,
                    resume_from,
                    ..
                } => Some((*attempt, *resume_from)),
                _ => None,
            })
            .expect("attempt start");
        assert_eq!(attempt_start, (1, prefix as i64));
        let attempt_done = evs
            .iter()
            .find_map(|e| match e {
                TransferEvent::PkgAttemptDone {
                    attempt,
                    ok,
                    bytes,
                    http_status,
                    ..
                } => Some((*attempt, *ok, *http_status, *bytes)),
                _ => None,
            })
            .expect("attempt done");
        assert_eq!(
            attempt_done,
            (1, true, 206, (pkg_data.len() - prefix) as i64),
            "evs={:?}",
            evs
        );
        let pkg_done = evs
            .iter()
            .find_map(|e| match e {
                TransferEvent::PkgDone { ok, bytes, .. } => Some((*ok, *bytes)),
                _ => None,
            })
            .expect("pkg done");
        assert_eq!(pkg_done, (true, pkg_data.len() as i64));
        assert_eq!(fs::read(cache.join(name)).unwrap(), pkg_data);
    }

    #[test]
    fn transfer_events_mirror_failover_503_then_200() {
        let pkg_data = "FAILOVERDATA".repeat(1024).into_bytes();
        let bad = TestServer::start(|_p, _h, _| TestResponse::text(503, "mirror busy"));
        let data_c = pkg_data.clone();
        let good = TestServer::start(move |_p, _h, _| {
            TestResponse::new(200, "application/octet-stream", data_c.clone())
        });
        let cache = temp_dir("dl-ev-failover");
        let (events, cb) = collect_events();
        let name = "failover-1.0-1-x86_64.pkg.tar.zst";
        let tasks = vec![Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: name.to_string(),
            expected_size: pkg_data.len() as i64,
            mirrors: vec![
                format!("{}/$repo/os/$arch", bad.url),
                format!("{}/$repo/os/$arch", good.url),
            ],
            download_sig: false,
            ..Default::default()
        }];
        let res = run(
            &crate::util::Cancel::new(),
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                on_event: Some(Arc::new(cb)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.downloaded, 1);
        let evs = events.lock().unwrap().clone();
        let attempts: Vec<(usize, bool, String, String)> = evs
            .iter()
            .filter_map(|e| match e {
                TransferEvent::PkgAttemptStart {
                    attempt, mirror, ..
                } => Some((*attempt, true, mirror.clone(), String::new())),
                TransferEvent::PkgAttemptDone {
                    attempt,
                    mirror,
                    ok,
                    err,
                    ..
                } => Some((*attempt, *ok, mirror.clone(), err.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(attempts.len(), 4, "evs={:?}", evs);
        assert_eq!(attempts[0].0, 1);
        assert!(attempts[0].2.contains("127.0.0.1"));
        assert_eq!(attempts[1].0, 1);
        assert!(!attempts[1].1);
        assert!(attempts[1].3.contains("HTTP 503"), "{:?}", attempts[1]);
        assert_eq!(attempts[2].0, 2);
        assert_eq!(attempts[3].0, 2);
        assert!(attempts[3].1);
        assert!(attempts[3].3.is_empty());
        let failed_status = evs.iter().find_map(|e| match e {
            TransferEvent::PkgAttemptDone {
                attempt: 1,
                ok: false,
                http_status,
                ..
            } => Some(*http_status),
            _ => None,
        });
        assert_eq!(failed_status, Some(503));
        let ok_status = evs.iter().find_map(|e| match e {
            TransferEvent::PkgAttemptDone {
                attempt: 2,
                ok: true,
                http_status,
                ..
            } => Some(*http_status),
            _ => None,
        });
        assert_eq!(ok_status, Some(200));
        // attempt 2 must hit the other mirror origin.
        assert_ne!(attempts[0].2, attempts[2].2);
        let pkg_done = evs.iter().find_map(|e| match e {
            TransferEvent::PkgDone {
                ok, bytes, mirror, ..
            } => Some((*ok, *bytes, mirror.clone())),
            _ => None,
        });
        let (ok, bytes, mirror) = pkg_done.expect("pkg done");
        assert!(ok);
        assert_eq!(bytes, pkg_data.len() as i64);
        assert_eq!(mirror, attempts[2].2);
        assert_eq!(fs::read(cache.join(name)).unwrap(), pkg_data);
    }

    #[test]
    fn transfer_events_complete_partial_reuse_reports_no_http_status() {
        let pkg_data = "REUSEDATA".repeat(1024).into_bytes();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();
        let srv = TestServer::start(move |_path, _h, _| {
            hits_c.fetch_add(1, Ordering::SeqCst);
            TestResponse::text(500, "should not be requested")
        });
        let cache = temp_dir("dl-ev-reuse-partial");
        let name = "reuse-1.0-1-x86_64.pkg.tar.zst";
        fs::write(cache.join(format!("{}.pacbolt.part", name)), &pkg_data).unwrap();
        let (events, cb) = collect_events();
        let tasks = vec![Task {
            repo: "extra".to_string(),
            arch: "x86_64".to_string(),
            file_name: name.to_string(),
            expected_size: pkg_data.len() as i64,
            mirrors: vec![format!("{}/$repo/os/$arch", srv.url)],
            download_sig: false,
            ..Default::default()
        }];
        let res = run(
            &crate::util::Cancel::new(),
            tasks,
            Options {
                cache_dir: cache.to_string_lossy().into_owned(),
                concurrency: 1,
                stall_timeout_ns: 2 * crate::util::NS_PER_SEC,
                on_event: Some(Arc::new(cb)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.downloaded, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let evs = events.lock().unwrap().clone();
        let done = evs
            .iter()
            .find_map(|e| match e {
                TransferEvent::PkgAttemptDone {
                    ok,
                    bytes,
                    http_status,
                    ..
                } => Some((*ok, *bytes, *http_status)),
                _ => None,
            })
            .expect("attempt done");
        assert_eq!(done, (true, 0, 0));
        assert!(evs.iter().any(|e| matches!(
            e,
            TransferEvent::PkgDone { ok: true, bytes, .. } if *bytes == pkg_data.len() as i64
        )));
        assert_eq!(fs::read(cache.join(name)).unwrap(), pkg_data);
    }
}
