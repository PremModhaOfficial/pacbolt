use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::process::Command;
use std::time::Duration;

use crate::aur::{self, BinAlternative};
use crate::config;
use crate::util::{
    format_bytes, format_ts_ymd_hm, io_err_string, num_cpus, parse_timestamp, round_duration_str,
    which, Cancel, Ts, NS_PER_HOUR, NS_PER_MIN, NS_PER_SEC,
};

const TMPFS_MAGIC: i64 = 0x01021994;

#[derive(Clone, Debug, Default)]
pub struct Finding {
    pub severity: String,
    pub area: String,
    pub title: String,
    pub detail: String,
    pub fix: String,
}

#[derive(Clone, Debug, Default)]
pub struct UpgradeEvent {
    pub started_at: Option<Ts>,
    pub sync_duration_ns: i64,
    pub wait_duration_ns: i64,
    pub txn_duration_ns: i64,
    pub hooks_duration_ns: i64,
    pub total_duration_ns: i64,
    pub completed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct HookStat {
    pub name: String,
    pub count: usize,
    pub total_time_ns: i64,
    pub max_time_ns: i64,
}

#[derive(Clone, Debug, Default)]
pub struct LogSummary {
    pub recent_upgrades: Vec<UpgradeEvent>,
    pub slowest_hooks: Vec<HookStat>,
    pub total_upgrades: usize,
    pub avg_sync_ns: i64,
    pub avg_wait_ns: i64,
    pub avg_txn_ns: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub pacman: config::PacmanConfig,
    pub mirrorlist: config::Mirrorlist,
    pub makepkg: config::MakepkgConfig,
    pub reflector: config::ReflectorConfig,
    pub mkinitcpio: config::MkinitcpioConfig,
    pub log: LogSummary,
    pub cpus: usize,
    pub total_ram_bytes: u64,
    pub tmp_avail_bytes: u64,
    pub tmp_is_tmpfs: bool,
    pub foreign_count: usize,
    pub aur_bin_count: usize,
    pub aur_vcs_count: usize,
    pub aur_debug_count: usize,
    pub aur_bin_alts: Vec<BinAlternative>,
    pub ccache_installed: bool,
    pub reflector_timer: String,
    pub custom_hooks: Vec<String>,
    pub read_errors: Vec<String>,
    pub findings: Vec<Finding>,
    pub has_mirrorlist: bool,
    pub has_makepkg: bool,
}

#[derive(Default)]
struct ActiveHook {
    name: String,
    start: Ts,
    last_scriptlet_t: Option<Ts>,
}

#[derive(Default)]
struct ParserState {
    summary: LogSummary,
    hook_agg: HashMap<String, HookStat>,
    sync_start: Option<Ts>,
    upgrade_start: Option<Ts>,
    txn_start: Option<Ts>,
    txn_end: Option<Ts>,
    in_upgrade: bool,
    in_post_hooks: bool,
    had_txn_or_hook: bool,
    last_hook: Option<ActiveHook>,
    last_event_ts: Option<Ts>,
    cur: UpgradeEvent,
}

impl ParserState {
    fn record_hook_duration(&mut self, name: &str, d: i64) {
        if !(0..=30 * NS_PER_MIN).contains(&d) {
            return;
        }
        let st = self
            .hook_agg
            .entry(name.to_string())
            .or_insert_with(|| HookStat {
                name: name.to_string(),
                ..Default::default()
            });
        st.count += 1;
        st.total_time_ns += d;
        if d > st.max_time_ns {
            st.max_time_ns = d;
        }
        if self.in_post_hooks && self.in_upgrade {
            self.cur.hooks_duration_ns += d;
        }
    }

    fn flush_hook(&mut self, end: Option<Ts>) {
        if let Some(hook) = self.last_hook.take() {
            if let Some(end) = end {
                if !end.before(&hook.start) {
                    let d = end.sub_ns(&hook.start);
                    self.record_hook_duration(&hook.name, d);
                }
            }
        }
    }

    fn flush_trailing_hook(&mut self) {
        if let Some(hook) = self.last_hook.take() {
            if let Some(t) = hook.last_scriptlet_t {
                if !t.before(&hook.start) {
                    let d = t.sub_ns(&hook.start);
                    self.record_hook_duration(&hook.name, d);
                }
            }
        }
    }

