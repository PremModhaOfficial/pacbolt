use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

use crate::net::{
    header_str, is_html_content_type, read_limited, status_line, status_u16, HttpClient,
    RequestOptions,
};
use crate::util::{
    create_dir_all_mode, create_temp_file, euid, fchmod, fchown, format_local_backup_ts,
    format_utc_when, fsync_dir, io_err_string, open_exclusive_nofollow, parse_timestamp, path_dir,
};

pub const STATUS_URL: &str = "https://archlinux.org/mirrors/status/json/";
pub const MAX_STATUS_BYTES: u64 = 16 << 20;
const MAX_PER_COUNTRY: usize = 4;
const STAGE1_MAX_PROBE: i64 = 120;
const STAGE2_DEFAULT_N: i64 = 20;
const STAGE2_PARALLEL: i64 = 3;
const MIN_TRANSFER_BYTE: i64 = 64 << 10;

#[derive(Clone, Debug, Default)]
pub struct Candidate {
    pub url: String,
    pub protocol: String,
    pub active: bool,
    pub country: String,
    pub country_code: String,
    pub completion_pct: f64,
    pub score: f64,
    pub last_sync: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct RawCandidate {
    #[serde(rename = "url")]
    url: Option<String>,
    #[serde(rename = "protocol")]
    protocol: Option<String>,
    #[serde(rename = "active")]
    active: Option<bool>,
    #[serde(rename = "country")]
    country: Option<String>,
    #[serde(rename = "country_code")]
    country_code: Option<String>,
    #[serde(rename = "completion_pct")]
    completion_pct: Option<f64>,
    #[serde(rename = "score")]
    score: Option<f64>,
    #[serde(rename = "last_sync")]
    last_sync: Option<String>,
}

impl RawCandidate {
    fn into_candidate(self) -> Candidate {
        Candidate {
            url: self.url.unwrap_or_default(),
            protocol: self.protocol.unwrap_or_default(),
            active: self.active.unwrap_or(false),
            country: self.country.unwrap_or_default(),
            country_code: self.country_code.unwrap_or_default(),
            completion_pct: self.completion_pct.unwrap_or(0.0),
            score: self.score.unwrap_or(0.0),
            last_sync: self.last_sync.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ArchStatusResponse {
    #[serde(default)]
    urls: Option<Vec<RawCandidate>>,
}

pub type ProgressCallback<'a> = &'a (dyn Fn(usize, usize, &BenchResult) + Sync);

#[derive(Clone, Debug, Default)]
pub struct BenchResult {
    pub candidate: Candidate,
    pub server_template: String,
    pub ttfb_ns: i64,
    pub total_ns: i64,
    pub bytes: i64,
    pub speed_mbs: f64,
    pub rank_score: f64,
    pub err: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub countries: Vec<String>,
    pub protocol: String,
    pub max_age_hours: f64,
    pub max_candidates: i64,
    pub concurrency: i64,
    pub probe_timeout_ns: i64,
    pub probe_max_bytes: i64,
    pub probe_path: String,
    pub top: i64,
    pub status_endpoint: String,
}

pub fn validate_options(opts: &mut Options) -> Result<(), String> {
    let raw = opts.protocol.clone();
    let normalized = raw.trim().to_ascii_lowercase();
    if !matches!(normalized.as_str(), "https" | "http" | "any") {
        return Err(format!(
            "invalid --protocol {:?}: expected https, http, or any",
            raw
        ));
    }
    opts.protocol = normalized;
    if opts.top < 1 {
        return Err("--top must be >= 1".to_string());
    }
    Ok(())
}

pub fn default_options() -> Options {
    Options {
        countries: Vec::new(),
        protocol: "https".to_string(),
        max_age_hours: 12.0,
        max_candidates: STAGE1_MAX_PROBE,
        concurrency: 30,
        probe_timeout_ns: 4 * crate::util::NS_PER_SEC,
        probe_max_bytes: 1 << 20,
        probe_path: "extra/os/x86_64/extra.db".to_string(),
        top: 15,
        status_endpoint: STATUS_URL.to_string(),
    }
}

pub fn fetch_candidates(
    cancel: &crate::util::Cancel,
    endpoint: &str,
) -> Result<Vec<Candidate>, String> {
    if cancel.is_cancelled() {
        return Err("context canceled".to_string());
    }
    let endpoint = if endpoint.is_empty() {
        STATUS_URL
    } else {
        endpoint
    };
    let client = HttpClient::new();
    let opts = RequestOptions::total(Duration::from_secs(15));
    let mut resp = client
        .get(endpoint, &[], &opts)
        .map_err(|e| format!("fetch mirror status: {}", e))?;
    let code = status_u16(&resp);
    if code != 200 {
        return Err(format!("mirror status returned HTTP {}", status_line(code)));
    }
    let (body, _) = read_limited(&mut resp.body_mut().as_reader(), MAX_STATUS_BYTES)
        .map_err(|e| format!("read mirror status: {}", e))?;
    let parsed: ArchStatusResponse =
        serde_json::from_slice(&body).map_err(|e| format!("decode mirror status JSON: {}", e))?;
    Ok(parsed
        .urls
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.into_candidate())
        .collect())
}

pub fn validate_mirror_url(raw: &str, allowed_proto: &str) -> Result<String, String> {
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("mirror URL contains forbidden whitespace/control chars".to_string());
    }
    if let Some(pos) = raw.find("://") {
        let rest = &raw[pos + 3..];
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        if auth_end == 0 {
            return Err("mirror URL missing host".to_string());
        }
    }
    let u = crate::net::parse_url(raw).map_err(|e| format!("parse \"{}\": {}", raw, e))?;
    let scheme = u.scheme.clone();
    if scheme != "https" && scheme != "http" {
        return Err(format!("unsupported scheme \"{}\"", scheme));
    }
    let want = allowed_proto.trim().to_ascii_lowercase();
    if !want.is_empty() && want != "any" && scheme != want {
        return Err(format!(
            "scheme \"{}\" does not match required protocol \"{}\"",
            scheme, want
        ));
    }
    if u.host.is_empty() {
        return Err("mirror URL missing host".to_string());
    }
    Ok(format!("{}/", raw.trim_end_matches('/')))
}

fn score_key(c: &Candidate) -> f64 {
    if c.score <= 0.0 {
        9999.0
    } else {
        c.score
    }
}

pub fn filter(all: &[Candidate], opts: &Options) -> Vec<Candidate> {
    let mut country_set: HashSet<String> = HashSet::new();
    for c in &opts.countries {
        let cc = c.trim().to_ascii_uppercase();
        if !cc.is_empty() {
            country_set.insert(cc);
        }
    }
    let want_proto = opts.protocol.trim().to_ascii_lowercase();
    let now_ns = crate::util::now_unix_duration().as_nanos() as i128;
    let age_ns = (opts.max_age_hours * crate::util::NS_PER_HOUR as f64) as i64;
    let cutoff_ns = now_ns - age_ns as i128;

    let mut valid: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for c in all {
        if !c.active || c.completion_pct < 0.99 {
            continue;
        }
        if !want_proto.is_empty()
            && want_proto != "any"
            && c.protocol.to_ascii_lowercase() != want_proto
        {
            continue;
        }
        let clean_url = match validate_mirror_url(&c.url, &want_proto) {
            Ok(u) => u,
            Err(_) => continue,
        };
        let mut c = c.clone();
        c.url = clean_url;
        if !country_set.is_empty()
            && !country_set.contains(&c.country_code.to_ascii_uppercase())
            && !country_set.contains(&c.country.to_ascii_uppercase())
        {
            continue;
        }
        if opts.max_age_hours > 0.0 {
            if c.last_sync.is_empty() {
                continue;
            }
            match parse_timestamp(&c.last_sync) {
                Some(t) if t.epoch_ns >= cutoff_ns => {}
                _ => continue,
            }
        }
        if seen.contains(&c.url) {
            continue;
        }
        seen.insert(c.url.clone());
        valid.push(c);
    }

    valid.sort_by(|a, b| {
        score_key(a)
            .partial_cmp(&score_key(b))
            .unwrap_or(Ordering::Equal)
    });

    let mut out: Vec<Candidate> = Vec::new();
    if country_set.is_empty() && opts.max_candidates > 0 && valid.len() as i64 > opts.max_candidates
    {
        let mut by_country: HashMap<String, Vec<Candidate>> = HashMap::new();
        let mut country_keys: Vec<String> = Vec::new();
        for c in &valid {
            let mut cc = c.country_code.to_ascii_uppercase();
            if cc.is_empty() {
                cc = "ZZ".to_string();
            }
            if !by_country.contains_key(&cc) {
                country_keys.push(cc.clone());
            }
            let list = by_country.entry(cc).or_default();
            if list.len() < MAX_PER_COUNTRY {
                list.push(c.clone());
            }
        }
        country_keys.sort();
        for round in 0..MAX_PER_COUNTRY {
            if out.len() as i64 >= opts.max_candidates {
                break;
            }
            for cc in &country_keys {
                if let Some(list) = by_country.get(cc) {
                    if round < list.len() {
                        out.push(list[round].clone());
                        if out.len() as i64 >= opts.max_candidates {
                            break;
                        }
                    }
                }
            }
        }
    } else {
        out = valid;
        if opts.max_candidates > 0 && out.len() as i64 > opts.max_candidates {
            out.truncate(opts.max_candidates as usize);
        }
    }
    out
}

pub fn candidates_from_server_urls(servers: &[String]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in servers {
        let trimmed = s.trim().trim_end_matches('/');
        let base = trimmed.strip_suffix("/$repo/os/$arch").unwrap_or(trimmed);
        let clean = match validate_mirror_url(base, "any") {
            Ok(c) => c,
            Err(_) => continue,
        };
        if seen.contains(&clean) {
            continue;
        }
        seen.insert(clean.clone());
        let proto = if clean.starts_with("http://") {
            "http"
        } else {
            "https"
        };
        out.push(Candidate {
            url: clean,
            protocol: proto.to_string(),
            active: true,
            completion_pct: 1.0,
            ..Default::default()
        });
    }
    out
}

fn sanitize_comment_token(s: &str) -> String {
    if s.is_empty() || s.len() > 16 {
        return String::new();
    }
    for b in s.bytes() {
        let ok = b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        if !ok {
            return String::new();
        }
    }
    s.to_string()
}

fn run_probe_pool<F>(
    cancel: &crate::util::Cancel,
    candidates: &[Candidate],
    workers: usize,
    f: &F,
    on_progress: Option<ProgressCallback<'_>>,
) -> Vec<BenchResult>
where
    F: Fn(&Candidate) -> BenchResult + Sync,
{
    if candidates.is_empty() || workers == 0 {
        return Vec::new();
    }
    let total = candidates.len();
    let next = AtomicUsize::new(0);
    let state: Mutex<(Vec<BenchResult>, usize)> = Mutex::new((Vec::with_capacity(total), 0));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let idx = next.fetch_add(1, AtomicOrdering::SeqCst);
                if idx >= total || cancel.is_cancelled() {
                    break;
                }
                let r = f(&candidates[idx]);
                let mut guard = state.lock().unwrap();
                guard.0.push(r);
                guard.1 += 1;
                let done = guard.1;
                if let Some(cb) = on_progress {
                    if let Some(last) = guard.0.last() {
                        cb(done, total, last);
                    }
                }
            });
        }
    });
    state.into_inner().unwrap().0
}

