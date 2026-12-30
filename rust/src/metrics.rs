use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::util::{ensure_private_dir, join_paths, path_dir};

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
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MirrorMetric {
    pub host: String,
    pub downloads: usize,
    pub failures: usize,
    pub bytes: i64,
    pub ewma_mbs: f64,
    pub cooldown: bool,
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
    pub pkg_files: usize,
    #[serde(default)]
    pub error: String,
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
    pub mirrors: Vec<MirrorMetric>,
    #[serde(default)]
    pub aur_packages: Vec<AurPkgMetric>,
    #[serde(default)]
    pub spans: Vec<SpanRecord>,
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

/// Append a `RunRecord` to the persistent JSONL ledger (best-effort) and optionally
/// write a pretty JSON snapshot to `extra_json_path`. Returns the ledger path if written.
pub fn record_run(rec: &RunRecord, extra_json_path: &str) -> Option<String> {
    if !extra_json_path.is_empty() {
        let parent = path_dir(extra_json_path);
        if !parent.is_empty() && parent != "." {
            let _ = fs::create_dir_all(&parent);
        }
        if let Ok(pretty) = serde_json::to_string_pretty(rec) {
            let _ = fs::write(extra_json_path, format!("{}\n", pretty));
        }
    }
    if metrics_disabled() {
        return None;
    }
    let path = default_metrics_path().ok()?;
    let parent = path_dir(&path);
    if ensure_private_dir(&parent, "metrics dir").is_err() {
        return None;
    }
    let line = serde_json::to_string(rec).ok()?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    writeln!(f, "{}", line).ok()?;
    Some(path)
}

pub fn load_runs(path: &str) -> Result<Vec<RunRecord>, String> {
    if !Path::new(path).exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {}", path, e))?;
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
    pub downloads: usize,
    pub failures: usize,
    pub bytes: i64,
    pub avg_ewma_mbs: f64,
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
}

fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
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
    let mut mirror_map: HashMap<String, (usize, usize, i64, f64, usize)> = HashMap::new();
    let mut aur_map: HashMap<String, (Vec<u64>, usize)> = HashMap::new();

    for r in runs {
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

        for sp in &r.spans {
            let bucket = if sp.id.starts_with("aur-") {
                "aur".to_string()
            } else {
                sp.id.clone()
            };
            *phase_ms.entry(bucket).or_insert(0) += sp.duration_ms as u128;
            total_span_ms += sp.duration_ms as u128;
        }
        for m in &r.mirrors {
            let entry = mirror_map
                .entry(m.host.clone())
                .or_insert((0, 0, 0, 0.0, 0));
            entry.0 += m.downloads;
            entry.1 += m.failures;
            entry.2 += m.bytes;
            if m.ewma_mbs > 0.0 {
                entry.3 += m.ewma_mbs;
                entry.4 += 1;
            }
        }
        for a in &r.aur_packages {
            let entry = aur_map.entry(a.name.clone()).or_insert((Vec::new(), 0));
            if a.status == "failed" {
                entry.1 += 1;
            } else if a.status == "built" || a.status == "cached" {
                entry.0.push(a.duration_ms);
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
        for (k, v) in phase_ms {
            rep.phase_share_pct
                .insert(k, (v as f64 / total_span_ms as f64) * 100.0);
        }
    }

    let mut mirrors: Vec<MirrorAggregate> = mirror_map
        .into_iter()
        .map(|(host, (dl, fail, bytes, sum_spd, cnt))| MirrorAggregate {
            host,
            downloads: dl,
            failures: fail,
            bytes,
            avg_ewma_mbs: if cnt > 0 { sum_spd / cnt as f64 } else { 0.0 },
        })
        .collect();
    mirrors.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| b.downloads.cmp(&a.downloads))
    });
    mirrors.truncate(6);
    rep.top_mirrors = mirrors;

    let mut aur_stats: Vec<AurPkgAggregate> = aur_map
        .into_iter()
        .map(|(name, (mut times, failures))| {
            times.sort_unstable();
            let med = percentile_u64(&times, 0.50);
            let max = times.last().copied().unwrap_or(0);
            AurPkgAggregate {
                name,
                builds: times.len(),
                failures,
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

pub fn format_report(runs: &[RunRecord], last_n: usize, ledger_path: &str) -> String {
    let rep = summarize_runs(runs, ledger_path);
    let mut out = String::new();
    out.push_str("=== pacbolt observability metrics ===\n");
    out.push_str(&format!("Ledger: {}\n", ledger_path));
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

    if !rep.top_mirrors.is_empty() {
        out.push_str("\n[Top Mirrors Observed]\n");
        out.push_str("  Host                                    OK   Fail   Volume     Avg EWMA\n");
        for m in &rep.top_mirrors {
            out.push_str(&format!(
                "  {:<39} {:>3}  {:>4}   {:>6.1} MiB {:>6.2} MiB/s\n",
                m.host,
                m.downloads,
                m.failures,
                m.bytes as f64 / (1024.0 * 1024.0),
                m.avg_ewma_mbs
            ));
        }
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
    for (i, sp) in rec.spans.iter().enumerate() {
        let tid = if sp.id.starts_with("aur-") {
            2 + (i as u32 % 8)
        } else {
            1
        };
        let cat = if sp.id.starts_with("aur-") {
            "aur"
        } else {
            "pacman"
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

#[cfg(test)]
mod tests {
    use super::*;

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
            mirrors: vec![MirrorMetric {
                host: "geo.mirror.pkgbuild.com".to_string(),
                downloads: 4,
                failures: 1,
                bytes: 20 * 1024 * 1024,
                ewma_mbs: 18.4,
                cooldown: false,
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
                },
                SpanRecord {
                    id: "aur-pkg:paru-bin".to_string(),
                    tag: "[L1:aur]".to_string(),
                    label: "paru-bin".to_string(),
                    status: "done".to_string(),
                    start_ms: 400,
                    end_ms: 400 + aur_ms,
                    duration_ms: aur_ms,
                    detail: "built".to_string(),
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

        let rendered = format_report(&loaded, 5, ledger.to_str().unwrap());
        assert!(rendered.contains("pacbolt observability metrics"));
        assert!(rendered.contains("geo.mirror.pkgbuild.com"));
        assert!(rendered.contains("paru-bin"));

        let trace = export_chrome_trace(&r1);
        assert!(trace.contains("traceEvents"));
        assert!(trace.contains("aur-pkg:paru-bin"));
    }

    #[test]
    fn proc_readers_return_sane_values() {
        assert!(current_rss_kib() > 0);
        assert!(system_load_1m() >= 0.0);
    }
}