    fn finalize_upgrade(&mut self, end: Option<Ts>, completed: bool) {
        if !self.in_upgrade {
            return;
        }
        if !completed && !self.had_txn_or_hook {
            self.in_upgrade = false;
            self.in_post_hooks = false;
            self.cur = UpgradeEvent::default();
            return;
        }
        self.cur.completed = completed;
        if completed {
            if let (Some(e), Some(s)) = (end, self.cur.started_at) {
                if !e.before(&s) {
                    let d = e.sub_ns(&s);
                    if (0..=12 * NS_PER_HOUR).contains(&d) {
                        self.cur.total_duration_ns = d;
                    }
                }
            }
        }
        let cur = std::mem::take(&mut self.cur);
        self.summary.recent_upgrades.push(cur);
        self.in_upgrade = false;
        self.in_post_hooks = false;
        self.had_txn_or_hook = false;
    }
}

pub(crate) fn split_log_line_fast(line: &str) -> Option<(&str, &str, &str)> {
    let bytes = line.as_bytes();
    if bytes.len() < 6 || bytes[0] != b'[' {
        return None;
    }
    let close1 = line.find(']')?;
    if close1 <= 1 {
        return None;
    }
    let raw_ts = &line[1..close1];
    let rest = line[close1 + 1..].trim();
    if rest.len() < 3 || !rest.starts_with('[') {
        return None;
    }
    let close2 = rest.find(']')?;
    if close2 <= 1 {
        return None;
    }
    Some((raw_ts, &rest[1..close2], rest[close2 + 1..].trim()))
}

pub(crate) fn extract_hook_name(msg: &str) -> String {
    let s = msg.strip_prefix("running '").unwrap_or(msg);
    match s.find('\'') {
        Some(idx) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

pub fn parse_pacman_log<R: BufRead>(mut reader: R) -> io::Result<LogSummary> {
    let mut st = ParserState::default();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.ends_with(b"\n") {
            buf.pop();
            if buf.ends_with(b"\r") {
                buf.pop();
            }
        }
        let line_owned = String::from_utf8_lossy(&buf).into_owned();
        let (raw_ts, tag, msg) = match split_log_line_fast(&line_owned) {
            Some(v) => v,
            None => continue,
        };

        if tag == "ALPM-SCRIPTLET" {
            if let Some(ref mut hook) = st.last_hook {
                if let Some(ts) = parse_timestamp(raw_ts) {
                    if !ts.before(&hook.start) {
                        hook.last_scriptlet_t = Some(ts);
                    }
                }
            }
            continue;
        }
        if tag != "PACMAN" && tag != "ALPM" {
            continue;
        }
        if tag == "ALPM"
            && st.last_hook.is_none()
            && !msg.starts_with("running '")
            && msg != "transaction started"
            && msg != "transaction completed"
        {
            continue;
        }
        let ts = match parse_timestamp(raw_ts) {
            Some(t) => t,
            None => continue,
        };

        if st.last_hook.is_some() {
            if tag == "PACMAN" && msg.starts_with("Running '") {
                st.flush_trailing_hook();
            } else if tag == "PACMAN"
                || (tag == "ALPM"
                    && (msg.starts_with("running '")
                        || msg.starts_with("transaction ")
                        || msg.starts_with("upgraded ")
                        || msg.starts_with("installed ")
                        || msg.starts_with("removed ")
                        || msg.starts_with("downgraded ")
                        || msg.starts_with("reinstalled ")))
            {
                st.flush_hook(Some(ts));
            }
        }

        if tag == "PACMAN" && msg == "synchronizing package lists" {
            st.sync_start = Some(ts);
        } else if tag == "PACMAN" && msg == "starting full system upgrade" {
            if st.in_upgrade {
                let end = st.last_event_ts;
                let completed = st.in_post_hooks;
                st.finalize_upgrade(end, completed);
            }
            st.in_upgrade = true;
            st.in_post_hooks = false;
            st.had_txn_or_hook = false;
            st.upgrade_start = Some(ts);
            st.cur = UpgradeEvent {
                started_at: Some(ts),
                ..Default::default()
            };
            if let Some(ss) = st.sync_start {
                if !ts.before(&ss) {
                    let d = ts.sub_ns(&ss);
                    if d <= 30 * NS_PER_MIN {
                        st.cur.sync_duration_ns = d;
                        st.cur.started_at = Some(ss);
                    }
                }
            }
            st.sync_start = None;
        } else if tag == "ALPM" && msg.starts_with("running '") {
            let name = extract_hook_name(msg);
            st.last_hook = Some(ActiveHook {
                name,
                start: ts,
                last_scriptlet_t: None,
            });
            if st.in_upgrade {
                st.had_txn_or_hook = true;
                if st.txn_start.is_none() && !st.in_post_hooks && st.cur.wait_duration_ns == 0 {
                    if let Some(us) = st.upgrade_start {
                        if !ts.before(&us) {
                            let d = ts.sub_ns(&us);
                            if d <= 2 * NS_PER_HOUR {
                                st.cur.wait_duration_ns = d;
                            }
                        }
                    }
                }
            }
        } else if tag == "ALPM" && msg == "transaction started" {
            st.txn_start = Some(ts);
            if st.in_upgrade {
                st.had_txn_or_hook = true;
                if st.cur.wait_duration_ns == 0 {
                    if let Some(us) = st.upgrade_start {
                        if !ts.before(&us) {
                            let d = ts.sub_ns(&us);
                            if d <= 2 * NS_PER_HOUR {
                                st.cur.wait_duration_ns = d;
                            }
                        }
                    }
                }
            }
        } else if tag == "ALPM" && msg == "transaction completed" {
            st.txn_end = Some(ts);
            if st.in_upgrade {
                if let Some(ts0) = st.txn_start {
                    if !ts.before(&ts0) {
                        let d = ts.sub_ns(&ts0);
                        if d <= 2 * NS_PER_HOUR {
                            st.cur.txn_duration_ns = d;
                        }
                    }
                }
            }
            st.in_post_hooks = true;
            st.txn_start = None;
        } else if tag == "PACMAN" && msg.starts_with("Running '") {
            if st.in_upgrade && st.in_post_hooks {
                let mut end = st.txn_end;
                if let Some(le) = st.last_event_ts {
                    match end {
                        Some(e) if !le.after(&e) => {}
                        _ => end = Some(le),
                    }
                }
                st.finalize_upgrade(end, true);
            } else if st.in_upgrade {
                st.finalize_upgrade(Some(ts), false);
            }
        }
        if st.last_event_ts.map(|le| !ts.before(&le)).unwrap_or(true) {
            st.last_event_ts = Some(ts);
        }
    }

    st.flush_trailing_hook();
    if st.in_upgrade {
        let end = st.last_event_ts;
        let completed = st.in_post_hooks;
        st.finalize_upgrade(end, completed);
    }

    let mut sync_sum = 0i64;
    let mut wait_sum = 0i64;
    let mut txn_sum = 0i64;
    let mut completed_n = 0i64;
    st.summary.total_upgrades = st.summary.recent_upgrades.len();
    for ev in &st.summary.recent_upgrades {
        if !ev.completed {
            continue;
        }
        sync_sum += ev.sync_duration_ns;
        wait_sum += ev.wait_duration_ns;
        txn_sum += ev.txn_duration_ns;
        completed_n += 1;
    }
    if completed_n > 0 {
        st.summary.avg_sync_ns = sync_sum / completed_n;
        st.summary.avg_wait_ns = wait_sum / completed_n;
        st.summary.avg_txn_ns = txn_sum / completed_n;
    }
    if st.summary.recent_upgrades.len() > 8 {
        let drop_n = st.summary.recent_upgrades.len() - 8;
        st.summary.recent_upgrades.drain(0..drop_n);
    }
    let mut hooks: Vec<HookStat> = st
        .hook_agg
        .into_values()
        .filter(|h| h.total_time_ns > 0)
        .collect();
    hooks.sort_by(|a, b| {
        if a.total_time_ns != b.total_time_ns {
            b.total_time_ns.cmp(&a.total_time_ns)
        } else {
            a.name.cmp(&b.name)
        }
    });
    if hooks.len() > 8 {
        hooks.truncate(8);
    }
    st.summary.slowest_hooks = hooks;
    Ok(st.summary)
}

fn read_mem_total_bytes(path: &str) -> u64 {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return 0,
    };
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        if line.starts_with("MemTotal:") {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 2 {
                if let Ok(kb) = fields[1].parse::<u64>() {
                    return kb * 1024;
                }
            }
        }
    }
    0
}