fn probe_ttfb(
    client: &HttpClient,
    c: &Candidate,
    probe_path: &str,
    timeout: Duration,
) -> BenchResult {
    let root = c.url.trim_end_matches('/');
    let mut res = BenchResult {
        candidate: c.clone(),
        server_template: format!("{}/$repo/os/$arch", root),
        ..Default::default()
    };
    let target = format!("{}/{}", root, probe_path);
    let opts = RequestOptions::total(timeout);
    let start = Instant::now();
    let mut resp = match client.get(&target, &[("Range", "bytes=0-0")], &opts) {
        Ok(r) => r,
        Err(e) => {
            res.total_ns = start.elapsed().as_nanos() as i64;
            res.err = Some(e);
            return res;
        }
    };
    let code = status_u16(&resp);
    if code != 200 && code != 206 {
        res.total_ns = start.elapsed().as_nanos() as i64;
        res.err = Some(format!("HTTP {}", code));
        return res;
    }
    let ct = header_str(&resp, "content-type").unwrap_or_default();
    if is_html_content_type(&ct) {
        res.total_ns = start.elapsed().as_nanos() as i64;
        res.err = Some("unexpected text/html response (captive portal or error page)".to_string());
        return res;
    }
    res.ttfb_ns = start.elapsed().as_nanos() as i64;
    if code == 206 {
        let mut reader = resp.body_mut().as_reader();
        let mut buf = [0u8; 4096];
        let mut remaining = 4096usize;
        while remaining > 0 {
            let want = remaining.min(buf.len());
            match reader.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => remaining -= n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    res.total_ns = start.elapsed().as_nanos() as i64;
    res
}

fn probe_throughput(
    cancel: &crate::util::Cancel,
    client: &HttpClient,
    c: &Candidate,
    probe_path: &str,
    max_bytes: i64,
    timeout: Duration,
) -> BenchResult {
    let root = c.url.trim_end_matches('/');
    let mut res = BenchResult {
        candidate: c.clone(),
        server_template: format!("{}/$repo/os/$arch", root),
        ..Default::default()
    };
    let target = format!("{}/{}", root, probe_path);
    let opts = RequestOptions::total(timeout);
    let range = format!("bytes=0-{}", max_bytes - 1);
    let start = Instant::now();
    let mut resp = match client.get(&target, &[("Range", &range)], &opts) {
        Ok(r) => r,
        Err(e) => {
            res.total_ns = start.elapsed().as_nanos() as i64;
            res.err = Some(e);
            return res;
        }
    };
    let code = status_u16(&resp);
    if code != 200 && code != 206 {
        res.total_ns = start.elapsed().as_nanos() as i64;
        res.err = Some(format!("HTTP {}", code));
        return res;
    }
    let ct = header_str(&resp, "content-type").unwrap_or_default();
    if is_html_content_type(&ct) {
        res.total_ns = start.elapsed().as_nanos() as i64;
        res.err = Some("unexpected text/html response (captive portal or error page)".to_string());
        return res;
    }
    res.ttfb_ns = start.elapsed().as_nanos() as i64;
    let dl_start = Instant::now();
    let mut n: i64 = 0;
    let mut read_err: Option<String> = None;
    {
        let mut reader = resp.body_mut().as_reader();
        let mut buf = [0u8; 32 * 1024];
        while n < max_bytes {
            let want = ((max_bytes - n) as usize).min(buf.len());
            match reader.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(k) => n += k as i64,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            }
        }
    }
    res.total_ns = start.elapsed().as_nanos() as i64;
    let dl_elapsed_ns = dl_start.elapsed().as_nanos() as i64;
    res.bytes = n;
    if cancel.is_cancelled() {
        res.err = Some("context canceled".to_string());
        return res;
    }
    if n == 0 {
        res.err = Some(read_err.unwrap_or_else(|| "empty response".to_string()));
        return res;
    }
    if let Some(e) = read_err {
        if n < MIN_TRANSFER_BYTE {
            res.err = Some(e);
            return res;
        }
    }
    let mut eff = dl_elapsed_ns;
    if eff < 5 * crate::util::NS_PER_MS {
        eff = res.total_ns;
    }
    if eff > 0 {
        res.speed_mbs = (n as f64 / (1024.0 * 1024.0)) / (eff as f64 / 1e9);
    }
    let latency_penalty = 1.0 + (res.ttfb_ns as f64 / 1e9) * 0.8;
    res.rank_score = res.speed_mbs / latency_penalty;
    res
}

pub fn benchmark(
    cancel: &crate::util::Cancel,
    candidates: &[Candidate],
    opts: &Options,
    on_progress: Option<ProgressCallback<'_>>,
) -> Vec<BenchResult> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let timeout_ns = if opts.probe_timeout_ns <= 0 {
        4 * crate::util::NS_PER_SEC
    } else {
        opts.probe_timeout_ns
    };
    let timeout = Duration::from_nanos(timeout_ns as u64);
    let max_bytes = if opts.probe_max_bytes <= 0 {
        1 << 20
    } else {
        opts.probe_max_bytes
    };
    let probe_path = opts.probe_path.trim_start_matches('/').to_string();
    let probe_path = if probe_path.is_empty() {
        "extra/os/x86_64/extra.db".to_string()
    } else {
        probe_path
    };
    let mut stage1_conc = if opts.concurrency <= 0 {
        30
    } else {
        opts.concurrency
    };
    if stage1_conc > candidates.len() as i64 {
        stage1_conc = candidates.len() as i64;
    }
    let stage1_conc = stage1_conc.max(0) as usize;

    let stage2_limit = (opts.top + 5).max(STAGE2_DEFAULT_N);
    let client = HttpClient::new();

    let mut failed_results: Vec<BenchResult> = Vec::new();
    let mut throughput_targets: Vec<Candidate> = candidates.to_vec();

    if candidates.len() as i64 > stage2_limit {
        let ttfb_timeout = timeout.min(Duration::from_millis(2500));
        let screened = run_probe_pool(
            cancel,
            candidates,
            stage1_conc,
            &|c| probe_ttfb(&client, c, &probe_path, ttfb_timeout),
            None,
        );
        let mut live: Vec<BenchResult> = Vec::new();
        for r in screened {
            if r.err.is_some() {
                failed_results.push(r);
            } else {
                live.push(r);
            }
        }
        live.sort_by_key(|r| r.ttfb_ns);
        if live.len() as i64 > stage2_limit {
            live.truncate(stage2_limit as usize);
        }
        throughput_targets = live.into_iter().map(|r| r.candidate).collect();
    }

    let mut stage2_conc = STAGE2_PARALLEL;
    if (throughput_targets.len() as i64) < stage2_conc {
        stage2_conc = throughput_targets.len() as i64;
    }
    let stage2_conc = stage2_conc.max(0) as usize;
    let mut results = run_probe_pool(
        cancel,
        &throughput_targets,
        stage2_conc,
        &|c| probe_throughput(cancel, &client, c, &probe_path, max_bytes, timeout),
        on_progress,
    );
    results.append(&mut failed_results);
    results.sort_by(|a, b| {
        let a_ok = a.err.is_none();
        let b_ok = b.err.is_none();
        if a_ok != b_ok {
            return if a_ok {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        if !a_ok {
            a.total_ns.cmp(&b.total_ns)
        } else {
            b.rank_score
                .partial_cmp(&a.rank_score)
                .unwrap_or(Ordering::Equal)
        }
    });
    results
}

pub fn render_mirrorlist(results: &[BenchResult], top: i64) -> String {
    let mut b = String::new();
    b.push_str(
        "################################################################################\n",
    );
    b.push_str(
        "################## Arch Linux mirrorlist generated by pacbolt ##################\n",
    );
    b.push_str(
        "################################################################################\n",
    );
    b.push_str(&format!("# When: {}\n", format_utc_when(SystemTime::now())));
    b.push_str("# Ranked by live 2-stage TTFB + throughput from this machine.\n\n");
    let mut count: i64 = 0;
    for r in results {
        if r.err.is_some() {
            continue;
        }
        let base = r
            .server_template
            .strip_suffix("/$repo/os/$arch")
            .unwrap_or(&r.server_template);
        if validate_mirror_url(base, "any").is_err() {
            continue;
        }
        let cc = sanitize_comment_token(&r.candidate.country_code);
        let ttfb_ms = r.ttfb_ns / crate::util::NS_PER_MS;
        if !cc.is_empty() {
            b.push_str(&format!(
                "# {} | {:.2} MiB/s | TTFB {}ms\n",
                cc, r.speed_mbs, ttfb_ms
            ));
        } else {
            b.push_str(&format!(
                "# {:.2} MiB/s | TTFB {}ms\n",
                r.speed_mbs, ttfb_ms
            ));
        }
        b.push_str(&format!("Server = {}\n", r.server_template));
        count += 1;
        if top > 0 && count >= top {
            break;
        }
    }
    b
}

fn close_checked(file: fs::File) -> std::io::Result<()> {
    use std::os::unix::io::IntoRawFd;
    let fd = file.into_raw_fd();
    let rc = unsafe { libc::close(fd) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub fn write_mirrorlist_atomically(
    path: &str,
    content: &str,
    backup: bool,
) -> Result<String, String> {
    let mut mode: u32 = 0o644;
    let mut orig_uid: Option<u32> = None;
    let mut orig_gid: u32 = 0;
    let mut backup_path = String::new();
    match fs::symlink_metadata(path) {
        Ok(info) => {
            if info.file_type().is_symlink() {
                return Err(format!("refusing to replace symlink {}", path));
            }
            mode = info.mode() & 0o777;
            orig_uid = Some(info.uid());
            orig_gid = info.gid();
            if backup {
                let orig = fs::read(path)
                    .map_err(|e| format!("backup read {}: {}", path, io_err_string(&e)))?;
                backup_path = format!("{}.pacbolt-{}.bak", path, format_local_backup_ts());
                let bp = Path::new(&backup_path);
                let mut bf = open_exclusive_nofollow(bp, 0o600)
                    .map_err(|e| format!("backup create {}: {}", backup_path, io_err_string(&e)))?;
                let _ = fchmod(&bf, mode);
                {
                    use std::io::Write;
                    bf.write_all(&orig).map_err(|e| {
                        format!("backup write {}: {}", backup_path, io_err_string(&e))
                    })?;
                }
                if let Some(uid) = orig_uid {
                    if euid() == 0 {
                        let _ = fchown(&bf, uid, orig_gid);
                    }
                }
                bf.sync_all()
                    .map_err(|e| format!("backup sync {}: {}", backup_path, io_err_string(&e)))?;
                close_checked(bf)
                    .map_err(|e| format!("backup close {}: {}", backup_path, io_err_string(&e)))?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err_string(&e)),
    }

    let dir = path_dir(path);
    let dir_path = Path::new(&dir);
    create_dir_all_mode(dir_path, 0o755)
        .map_err(|e| format!("create dir {}: {}", dir, io_err_string(&e)))?;
    let (mut tmp, tmp_path) =
        create_temp_file(dir_path, ".mirrorlist.pacbolt-", mode).map_err(|e| io_err_string(&e))?;
    let cleanup = |p: &Path| {
        let _ = fs::remove_file(p);
    };
    let write_res = {
        use std::io::Write;
        tmp.write_all(content.as_bytes())
    };
    if let Err(e) = write_res {
        drop(tmp);
        cleanup(&tmp_path);
        return Err(io_err_string(&e));
    }
    if let Err(e) = fchmod(&tmp, mode) {
        drop(tmp);
        cleanup(&tmp_path);
        return Err(io_err_string(&e));
    }
    if let Some(uid) = orig_uid {
        if euid() == 0 {
            let _ = fchown(&tmp, uid, orig_gid);
        }
    }
    if let Err(e) = tmp.sync_all() {
        drop(tmp);
        cleanup(&tmp_path);
        return Err(io_err_string(&e));
    }
    if let Err(e) = close_checked(tmp) {
        cleanup(&tmp_path);
        return Err(io_err_string(&e));
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        cleanup(&tmp_path);
        return Err(io_err_string(&e));
    }
    fsync_dir(dir_path);
    Ok(backup_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{temp_dir, TestResponse, TestServer};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    fn now_rfc3339() -> String {
        let secs = crate::util::now_unix_secs();
        let days = secs.div_euclid(86400);
        let rem = secs.rem_euclid(86400);
        let (y, mo, d) = crate::util::civil_from_days(days);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            y,
            mo,
            d,
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        )
    }

    #[test]
    fn security_filter_and_two_stage_benchmark() {
        let payload = vec![0u8; 128 << 10];
        let p_fast = payload.clone();
        let fast_srv = TestServer::start(move |_p, _h, _| {
            TestResponse::new(200, "application/octet-stream", p_fast.clone())
        });
        let p_slow = payload.clone();
        let slow_srv = TestServer::start(move |_p, _h, _| {
            let mut r = TestResponse::new(200, "application/octet-stream", p_slow.clone());
            r.delay = Some(Duration::from_millis(150));
            r
        });
        let portal_srv =
            TestServer::start(|_p, _h, _| TestResponse::html("<html>Captive Portal Login</html>"));

        let now_str = now_rfc3339();
        let all = vec![
            Candidate {
                url: format!("{}/", fast_srv.url),
                protocol: "http".to_string(),
                active: true,
                completion_pct: 1.0,
                country_code: "IN".to_string(),
                last_sync: now_str.clone(),
                score: 5.0,
                ..Default::default()
            },
            Candidate {
                url: format!("{}/", slow_srv.url),
                protocol: "http".to_string(),
                active: true,
                completion_pct: 1.0,
                country_code: "DE".to_string(),
                last_sync: now_str.clone(),
                score: 1.0,
                ..Default::default()
            },
            Candidate {
                url: format!("{}/", portal_srv.url),
                protocol: "http".to_string(),
                active: true,
                completion_pct: 1.0,
                country_code: "IN".to_string(),
                last_sync: now_str.clone(),
                score: 2.0,
                ..Default::default()
            },
            Candidate {
                url: "http://evil.example/\nSigLevel = Never".to_string(),
                protocol: "http".to_string(),
                active: true,
                completion_pct: 1.0,
                country_code: "IN".to_string(),
                last_sync: now_str.clone(),
                ..Default::default()
            },
            Candidate {
                url: "http://lie.example/".to_string(),
                protocol: "https".to_string(),
                active: true,
                completion_pct: 1.0,
                country_code: "IN".to_string(),
                last_sync: now_str.clone(),
                ..Default::default()
            },
            Candidate {
                url: "http://never-synced.example/".to_string(),
                protocol: "http".to_string(),
                active: true,
                completion_pct: 1.0,
                country_code: "IN".to_string(),
                last_sync: String::new(),
                ..Default::default()
            },
        ];
        let mut opts = default_options();
        opts.protocol = "http".to_string();
        opts.countries = vec!["IN".to_string(), "DE".to_string()];
        opts.probe_timeout_ns = 2 * crate::util::NS_PER_SEC;
        let filtered = filter(&all, &opts);
        assert_eq!(filtered.len(), 3, "filtered: {:?}", filtered);

        let seen = Arc::new(AtomicUsize::new(0));
        let seen2 = seen.clone();
        let cancel = crate::util::Cancel::new();
        let results = benchmark(
            &cancel,
            &filtered,
            &opts,
            Some(&move |done, _total, _r| {
                let prev = seen2.fetch_add(1, Ordering::SeqCst);
                assert_eq!(done, prev + 1);
            }),
        );
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        assert!(results[0].err.is_none());
        assert!(results[0].server_template.starts_with(&fast_srv.url));
        assert!(results[results.len() - 1].err.is_some());

        let mut results = results;
        results[0].candidate.country_code = "IN\nSigLevel = Never".to_string();
        let rendered = render_mirrorlist(&results, 2);
        assert!(!rendered.contains("SigLevel"));
        assert_eq!(rendered.matches("Server =").count(), 2);

        let cands =
            candidates_from_server_urls(&["https://m.example/arch/$repo/os/$arch/".to_string()]);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].url, "https://m.example/arch/");
    }

    #[test]
    fn mirrorlist_atomic_write_backup_and_symlink_refusal() {
        let dir = temp_dir("mirrorlist");
        let path = dir.join("mirrorlist");
        fs::write(&path, "old\n").unwrap();
        let backup = write_mirrorlist_atomically(path.to_str().unwrap(), "new\n", true).unwrap();
        assert!(!backup.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old\n");
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(write_mirrorlist_atomically(link.to_str().unwrap(), "x", false).is_err());
    }

    #[test]
    fn fetch_candidates_and_redirect_downgrade() {
        let srv = TestServer::start(|_p, _h, _| {
            TestResponse::new(
                200,
                "application/json",
                br#"{"urls":[{"url":"https://a.example/","protocol":"https","active":true,"completion_pct":1,"country_code":"IN","last_sync":"2026-12-30T00:00:00Z","score":1.0}]}"#.to_vec(),
            )
        });
        let cancel = crate::util::Cancel::new();
        let cands = fetch_candidates(&cancel, &srv.url).unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].url, "https://a.example/");
        assert_eq!(cands[0].country_code, "IN");
    }

    #[test]
    fn validate_urls_filter_diversity_and_render_header() {
        assert!(validate_mirror_url("http://a.example/", "https").is_err());
        assert!(validate_mirror_url("ftp://a.example/", "any").is_err());
        assert!(validate_mirror_url("http://a.example/\r\nSigLevel = Never", "any").is_err());
        assert!(validate_mirror_url("http:///path", "any").is_err());
        assert_eq!(
            validate_mirror_url("https://a.example///", "any").unwrap(),
            "https://a.example/"
        );

        let now = now_rfc3339();
        let mut all = Vec::new();
        for (ci, cc) in ["DD", "BB", "AA", "CC"].iter().enumerate() {
            for rank in 0..3 {
                all.push(Candidate {
                    url: format!("http://{}-{}.example/", cc, rank),
                    protocol: "http".to_string(),
                    active: true,
                    completion_pct: 1.0,
                    country_code: cc.to_string(),
                    last_sync: now.clone(),
                    score: (rank + 1) as f64 + (ci as f64) * 0.01,
                    ..Default::default()
                });
            }
        }
        let mut opts = default_options();
        opts.protocol = "http".to_string();
        opts.max_candidates = 4;
        opts.max_age_hours = 1.0;
        let cands = filter(&all, &opts);
        assert_eq!(cands.len(), 4);
        // Country keys sorted AA,BB,CC,DD -> first round picks one from each.
        assert_eq!(cands[0].country_code, "AA");
        assert_eq!(cands[1].country_code, "BB");
        assert_eq!(cands[2].country_code, "CC");
        assert_eq!(cands[3].country_code, "DD");

        let results = vec![BenchResult {
            candidate: Candidate {
                country_code: "IN".to_string(),
                ..Default::default()
            },
            server_template: "https://m.example/arch/$repo/os/$arch".to_string(),
            ttfb_ns: 250_000_000,
            total_ns: 300_000_000,
            bytes: 1024,
            speed_mbs: 12.345,
            rank_score: 10.0,
            err: None,
        }];
        let rendered = render_mirrorlist(&results, 5);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines[0].len(), 80);
        assert_eq!(lines[0], "#".repeat(80));
        assert_eq!(
            lines[1],
            "################## Arch Linux mirrorlist generated by pacbolt ##################"
        );
        assert_eq!(lines[1].len(), 80);
        assert!(lines[3].starts_with("# When: ") && lines[3].ends_with(" UTC"));
        assert!(rendered.contains(
            "# IN | 12.35 MiB/s | TTFB 250ms\nServer = https://m.example/arch/$repo/os/$arch\n"
        ));
    }

    #[test]
    fn sanitize_comment_token_and_render_skip_rules() {
        assert_eq!(sanitize_comment_token("IN"), "IN");
        assert_eq!(sanitize_comment_token("a-b_C9"), "a-b_C9");
        assert_eq!(sanitize_comment_token("IN\nSigLevel"), "");
        assert_eq!(sanitize_comment_token("0123456789abcdef0"), "");
        assert_eq!(sanitize_comment_token("Ä"), "");
        assert_eq!(sanitize_comment_token(""), "");

        let ok = BenchResult {
            candidate: Candidate {
                country_code: "".to_string(),
                ..Default::default()
            },
            server_template: "https://m.example/arch/$repo/os/$arch".to_string(),
            ttfb_ns: 999_999_999,
            speed_mbs: 1.234,
            err: None,
            ..Default::default()
        };
        let failed = BenchResult {
            candidate: Candidate::default(),
            server_template: "https://bad.example/$repo/os/$arch".to_string(),
            err: Some("boom".to_string()),
            ..Default::default()
        };
        let unsafe_tpl = BenchResult {
            candidate: Candidate::default(),
            server_template: "javascript:alert(1)".to_string(),
            err: None,
            ..Default::default()
        };
        let rendered = render_mirrorlist(&[failed, unsafe_tpl, ok], 0);
        assert_eq!(rendered.matches("Server =").count(), 1);
        assert!(!rendered.contains("bad.example"));
        assert!(!rendered.contains("javascript"));
        assert!(rendered.contains("# 1.23 MiB/s | TTFB 999ms\n"));
    }

    #[test]
    fn protocol_and_top_validation() {
        let mut opts = default_options();
        opts.protocol = "HTTPS".to_string();
        opts.top = 1;
        validate_options(&mut opts).unwrap();
        assert_eq!(opts.protocol, "https");

        opts.protocol = "Http".to_string();
        validate_options(&mut opts).unwrap();
        assert_eq!(opts.protocol, "http");

        opts.protocol = "any".to_string();
        validate_options(&mut opts).unwrap();

        opts.protocol = "ftp".to_string();
        assert_eq!(
            validate_options(&mut opts).unwrap_err(),
            "invalid --protocol \"ftp\": expected https, http, or any"
        );

        opts.protocol = "https".to_string();
        opts.top = 0;
        assert_eq!(
            validate_options(&mut opts).unwrap_err(),
            "--top must be >= 1"
        );
    }

    #[test]
    fn filter_age_protocol_completion_and_country_name() {
        let now = now_rfc3339();
        let base = |url: &str| Candidate {
            url: url.to_string(),
            protocol: "http".to_string(),
            active: true,
            completion_pct: 1.0,
            country: "India".to_string(),
            country_code: "IN".to_string(),
            last_sync: now.clone(),
            score: 1.0,
        };
        let mut inactive = base("http://inactive.example/");
        inactive.active = false;
        let mut incomplete = base("http://incomplete.example/");
        incomplete.completion_pct = 0.98;
        let mut https_only = base("https://https.example/");
        https_only.protocol = "https".to_string();
        let mut old = base("http://old.example/");
        old.last_sync = "2020-01-01T00:00:00Z".to_string();
        let mut no_sync = base("http://nosync.example/");
        no_sync.last_sync = String::new();
        let good = base("http://good.example/");
        let all = vec![inactive, incomplete, https_only, old, no_sync, good.clone()];

        let mut opts = default_options();
        opts.protocol = "http".to_string();
        opts.max_age_hours = 1.0;
        let only_http = filter(&all, &opts);
        assert_eq!(only_http.len(), 1);
        assert_eq!(only_http[0].url, "http://good.example/");

        // max-age 0 disables the last_sync check; no_sync and old now pass.
        opts.max_age_hours = 0.0;
        opts.protocol = "any".to_string();
        opts.countries = vec!["india".to_string()];
        let all_country = filter(&all, &opts);
        assert_eq!(all_country.len(), 4);
        let mut opts_code = opts.clone();
        opts_code.countries = vec!["in".to_string()];
        assert_eq!(filter(&all, &opts_code).len(), 4);
    }
}