fn read_tmp_info() -> (u64, bool) {
    let cpath = match CString::new("/tmp") {
        Ok(c) => c,
        Err(_) => return (0, false),
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return (0, false);
    }
    let avail = (st.f_bavail as u64).saturating_mul(st.f_bsize as u64);
    (avail, st.f_type as i64 == TMPFS_MAGIC)
}

fn list_dir_files(dir: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if !is_dir {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    names
}

fn read_reflector_timer_state() -> String {
    match Command::new("systemctl")
        .args(["is-enabled", "reflector.timer"])
        .output()
    {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() {
                if !s.is_empty() {
                    return s;
                }
                "unknown".to_string()
            } else {
                s
            }
        }
        Err(_) => "unknown".to_string(),
    }
}

struct AurDiag {
    err: Option<String>,
    foreign_count: usize,
    bin_count: usize,
    vcs_count: usize,
    debug_count: usize,
    alts: Vec<BinAlternative>,
}

pub fn run(cancel: &Cancel) -> Result<Report, String> {
    let _ = cancel;
    let mut rep = Report {
        cpus: num_cpus(),
        ..Default::default()
    };

    rep.pacman = config::parse_pacman_conf("/etc/pacman.conf")
        .map_err(|e| format!("read /etc/pacman.conf: {}", e))?;

    let mut read_errors: Vec<String> = Vec::new();

    match config::parse_mirrorlist("/etc/pacman.d/mirrorlist") {
        Ok(ml) => {
            rep.mirrorlist = ml;
            rep.has_mirrorlist = true;
        }
        Err(e) => read_errors.push(format!("mirrorlist: {}", e)),
    }
    match config::parse_makepkg_conf("/etc/makepkg.conf") {
        Ok(mk) => {
            rep.makepkg = mk;
            rep.has_makepkg = true;
        }
        Err(e) => read_errors.push(format!("makepkg.conf: {}", e)),
    }
    match config::parse_reflector_conf("/etc/xdg/reflector/reflector.conf") {
        Ok(rf) => rep.reflector = rf,
        Err(e) => read_errors.push(format!("reflector.conf: {}", e)),
    }
    if let Ok(mki) = config::parse_mkinitcpio_conf("/etc/mkinitcpio.conf", "/etc/mkinitcpio.d") {
        rep.mkinitcpio = mki;
    }

    rep.total_ram_bytes = read_mem_total_bytes("/proc/meminfo");
    let (tmp_avail, tmp_is_tmpfs) = read_tmp_info();
    rep.tmp_avail_bytes = tmp_avail;
    rep.tmp_is_tmpfs = tmp_is_tmpfs;
    rep.ccache_installed = which("ccache").is_some();
    rep.custom_hooks = list_dir_files("/etc/pacman.d/hooks");

    let log_handle = std::thread::spawn(|| -> Result<LogSummary, String> {
        let file = File::open("/var/log/pacman.log").map_err(|e| {
            format!(
                "pacman.log: open /var/log/pacman.log: {}",
                io_err_string(&e)
            )
        })?;
        parse_pacman_log(BufReader::new(file)).map_err(|e| format!("pacman.log parse: {}", e))
    });
    let aur_handle = std::thread::spawn(|| -> AurDiag {
        let mut diag = AurDiag {
            err: None,
            foreign_count: 0,
            bin_count: 0,
            vcs_count: 0,
            debug_count: 0,
            alts: Vec::new(),
        };
        let rpc_ctx = Cancel::with_deadline(Duration::from_secs(6));
        let foreign = match aur::list_foreign(&rpc_ctx) {
            Ok(f) => f,
            Err(e) => {
                diag.err = Some(format!("pacman -Qm: {}", e));
                return diag;
            }
        };
        for f in &foreign {
            if f.name.ends_with("-debug") {
                diag.debug_count += 1;
            } else if aur::is_bin_package(&f.name) {
                diag.bin_count += 1;
            } else if aur::is_vcs_package(&f.name) {
                diag.vcs_count += 1;
            }
        }
        let alts = aur::find_bin_alternatives(&rpc_ctx, &foreign, &aur::default_rpc_url())
            .unwrap_or_default();
        diag.foreign_count = foreign.len();
        diag.alts = alts;
        diag
    });
    let timer_handle = std::thread::spawn(read_reflector_timer_state);

    let log_res = log_handle
        .join()
        .unwrap_or_else(|_| Err("pacman.log parse: thread panicked".to_string()));
    match log_res {
        Ok(sum) => rep.log = sum,
        Err(msg) => read_errors.push(msg),
    }
    if let Ok(diag) = aur_handle.join() {
        if let Some(e) = diag.err {
            read_errors.push(e);
        } else {
            rep.foreign_count = diag.foreign_count;
            rep.aur_bin_count = diag.bin_count;
            rep.aur_vcs_count = diag.vcs_count;
            rep.aur_debug_count = diag.debug_count;
            rep.aur_bin_alts = diag.alts;
        }
    }
    rep.reflector_timer = timer_handle
        .join()
        .unwrap_or_else(|_| "unknown".to_string());
    rep.read_errors = read_errors;
    rep.findings = analyze(&rep);
    Ok(rep)
}

fn host_from_url(raw: &str) -> String {
    let replaced = raw.replace("$repo", "extra");
    match crate::net::parse_url(&replaced) {
        Ok(u) if !u.host.is_empty() => u.host_port(),
        _ => raw.to_string(),
    }
}

fn severity_rank(sev: &str) -> u8 {
    match sev {
        "CRITICAL" => 0,
        "WARN" => 1,
        "INFO" => 2,
        "OK" => 3,
        _ => 4,
    }
}

fn analyze(rep: &Report) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    let mut add = |severity: &str, area: &str, title: String, detail: String, fix: String| {
        out.push(Finding {
            severity: severity.to_string(),
            area: area.to_string(),
            title,
            detail,
            fix,
        });
    };

    if rep.has_mirrorlist {
        if !rep.mirrorlist.reflector_cmd.is_empty() {
            let cmd = &rep.mirrorlist.reflector_cmd;
            if cmd.contains("--sort score") && !cmd.contains("--country") {
                add(
                    "CRITICAL",
                    "Mirrors",
                    "Mirrorlist sorted by global score without country filter".to_string(),
                    format!("Last generated with: {}", cmd),
                    "Run: pacbolt mirrors --top 15 --apply  (2-stage TTFB + throughput benchmark)"
                        .to_string(),
                );
            } else if cmd.contains("--sort age") && !cmd.contains("--country") {
                add(
                    "CRITICAL",
                    "Mirrors",
                    "Mirrorlist sorted by sync age, not download speed".to_string(),
                    format!("Last generated with: {}", cmd),
                    "Run: pacbolt mirrors --top 15 --apply".to_string(),
                );
            }
        }
        if rep.mirrorlist.servers.is_empty() {
            add(
                "CRITICAL",
                "Mirrors",
                "No active mirrors found in /etc/pacman.d/mirrorlist".to_string(),
                "pacman cannot download updates without Server entries.".to_string(),
                "Run: pacbolt mirrors --top 15 --apply".to_string(),
            );
        } else {
            let http_count = rep
                .mirrorlist
                .servers
                .iter()
                .filter(|s| s.starts_with("http://"))
                .count();
            let top_host = host_from_url(&rep.mirrorlist.servers[0]);
            if http_count > 0 {
                add(
                    "INFO",
                    "Mirrors",
                    format!(
                        "{}/{} mirrors use plain HTTP (top: {})",
                        http_count,
                        rep.mirrorlist.servers.len(),
                        top_host
                    ),
                    "HTTPS mirrors are recommended for transport integrity/privacy.".to_string(),
                    "Run: pacbolt mirrors --protocol https --top 15 --apply".to_string(),
                );
            } else {
                add(
                    "OK",
                    "Mirrors",
                    format!(
                        "{} HTTPS mirrors configured (top: {})",
                        rep.mirrorlist.servers.len(),
                        top_host
                    ),
                    String::new(),
                    String::new(),
                );
            }
        }
    }

    if rep.reflector_timer == "enabled"
        && rep.reflector.exists
        && (rep.reflector.sort != "rate" || rep.reflector.country.is_empty())
    {
        add(
            "WARN",
            "Reflector",
            "reflector.timer will overwrite your mirrorlist with unbenchmarked mirrors".to_string(),
            format!(
                "reflector.conf uses --sort {:?} --country {:?} --latest {:?}",
                rep.reflector.sort, rep.reflector.country, rep.reflector.latest
            ),
            "Run: pacbolt tune --countries <YourCountry>  (switches reflector.conf to --sort rate)"
                .to_string(),
        );
    }

    if rep.pacman.parallel_downloads <= 1 {
        add(
            "CRITICAL",
            "Pacman",
            "ParallelDownloads is disabled (1 at a time)".to_string(),
            "Single-stream downloads are bottlenecked by per-connection latency and slow mirrors."
                .to_string(),
            "Run: pacbolt tune  (raises ParallelDownloads to 10) and use `pacbolt update`"
                .to_string(),
        );
    } else if rep.pacman.parallel_downloads < 10 {
        add(
            "WARN",
            "Pacman",
            format!(
                "ParallelDownloads = {} (can be raised for faster downloads)",
                rep.pacman.parallel_downloads
            ),
            "Even with ParallelDownloads, pacman hits one mirror per file sequentially on fallback. `pacbolt update` load-balances across multiple fast mirrors concurrently.".to_string(),
            "Run: pacbolt tune  (raises ParallelDownloads to 10) and use `pacbolt update`".to_string(),
        );
    } else {
        add(
            "OK",
            "Pacman",
            format!("ParallelDownloads = {}", rep.pacman.parallel_downloads),
            String::new(),
            String::new(),
        );
    }

    if rep.log.avg_sync_ns >= 15 * NS_PER_SEC {
        add(
            "CRITICAL",
            "Timing",
            format!(
                "DB sync averages {} (should be <5s)",
                round_duration_str(rep.log.avg_sync_ns)
            ),
            "Slow repository metadata downloads indicate poor mirror latency or a slow custom repo.".to_string(),
            "Run: pacbolt mirrors --top 15 --apply".to_string(),
        );
    }
    if rep.log.avg_wait_ns >= 30 * NS_PER_SEC
        && rep.log.avg_wait_ns > rep.log.avg_txn_ns.saturating_mul(2)
    {
        add(
            "WARN",
            "Timing",
            format!(
                "Download/pre-transaction phase averages {} vs {} to install",
                round_duration_str(rep.log.avg_wait_ns),
                round_duration_str(rep.log.avg_txn_ns)
            ),
            "Most update wall time is spent fetching packages rather than extracting/installing them.".to_string(),
            "Use `pacbolt update` for parallel multi-mirror downloads with automatic slow-mirror failover".to_string(),
        );
    }

    for repo in &rep.pacman.repos {
        if config::is_official_repo(&repo.name) {
            continue;
        }
        if !repo.servers.is_empty() {
            add(
                "INFO",
                "Repos",
                format!(
                    "Custom repo [{}] configured ({})",
                    repo.name,
                    host_from_url(&repo.servers[0])
                ),
                "Custom single-server repos can stall `pacman -Sy` if slow or unreachable."
                    .to_string(),
                "Check response time if DB sync hangs".to_string(),
            );
        }
    }

    if rep.has_makepkg {
        if !rep.makepkg.has_makeflags {
            let sev = if rep.foreign_count >= 15 {
                "CRITICAL"
            } else {
                "WARN"
            };
            add(
                sev,
                "AUR/Makepkg",
                format!(
                    "MAKEFLAGS is unset (single-threaded builds on {} CPUs with {} foreign packages)",
                    rep.cpus, rep.foreign_count
                ),
                "AUR packages compiled from source run with `-j1` by default, multiplying build times dramatically.".to_string(),
                format!(
                    "Run: pacbolt tune  (writes /etc/makepkg.conf.d/99-pacbolt.conf with MAKEFLAGS=\"-j{}\")",
                    rep.cpus
                ),
            );
        }
        if !rep.makepkg.has_build_dir && rep.tmp_is_tmpfs && rep.tmp_avail_bytes >= 4 << 30 {
            add(
                "INFO",
                "AUR/Makepkg",
                format!(
                    "BUILDDIR is unset ({} free on /tmp tmpfs)",
                    format_bytes(rep.tmp_avail_bytes)
                ),
                "Building small/medium AUR packages in RAM avoids disk I/O overhead.".to_string(),
                "Run: pacbolt tune --with-tmpfs".to_string(),
            );
        }
        if !rep.makepkg.pkg_ext.is_empty() && rep.makepkg.pkg_ext != ".pkg.tar" {
            add(
                "INFO",
                "AUR/Makepkg",
                format!(
                    "PKGEXT='{}' compresses locally built AUR packages before immediate install",
                    rep.makepkg.pkg_ext
                ),
                "Setting PKGEXT='.pkg.tar' skips compression/decompression for local AUR installs (huge win for -bin browsers/apps).".to_string(),
                "Run: pacbolt tune".to_string(),
            );
        }
        if rep.makepkg.debug_enabled {
            let detail = if rep.aur_debug_count > 0 {
                format!(
                    "You currently have {} installed -debug package(s) from OPTIONS=(debug).",
                    rep.aur_debug_count
                )
            } else {
                "makepkg OPTIONS includes 'debug', spending extra time stripping & packing unused -debug packages.".to_string()
            };
            add(
                "WARN",
                "AUR/Makepkg",
                "OPTIONS enables 'debug' symbol packages on every AUR build".to_string(),
                detail,
                "Run: pacbolt tune  (adds OPTIONS+=(!debug) drop-in)".to_string(),
            );
        }
        if rep.makepkg.lto_enabled && rep.foreign_count > 0 {
            add(
                "INFO",
                "AUR/Makepkg",
                "OPTIONS enables 'lto' (Link-Time Optimization) for AUR builds".to_string(),
                "LTO can significantly slow down linking on large C/C++/Rust AUR packages."
                    .to_string(),
                "Optional: run `pacbolt tune --disable-lto` for faster source builds".to_string(),
            );
        }
        if !rep.ccache_installed && rep.foreign_count >= 10 {
            add(
                "INFO",
                "AUR/Makepkg",
                "ccache is not installed (rebuilds C/C++ AUR & -git packages from scratch)"
                    .to_string(),
                "Installing ccache speeds up repeated rebuilds of packages like -git sources."
                    .to_string(),
                "sudo pacman -S ccache  (then `pacbolt tune --apply` enables BUILDENV+=(ccache))"
                    .to_string(),
            );
        }
    }

    if !rep.aur_bin_alts.is_empty() {
        let mut pairs: Vec<String> = Vec::new();
        for (i, a) in rep.aur_bin_alts.iter().enumerate() {
            if i >= 6 {
                pairs.push(format!("+{} more", rep.aur_bin_alts.len() - i));
                break;
            }
            pairs.push(format!("{} -> {}", a.installed_name, a.bin_name));
        }
        add(
            "WARN",
            "AUR",
            format!(
                "{} source-built AUR package(s) have prebuilt -bin alternatives",
                rep.aur_bin_alts.len()
            ),
            format!("Avoid compiling from source: {}", pairs.join(", ")),
            "Run: pacbolt aur --bin-alts  for the full list".to_string(),
        );
    }

    if rep.mkinitcpio.presets.len() > 1 {
        add(
            "INFO",
            "Hooks",
            format!(
                "{} kernel presets installed ({})",
                rep.mkinitcpio.presets.len(),
                rep.mkinitcpio.presets.join(", ")
            ),
            "Every kernel or initramfs-related update rebuilds initramfs images for all installed kernels.".to_string(),
            "Remove unused kernels if you don't need them as a fallback".to_string(),
        );
    }
    if !rep.custom_hooks.is_empty() {
        add(
            "INFO",
            "Hooks",
            format!(
                "{} custom pacman hooks in /etc/pacman.d/hooks ({})",
                rep.custom_hooks.len(),
                rep.custom_hooks.join(", ")
            ),
            "Custom hooks run synchronously on matching package transactions.".to_string(),
            String::new(),
        );
    }
    let _ = &mut add;
    out.sort_by_key(|f| severity_rank(&f.severity));
    out
}

pub fn format_report(rep: &Report) -> String {
    let mut b = String::new();
    b.push_str("=== pacbolt Diagnostic Report ===\n");
    b.push_str(&format!(
        "System: {} CPUs | RAM: {} | Foreign (AUR): {} ({} bin, {} vcs, {} debug) | reflector.timer: {}\n",
        rep.cpus,
        format_bytes(rep.total_ram_bytes),
        rep.foreign_count,
        rep.aur_bin_count,
        rep.aur_vcs_count,
        rep.aur_debug_count,
        rep.reflector_timer
    ));
    if rep.tmp_is_tmpfs {
        b.push_str(&format!(
            "/tmp:   tmpfs ({} available)\n",
            format_bytes(rep.tmp_avail_bytes)
        ));
    }
    b.push_str(&format!(
        "Pacman: ParallelDownloads={} | Mirrors={} | Repos={}\n",
        rep.pacman.parallel_downloads,
        rep.mirrorlist.servers.len(),
        rep.pacman.repos.len()
    ));
    if rep.makepkg.has_makeflags {
        b.push_str(&format!(
            "Makepkg: MAKEFLAGS={:?} | PKGEXT={:?}\n",
            rep.makepkg.makeflags, rep.makepkg.pkg_ext
        ));
    } else {
        b.push_str(&format!(
            "Makepkg: MAKEFLAGS=(unset) | PKGEXT={:?}\n",
            rep.makepkg.pkg_ext
        ));
    }
    if !rep.read_errors.is_empty() {
        b.push_str("\n--- Read Warnings ---\n");
        for e in &rep.read_errors {
            b.push_str(&format!("  ! {}\n", e));
        }
    }
    if rep.log.total_upgrades > 0 {
        b.push_str("\n--- Recent Upgrade Timings (/var/log/pacman.log) ---\n");
        b.push_str(&format!(
            "Upgrades parsed: {} | Avg Sync: {} | Avg Download/Wait: {} | Avg Install: {}\n",
            rep.log.total_upgrades,
            round_duration_str(rep.log.avg_sync_ns),
            round_duration_str(rep.log.avg_wait_ns),
            round_duration_str(rep.log.avg_txn_ns)
        ));
        for ev in &rep.log.recent_upgrades {
            let status = if ev.completed { "ok" } else { "incomplete" };
            let started = match ev.started_at {
                Some(ts) => format_ts_ymd_hm(&ts),
                None => "0001-01-01 00:00".to_string(),
            };
            b.push_str(&format!(
                "  {}  sync={:<7} wait={:<8} txn={:<7} hooks={:<7} [{}]\n",
                started,
                round_duration_str(ev.sync_duration_ns),
                round_duration_str(ev.wait_duration_ns),
                round_duration_str(ev.txn_duration_ns),
                round_duration_str(ev.hooks_duration_ns),
                status
            ));
        }
    }
    if !rep.log.slowest_hooks.is_empty() {
        b.push_str("\n--- Slowest ALPM Hooks ---\n");
        for h in &rep.log.slowest_hooks {
            b.push_str(&format!(
                "  {:<34} total={:<8} max={:<7} runs={}\n",
                h.name,
                round_duration_str(h.total_time_ns),
                round_duration_str(h.max_time_ns),
                h.count
            ));
        }
    }
    b.push_str("\n--- Findings & Fixes ---\n");
    let mut sorted_findings: Vec<&Finding> = rep.findings.iter().collect();
    sorted_findings.sort_by_key(|f| severity_rank(&f.severity));
    for f in sorted_findings {
        b.push_str(&format!(
            "[{:<8}] {:<11} {}\n",
            f.severity,
            format!("{}:", f.area),
            f.title
        ));
        if !f.detail.is_empty() {
            b.push_str(&format!("           {}\n", f.detail));
        }
        if !f.fix.is_empty() {
            b.push_str(&format!("           -> {}\n", f.fix));
        }
    }
    b
}

#[allow(dead_code)]
fn _read_to_end_unused(mut r: impl Read) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    r.read_to_end(&mut v)?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacman_log_parser_filters_noop_and_handles_hooks() {
        let sample = [
            "[2026-12-22T09:00:00+0530] [PACMAN] Running 'pacman -Syu'",
            "[2026-12-22T09:00:00+0530] [PACMAN] synchronizing package lists",
            "[2026-12-22T09:00:02+0530] [PACMAN] starting full system upgrade",
            "[2026-12-22T10:08:43+0530] [PACMAN] Running 'pacman -Syu'",
            "[2026-12-22T10:08:43+0530] [PACMAN] synchronizing package lists",
            "[2026-12-22T10:09:13+0530] [PACMAN] starting full system upgrade",
            "[2026-12-22T10:10:13+0530] [ALPM] running '00-timeshift-autosnap.hook'...",
            "[2026-12-22T10:10:15+0530] [ALPM] transaction started",
            "[2026-12-22T10:10:25+0530] [ALPM] transaction completed",
            "[2026-12-22T10:10:25+0530] [ALPM] running '90-mkinitcpio-install.hook'...",
            "[2026-12-22T10:10:37+0530] [ALPM] running 'zz-snap-pac-post.hook'...",
            "[2026-12-22T10:10:40+0530] [ALPM-SCRIPTLET] ==> post snapshot 42 created",
            "[2026-12-22T10:30:00+0530] [PACMAN] Running 'pacman -Q'",
        ]
        .join("\n");
        let sum = parse_pacman_log(sample.as_bytes()).unwrap();
        assert_eq!(sum.total_upgrades, 1);
        let ev = &sum.recent_upgrades[0];
        assert_eq!(ev.sync_duration_ns, 30 * NS_PER_SEC);
        assert_eq!(ev.wait_duration_ns, 60 * NS_PER_SEC);
        assert_eq!(ev.txn_duration_ns, 10 * NS_PER_SEC);
        assert_eq!(ev.hooks_duration_ns, 15 * NS_PER_SEC);
        assert!(ev.completed);
        assert_eq!(sum.slowest_hooks[0].name, "90-mkinitcpio-install.hook");
    }

    #[test]
    fn log_parser_handles_multiline_and_missing_newline() {
        let sample = "[2026-01-01T00:00:00+0000] [PACMAN] Running 'pacman -Syu'\n[2026-01-01T00:00:01+0000] [PACMAN] starting full system upgrade\n[2026-01-01T00:00:02+0000] [ALPM] transaction started\n[2026-01-01T00:00:05+0000] [ALPM] transaction completed\n[2026-01-01T00:01:00+0000] [PACMAN] Running 'pacman -Q'";
        let sum = parse_pacman_log(sample.as_bytes()).unwrap();
        assert_eq!(sum.total_upgrades, 1);
        let ev = &sum.recent_upgrades[0];
        assert_eq!(ev.txn_duration_ns, 3 * NS_PER_SEC);
        assert!(ev.completed);
        assert_eq!(sum.avg_txn_ns, 3 * NS_PER_SEC);
    }

    #[test]
    fn report_formatting_contains_sections() {
        let rep = Report {
            cpus: 16,
            total_ram_bytes: 15 * (1 << 30),
            tmp_is_tmpfs: true,
            tmp_avail_bytes: 7 * (1 << 30),
            pacman: config::PacmanConfig {
                parallel_downloads: 5,
                ..Default::default()
            },
            ..Default::default()
        };
        let text = format_report(&rep);
        assert!(text.contains("=== pacbolt Diagnostic Report ==="));
        assert!(text.contains("System: 16 CPUs | RAM: 15.0 GiB"));
        assert!(text.contains("Pacman: ParallelDownloads=5 | Mirrors=0 | Repos=0"));
        assert!(text.contains("--- Findings & Fixes ---"));
    }

    #[test]
    fn format_report_sorts_unsorted_findings_by_severity() {
        let mk = |severity: &str| Finding {
            severity: severity.to_string(),
            area: "Test".to_string(),
            title: format!("{} finding", severity),
            ..Default::default()
        };
        let rep = Report {
            findings: vec![mk("OK"), mk("INFO"), mk("WARN"), mk("CRITICAL")],
            ..Default::default()
        };
        let text = format_report(&rep);
        let crit = text.find("CRITICAL finding").unwrap();
        let warn = text.find("WARN finding").unwrap();
        let info = text.find("INFO finding").unwrap();
        let ok = text.find("OK finding").unwrap();
        assert!(
            crit < warn && warn < info && info < ok,
            "crit={} warn={} info={} ok={}\n{}",
            crit,
            warn,
            info,
            ok,
            text
        );
    }

    #[test]
    fn analyze_flags_key_risks() {
        let rep = Report {
            cpus: 8,
            has_mirrorlist: true,
            mirrorlist: config::Mirrorlist {
                servers: vec![
                    "https://m1.example/$repo/os/$arch".to_string(),
                    "http://m2.example/$repo/os/$arch".to_string(),
                ],
                reflector_cmd: "reflector --sort score".to_string(),
                ..Default::default()
            },
            reflector: config::ReflectorConfig {
                exists: true,
                sort: "age".to_string(),
                latest: "5".to_string(),
                ..Default::default()
            },
            reflector_timer: "enabled".to_string(),
            pacman: config::PacmanConfig {
                parallel_downloads: 1,
                ..Default::default()
            },
            has_makepkg: true,
            makepkg: config::MakepkgConfig {
                pkg_ext: ".pkg.tar.zst".to_string(),
                debug_enabled: true,
                lto_enabled: true,
                ..Default::default()
            },
            foreign_count: 20,
            ccache_installed: false,
            tmp_is_tmpfs: true,
            tmp_avail_bytes: 8 << 30,
            aur_bin_alts: vec![BinAlternative {
                installed_name: "yay".to_string(),
                bin_name: "yay-bin".to_string(),
                bin_version: "1".to_string(),
                bin_votes: 100,
            }],
            ..Default::default()
        };
        let findings = analyze(&rep);
        assert!(findings
            .iter()
            .any(|f| f.area == "Mirrors" && f.severity == "CRITICAL"));
        assert!(findings
            .iter()
            .any(|f| f.area == "Mirrors" && f.title.contains("1/2 mirrors use plain HTTP")));
        assert!(
            findings
                .windows(2)
                .all(|w| severity_rank(&w[0].severity) <= severity_rank(&w[1].severity)),
            "findings not severity-ranked: {:?}",
            findings.iter().map(|f| &f.severity).collect::<Vec<_>>()
        );
        let crit = findings
            .iter()
            .position(|f| f.severity == "CRITICAL")
            .expect("CRITICAL finding present");
        let warn = findings
            .iter()
            .position(|f| f.severity == "WARN")
            .expect("WARN finding present");
        let info = findings
            .iter()
            .position(|f| f.severity == "INFO")
            .expect("INFO finding present");
        assert!(
            crit < warn && warn < info,
            "crit={} warn={} info={}",
            crit,
            warn,
            info
        );
        assert!(findings
            .iter()
            .any(|f| f.area == "Reflector" && f.severity == "WARN"));
        assert!(findings
            .iter()
            .any(|f| f.area == "Pacman" && f.severity == "CRITICAL"));
        assert!(findings
            .iter()
            .any(|f| f.area == "AUR/Makepkg" && f.title.contains("MAKEFLAGS is unset")));
        assert!(findings
            .iter()
            .any(|f| f.area == "AUR" && f.title.contains("prebuilt -bin")));
    }

    #[test]
    fn log_parser_marks_incomplete_upgrade() {
        let sample = "[2026-01-01T00:00:00+0000] [PACMAN] Running 'pacman -Syu'\n[2026-01-01T00:00:01+0000] [PACMAN] starting full system upgrade\n[2026-01-01T00:00:02+0000] [ALPM] transaction started\n";
        let sum = parse_pacman_log(sample.as_bytes()).unwrap();
        assert_eq!(sum.total_upgrades, 1);
        assert!(!sum.recent_upgrades[0].completed);
        assert_eq!(sum.recent_upgrades[0].txn_duration_ns, 0);
    }

    #[test]
    fn log_line_helpers_edges() {
        assert!(split_log_line_fast("short").is_none());
        assert!(split_log_line_fast("[ts] nope").is_none());
        assert!(split_log_line_fast("[x] []").is_none());
        assert!(split_log_line_fast("[ts] [P").is_none());
        assert_eq!(
            split_log_line_fast("[x] [PACMAN] hi"),
            Some(("x", "PACMAN", "hi"))
        );
        assert_eq!(split_log_line_fast("[ts] [P]"), Some(("ts", "P", "")));
        let (ts, tag, msg) =
            split_log_line_fast("[2026-01-01T00:00:00Z] [PACMAN] synchronizing package lists")
                .unwrap();
        assert_eq!(ts, "2026-01-01T00:00:00Z");
        assert_eq!(tag, "PACMAN");
        assert_eq!(msg, "synchronizing package lists");
        assert_eq!(extract_hook_name("running 'foo.hook'..."), "foo.hook");
        assert_eq!(extract_hook_name("running 'noquote"), "noquote");
    }

    #[test]
    fn analyze_clean_system_and_missing_mirrorlist() {
        let rep = Report {
            cpus: 8,
            pacman: config::PacmanConfig {
                parallel_downloads: 10,
                ..Default::default()
            },
            ..Default::default()
        };
        let findings = analyze(&rep);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, "OK");
        assert_eq!(findings[0].area, "Pacman");
        assert_eq!(findings[0].title, "ParallelDownloads = 10");

        let mut empty_ml = rep.clone();
        empty_ml.has_mirrorlist = true;
        let findings = analyze(&empty_ml);
        assert!(findings
            .iter()
            .any(|f| f.area == "Mirrors" && f.severity == "CRITICAL"));
    }

    #[test]
    fn hook_aggregation_counts_totals_and_ignores_long_hooks() {
        let sample = [
            "[2026-01-01T00:00:00+0000] [PACMAN] Running 'pacman -Syu'",
            "[2026-01-01T00:00:01+0000] [PACMAN] starting full system upgrade",
            "[2026-01-01T00:00:02+0000] [ALPM] transaction started",
            "[2026-01-01T00:00:03+0000] [ALPM] transaction completed",
            "[2026-01-01T00:00:03+0000] [ALPM] running 'a.hook'...",
            "[2026-01-01T00:00:06+0000] [ALPM] running 'b.hook'...",
            "[2026-01-01T00:00:07+0000] [ALPM-SCRIPTLET] b output",
            "[2026-01-01T00:00:10+0000] [PACMAN] Running 'pacman -Q'",
            "[2026-01-01T01:00:00+0000] [PACMAN] Running 'pacman -Syu'",
            "[2026-01-01T01:00:01+0000] [PACMAN] starting full system upgrade",
            "[2026-01-01T01:00:02+0000] [ALPM] transaction started",
            "[2026-01-01T01:00:03+0000] [ALPM] transaction completed",
            "[2026-01-01T01:00:03+0000] [ALPM] running 'a.hook'...",
            "[2026-01-01T01:00:08+0000] [ALPM] running 'b.hook'...",
            "[2026-01-01T01:00:09+0000] [PACMAN] Running 'pacman -Q'",
        ]
        .join("\n");
        let sum = parse_pacman_log(sample.as_bytes()).unwrap();
        let a = sum
            .slowest_hooks
            .iter()
            .find(|h| h.name == "a.hook")
            .unwrap();
        assert_eq!(a.count, 2);
        assert_eq!(a.total_time_ns, 8 * NS_PER_SEC);
        assert_eq!(a.max_time_ns, 5 * NS_PER_SEC);
        let b = sum
            .slowest_hooks
            .iter()
            .find(|h| h.name == "b.hook")
            .unwrap();
        assert_eq!(b.count, 1);
        assert_eq!(b.total_time_ns, NS_PER_SEC);
    }
}
