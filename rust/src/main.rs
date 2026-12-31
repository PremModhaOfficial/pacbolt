mod aur;
mod aur_meta;
mod config;
mod diagnose;
mod downloader;
mod metrics;
mod mirrors;
mod net;
#[cfg(test)]
mod testutil;
mod tui;
mod tune;
mod update;
mod util;

use std::collections::HashMap;
use std::io::Write;

use util::{
    create_temp_file, fsync_dir, install_signal_handlers, is_permission_error_message, num_cpus,
    parse_go_int, path_dir, Cancel, NS_PER_MS, NS_PER_SEC,
};

pub const VERSION: &str = "0.3.0";

fn print_usage() {
    println!(
        "pacbolt - Fast Arch Linux unified pacman + AUR updater, mirror benchmarker & tuner

Usage:
  pacbolt diagnose             Analyze pacman.log, mirrors, AUR, makepkg.conf & hooks
  pacbolt mirrors [flags]      2-stage TTFB + throughput mirror benchmarker
  pacbolt update  [flags]      Safe isolated-DB multi-mirror pacman + parallel AUR upgrade
  pacbolt aur     [flags]      Standalone fast AUR updater & -bin alternative finder
  pacbolt tune    [flags]      Preview or apply safe speed optimizations (pacman/makepkg.conf.d/reflector)
  pacbolt metrics [flags]      Inspect observability telemetry, latency percentiles & Perfetto traces
  pacbolt version              Show version"
    );
}

#[derive(Debug)]
enum FlagError {
    Help,
    Message(String),
}

#[derive(Clone, Copy)]
enum FlagKind {
    Bool,
    Str,
    Int,
    Float,
}

struct FlagSpec {
    name: &'static str,
    kind: FlagKind,
    usage: &'static str,
    default_display: &'static str,
}

fn parse_bool_value(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn print_flag_usage(cmd: &str, specs: &[FlagSpec]) {
    eprintln!("Usage of {}:", cmd);
    let mut sorted: Vec<&FlagSpec> = specs.iter().collect();
    sorted.sort_by_key(|s| s.name);
    for s in sorted {
        let ty = match s.kind {
            FlagKind::Bool => "",
            FlagKind::Str => " string",
            FlagKind::Int => " int",
            FlagKind::Float => " float",
        };
        let def = if s.default_display.is_empty() {
            String::new()
        } else {
            format!(" (default {})", s.default_display)
        };
        eprintln!("  -{}{}", s.name, ty);
        eprintln!("    \t{}{}", s.usage, def);
    }
}

fn parse_flags(
    cmd: &str,
    args: &[String],
    specs: &[FlagSpec],
) -> Result<HashMap<String, String>, FlagError> {
    let mut values: HashMap<String, String> = HashMap::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let body = if let Some(rest) = arg.strip_prefix("--") {
            rest
        } else {
            &arg[1..]
        };
        if body.is_empty() || body.starts_with('-') || body.starts_with('=') {
            let msg = format!("bad flag syntax: {}", arg);
            eprintln!("{}", msg);
            print_flag_usage(cmd, specs);
            return Err(FlagError::Message(msg));
        }
        let (name, inline_val) = match body.find('=') {
            Some(idx) => (&body[..idx], Some(&body[idx + 1..])),
            None => (body, None),
        };
        if name == "h" || name == "help" {
            print_flag_usage(cmd, specs);
            return Err(FlagError::Help);
        }
        let spec = match specs.iter().find(|s| s.name == name) {
            Some(s) => s,
            None => {
                let msg = format!("flag provided but not defined: -{}", name);
                eprintln!("{}", msg);
                print_flag_usage(cmd, specs);
                return Err(FlagError::Message(msg));
            }
        };
        match spec.kind {
            FlagKind::Bool => {
                if let Some(v) = inline_val {
                    match parse_bool_value(v) {
                        Some(b) => {
                            values.insert(name.to_string(), b.to_string());
                        }
                        None => {
                            let msg =
                                format!("invalid boolean value {:?} for -{}: parse error", v, name);
                            eprintln!("{}", msg);
                            print_flag_usage(cmd, specs);
                            return Err(FlagError::Message(msg));
                        }
                    }
                } else {
                    values.insert(name.to_string(), "true".to_string());
                }
            }
            FlagKind::Str | FlagKind::Int | FlagKind::Float => {
                let val = if let Some(v) = inline_val {
                    v.to_string()
                } else {
                    if i + 1 >= args.len() {
                        let msg = format!("flag needs an argument: -{}", name);
                        eprintln!("{}", msg);
                        print_flag_usage(cmd, specs);
                        return Err(FlagError::Message(msg));
                    }
                    i += 1;
                    args[i].clone()
                };
                match spec.kind {
                    FlagKind::Int => {
                        if parse_go_int(&val).is_err() {
                            let msg =
                                format!("invalid value {:?} for flag -{}: parse error", val, name);
                            eprintln!("{}", msg);
                            print_flag_usage(cmd, specs);
                            return Err(FlagError::Message(msg));
                        }
                    }
                    FlagKind::Float if (val.trim().is_empty() || val.parse::<f64>().is_err()) => {
                        let msg =
                            format!("invalid value {:?} for flag -{}: parse error", val, name);
                        eprintln!("{}", msg);
                        print_flag_usage(cmd, specs);
                        return Err(FlagError::Message(msg));
                    }
                    _ => {}
                }
                values.insert(name.to_string(), val);
            }
        }
        i += 1;
    }
    Ok(values)
}

fn flag_str(values: &HashMap<String, String>, name: &str, default: &str) -> String {
    values
        .get(name)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn flag_bool(values: &HashMap<String, String>, name: &str, default: bool) -> bool {
    values.get(name).map(|v| v == "true").unwrap_or(default)
}

fn flag_int(values: &HashMap<String, String>, name: &str, default: i64) -> i64 {
    values
        .get(name)
        .and_then(|v| parse_go_int(v).ok())
        .unwrap_or(default)
}

fn flag_float(values: &HashMap<String, String>, name: &str, default: f64) -> f64 {
    values
        .get(name)
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(default)
}

fn checked_secs_to_ns(name: &str, secs: i64) -> Result<i64, String> {
    secs.checked_mul(NS_PER_SEC)
        .ok_or_else(|| format!("flag -{} value out of range", name))
}

fn cmd_diagnose(cancel: &Cancel) -> Result<(), String> {
    let rep = diagnose::run(cancel)?;
    print!("{}", diagnose::format_report(&rep));
    Ok(())
}

fn cmd_mirrors(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let specs = [
        FlagSpec { name: "country", kind: FlagKind::Str, usage: "Comma-separated country codes/names (e.g. IN,SG,JP)", default_display: "" },
        FlagSpec { name: "protocol", kind: FlagKind::Str, usage: "Protocol filter: https, http, or any", default_display: "\"https\"" },
        FlagSpec { name: "max-age", kind: FlagKind::Float, usage: "Max mirror sync age in hours", default_display: "12" },
        FlagSpec { name: "candidates", kind: FlagKind::Int, usage: "Max geographically diverse candidates for Stage-1 TTFB screen", default_display: "120" },
        FlagSpec { name: "j", kind: FlagKind::Int, usage: "Stage-1 TTFB probe concurrency (Stage-2 throughput uses 3 workers to avoid contention)", default_display: "30" },
        FlagSpec { name: "timeout", kind: FlagKind::Int, usage: "Per-mirror probe timeout in seconds", default_display: "4" },
        FlagSpec { name: "top", kind: FlagKind::Int, usage: "Number of fastest mirrors to keep", default_display: "15" },
        FlagSpec { name: "current-only", kind: FlagKind::Bool, usage: "Benchmark only mirrors currently in /etc/pacman.d/mirrorlist", default_display: "" },
        FlagSpec { name: "output", kind: FlagKind::Str, usage: "Write generated mirrorlist to this path", default_display: "" },
        FlagSpec { name: "apply", kind: FlagKind::Bool, usage: "Atomically write to /etc/pacman.d/mirrorlist with backup", default_display: "" },
    ];
    let values = match parse_flags("mirrors", args, &specs) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };

    let mut opts = mirrors::default_options();
    let countries = flag_str(&values, "country", "");
    if !countries.is_empty() {
        opts.countries = countries.split(',').map(|s| s.to_string()).collect();
    }
    opts.protocol = flag_str(&values, "protocol", "https");
    opts.max_age_hours = flag_float(&values, "max-age", 12.0);
    opts.max_candidates = flag_int(&values, "candidates", 120);
    opts.concurrency = flag_int(&values, "j", 30);
    opts.probe_timeout_ns = checked_secs_to_ns("timeout", flag_int(&values, "timeout", 4))?;
    opts.top = flag_int(&values, "top", 15);
    let current_only = flag_bool(&values, "current-only", false);
    let output = flag_str(&values, "output", "");
    let apply = flag_bool(&values, "apply", false);

    let candidates = if current_only {
        let ml = config::parse_mirrorlist("/etc/pacman.d/mirrorlist")?;
        let cands = mirrors::candidates_from_server_urls(&ml.servers);
        println!(
            "==> Benchmarking {} mirrors from /etc/pacman.d/mirrorlist...",
            cands.len()
        );
        cands
    } else {
        println!("==> Fetching official Arch Linux mirror status...");
        let all = mirrors::fetch_candidates(cancel, &opts.status_endpoint)?;
        let cands = mirrors::filter(&all, &opts);
        println!(
            "==> 2-stage benchmark across {} synced mirrors (protocol={})...",
            cands.len(),
            opts.protocol
        );
        cands
    };
    if candidates.is_empty() {
        return Err("no matching mirrors found (try loosening --country or --max-age)".to_string());
    }

    let progress = |done: usize, total: usize, _r: &mirrors::BenchResult| {
        print!("\r    Throughput tested {}/{} finalists...", done, total);
        let _ = std::io::stdout().flush();
    };
    let results = mirrors::benchmark(cancel, &candidates, &opts, Some(&progress));
    println!();

    println!("\nRank  Speed       TTFB     CC   URL");
    println!("----  ----------  -------  ---  ------------------------------------------------");
    let mut ok_count: i64 = 0;
    for r in &results {
        if r.err.is_some() {
            continue;
        }
        ok_count += 1;
        let cc = if r.candidate.country_code.is_empty() {
            "--"
        } else {
            r.candidate.country_code.as_str()
        };
        let ttfb_ms = r.ttfb_ns / NS_PER_MS;
        println!(
            "{:<4}  {:>6.2} MiB/s {:>5}ms  {:<3}  {}",
            ok_count, r.speed_mbs, ttfb_ms, cc, r.server_template
        );
        if ok_count >= opts.top {
            break;
        }
    }

    let fail_count = results.iter().filter(|r| r.err.is_some()).count();
    println!(
        "\nSummary: {} reachable finalists, {} filtered/failed",
        results.len() - fail_count,
        fail_count
    );
    if ok_count == 0 {
        return Err("all benchmarked mirrors failed".to_string());
    }

    let rendered = mirrors::render_mirrorlist(&results, opts.top);
    let target = if apply {
        "/etc/pacman.d/mirrorlist".to_string()
    } else {
        output
    };
    if !target.is_empty() {
        match mirrors::write_mirrorlist_atomically(&target, &rendered, apply) {
            Ok(backup) => {
                if !backup.is_empty() {
                    println!("Backup saved: {}", backup);
                }
                println!("Mirrorlist written: {}", target);
            }
            Err(e) => {
                if is_permission_error_message(&e) {
                    return Err(format!("{} (re-run with: sudo pacbolt mirrors --apply)", e));
                }
                return Err(e);
            }
        }
    }
    Ok(())
}

fn cmd_update(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let specs = [
        FlagSpec {
            name: "no-sync",
            kind: FlagKind::Bool,
            usage: "Skip isolated DB sync before planning",
            default_display: "",
        },
        FlagSpec {
            name: "dry-run",
            kind: FlagKind::Bool,
            usage: "Show pacman + AUR upgrade plan without downloading or installing",
            default_display: "",
        },
        FlagSpec {
            name: "no-install",
            kind: FlagKind::Bool,
            usage: "Prefetch/build packages only; never mutate live sync DB or install",
            default_display: "",
        },
        FlagSpec {
            name: "pacman-only",
            kind: FlagKind::Bool,
            usage: "Update official pacman repos only (skip AUR)",
            default_display: "",
        },
        FlagSpec {
            name: "aur-only",
            kind: FlagKind::Bool,
            usage: "Update AUR packages only (skip pacman repos)",
            default_display: "",
        },
        FlagSpec {
            name: "aur-helper",
            kind: FlagKind::Bool,
            usage: "Delegate AUR updates to paru/yay instead of pacbolt's native builder",
            default_display: "",
        },
        FlagSpec {
            name: "noconfirm-aur",
            kind: FlagKind::Bool,
            usage: "Skip interactive PKGBUILD/diff review before building AUR packages",
            default_display: "",
        },
        FlagSpec {
            name: "devel",
            kind: FlagKind::Bool,
            usage: "Check installed VCS (-git) AUR packages for upstream commit updates via git ls-remote",
            default_display: "",
        },
        FlagSpec {
            name: "sig",
            kind: FlagKind::Bool,
            usage: "Prefetch .sig signature files alongside pacman packages",
            default_display: "true",
        },
        FlagSpec {
            name: "j",
            kind: FlagKind::Int,
            usage: "Parallel pacman package downloads",
            default_display: "12",
        },
        FlagSpec {
            name: "aur-jobs",
            kind: FlagKind::Int,
            usage: "Parallel AUR clone/build concurrency",
            default_display: "4",
        },
        FlagSpec {
            name: "mirrors",
            kind: FlagKind::Int,
            usage: "Top N mirrors from mirrorlist to rotate across",
            default_display: "10",
        },
        FlagSpec {
            name: "cache",
            kind: FlagKind::Str,
            usage: "Override pacman package cache/staging directory",
            default_display: "",
        },
        FlagSpec {
            name: "stall-timeout",
            kind: FlagKind::Int,
            usage: "Per-read/connect stall timeout in seconds before failing over",
            default_display: "8",
        },
        FlagSpec {
            name: "plain",
            kind: FlagKind::Bool,
            usage: "Disable interactive Split-Pane Gantt+NOM TUI and use plain text output",
            default_display: "",
        },
        FlagSpec {
            name: "metrics-json",
            kind: FlagKind::Str,
            usage: "Write structured observability JSON snapshot for this run to path",
            default_display: "",
        },
    ];
    let values = match parse_flags("update", args, &specs) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    let stall_sec = flag_int(&values, "stall-timeout", 8);
    let _ = checked_secs_to_ns("stall-timeout", stall_sec)?;
    let opts = update::Options {
        sync: !flag_bool(&values, "no-sync", false),
        dry_run: flag_bool(&values, "dry-run", false),
        no_install: flag_bool(&values, "no-install", false),
        pacman_only: flag_bool(&values, "pacman-only", false),
        aur_only: flag_bool(&values, "aur-only", false),
        aur_helper: flag_bool(&values, "aur-helper", false),
        no_confirm_aur: flag_bool(&values, "noconfirm-aur", false),
        devel: flag_bool(&values, "devel", false),
        download_sig: flag_bool(&values, "sig", true),
        concurrency: flag_int(&values, "j", 12),
        aur_jobs: flag_int(&values, "aur-jobs", 4),
        max_mirrors: flag_int(&values, "mirrors", 10),
        cache_dir: flag_str(&values, "cache", ""),
        stall_sec,
        plain: flag_bool(&values, "plain", false),
        metrics_json: flag_str(&values, "metrics-json", ""),
    };
    update::run(cancel, opts)
}

fn cmd_aur(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let specs = [
        FlagSpec {
            name: "dry-run",
            kind: FlagKind::Bool,
            usage: "Check outdated AUR packages without cloning or building",
            default_display: "",
        },
        FlagSpec {
            name: "no-install",
            kind: FlagKind::Bool,
            usage: "Build packages into cache without installing",
            default_display: "",
        },
        FlagSpec {
            name: "noconfirm-aur",
            kind: FlagKind::Bool,
            usage: "Skip interactive PKGBUILD/diff review before building",
            default_display: "",
        },
        FlagSpec {
            name: "devel",
            kind: FlagKind::Bool,
            usage: "Check installed VCS (-git) AUR packages for upstream commit updates via git ls-remote",
            default_display: "",
        },
        FlagSpec {
            name: "bin-alts",
            kind: FlagKind::Bool,
            usage: "List source-built foreign packages that have prebuilt -bin AUR replacements",
            default_display: "",
        },
        FlagSpec {
            name: "j",
            kind: FlagKind::Int,
            usage: "Parallel PKGBUILD clone, source prefetch, and build concurrency",
            default_display: "4",
        },
        FlagSpec {
            name: "plain",
            kind: FlagKind::Bool,
            usage: "Disable interactive Split-Pane Gantt+NOM TUI and use plain text output",
            default_display: "",
        },
        FlagSpec {
            name: "metrics-json",
            kind: FlagKind::Str,
            usage: "Write structured observability JSON snapshot for this run to path",
            default_display: "",
        },
    ];
    let values = match parse_flags("aur", args, &specs) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };

    if flag_bool(&values, "bin-alts", false) {
        let foreign = aur::list_foreign(cancel)?;
        println!(
            "==> Scanning {} foreign packages for prebuilt -bin alternatives...",
            foreign.len()
        );
        let alts = aur::find_bin_alternatives(cancel, &foreign, &aur::default_rpc_url())?;
        if alts.is_empty() {
            println!("No popular -bin alternatives found for your installed source packages.");
            return Ok(());
        }
        println!("\nInstalled                    ->  Prebuilt -bin               Version             Votes");
        println!("---------------------------      --------------------------  ------------------  -----");
        for a in &alts {
            println!(
                "{:<27}  ->  {:<26}  {:<18}  {}",
                a.installed_name, a.bin_name, a.bin_version, a.bin_votes
            );
        }
        return Ok(());
    }

    let dry_run = flag_bool(&values, "dry-run", false);
    let no_install = flag_bool(&values, "no-install", false);
    let plain = flag_bool(&values, "plain", false);
    let metrics_json = flag_str(&values, "metrics-json", "");
    let interactive_tui = tui::should_enable_tui(plain, dry_run);
    let ui = tui::UpdateUi::start_titled(cancel, interactive_tui, "pacbolt aur");

    let log_file = config::parse_pacman_conf("/etc/pacman.conf")
        .map(|c| c.log_file)
        .unwrap_or_default();
    let run_res = aur::run(
        cancel,
        aur::BuildOptions {
            concurrency: flag_int(&values, "j", 4),
            dry_run,
            no_install,
            no_confirm_aur: flag_bool(&values, "noconfirm-aur", false),
            devel: flag_bool(&values, "devel", false),
            log_file,
            ui: Some(ui.clone()),
            ..Default::default()
        },
    );

    let final_res: Result<(), String> = match &run_res {
        Ok(res) if !res.failed.is_empty() => {
            ui.info(
                "aur-check",
                &format!("==> [AUR] {} failure(s):", res.failed.len()),
            );
            for f in &res.failed {
                ui.info("aur-check", &format!("    - {}: {}", f.name, f.err));
            }
            Err(format!("{} AUR package(s) failed", res.failed.len()))
        }
        Ok(_) => Ok(()),
        Err(e) => Err(e.clone()),
    };

    if !dry_run {
        let mut rec = metrics::RunRecord {
            timestamp_unix: metrics::now_unix_secs(),
            version: VERSION.to_string(),
            command: "aur".to_string(),
            mode: if no_install {
                "no-install".to_string()
            } else {
                "aur-only".to_string()
            },
            success: final_res.is_ok(),
            error: final_res.as_ref().err().cloned().unwrap_or_default(),
            duration_ms: ui.elapsed_ms(),
            peak_rss_kib: ui.peak_rss_kib(),
            cpu_cores: num_cpus(),
            spans: ui.snapshot_spans(),
            ..Default::default()
        };
        if let Ok(res) = &run_res {
            rec.aur_foreign = res.foreign_count;
            rec.aur_outdated = res.outdated.len();
            rec.aur_built = res
                .pkg_metrics
                .iter()
                .filter(|m| m.status == "built")
                .count();
            rec.aur_cached = res.cached_count;
            rec.aur_failed = res.failed.len();
            rec.aur_layers = res.layers_count;
            rec.aur_packages = res.pkg_metrics.clone();
            rec.pacman_pkg_ops = res.pacman_pkg_ops;
            rec.pacman_txn_ms = res.pacman_txn_ms;
            rec.hooks = res.hooks.clone();
        }
        if let Some(ledger) = metrics::record_run(&rec, &metrics_json) {
            ui.set_ledger_note(&format!(
                "telemetry recorded ({}) · inspect with `pacbolt metrics`",
                ledger
            ));
        }
    }

    let (
        aur_foreign,
        aur_outdated,
        aur_built,
        aur_cached,
        aur_failed,
        pacman_pkg_ops,
        pacman_txn_ms,
    ) = if let Ok(res) = &run_res {
        ui.set_aur_pkg_metrics(res.pkg_metrics.clone());
        (
            res.foreign_count,
            res.outdated.len(),
            res.pkg_metrics
                .iter()
                .filter(|m| m.status == "built")
                .count(),
            res.cached_count,
            res.failed.len(),
            res.pacman_pkg_ops,
            res.pacman_txn_ms,
        )
    } else {
        (0, 0, 0, 0, 0, 0, 0)
    };
    let up_to_date = final_res.is_ok()
        && aur_outdated == 0
        && aur_built == 0
        && aur_cached == 0
        && aur_failed == 0
        && pacman_pkg_ops == 0;
    ui.finish_with_outcome(tui::FinishOutcome {
        success: final_res.is_ok(),
        up_to_date,
        error: final_res.as_ref().err().cloned().unwrap_or_default(),
        pacman_pkg_ops,
        pacman_txn_ms,
        aur_foreign,
        aur_outdated,
        aur_built,
        aur_cached,
        aur_failed,
        no_install,
        ..Default::default()
    });
    final_res
}

fn write_export_file_atomic(target: &str, payload: &str) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(target) {
        if !meta.is_file() {
            return Err(format!("refusing non-regular export target {}", target));
        }
    }
    let parent = path_dir(target);
    let parent_path = if parent.is_empty() {
        std::path::Path::new(".")
    } else {
        std::path::Path::new(&parent)
    };
    if !parent.is_empty() && parent != "." {
        std::fs::create_dir_all(parent_path)
            .map_err(|e| format!("create dir {}: {}", parent, e))?;
    }
    let (mut tmp, tmp_path) = create_temp_file(parent_path, ".pacbolt-export-", 0o600)
        .map_err(|e| format!("create temp export {}: {}", target, e))?;
    if let Err(e) = tmp
        .write_all(payload.as_bytes())
        .and_then(|_| tmp.write_all(b"\n"))
        .and_then(|_| tmp.sync_all())
    {
        drop(tmp);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write {}: {}", target, e));
    }
    drop(tmp);
    if let Err(e) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "rename {} -> {}: {}",
            tmp_path.display(),
            target,
            e
        ));
    }
    fsync_dir(parent_path);
    Ok(())
}

fn cmd_metrics(cancel: &Cancel, args: &[String]) -> Result<(), String> {
    let specs = [
        FlagSpec {
            name: "json",
            kind: FlagKind::Bool,
            usage: "Emit machine-readable JSON aggregate summary and recent runs",
            default_display: "",
        },
        FlagSpec {
            name: "last",
            kind: FlagKind::Int,
            usage: "Number of recent runs to display",
            default_display: "10",
        },
        FlagSpec {
            name: "export-chrome-trace",
            kind: FlagKind::Str,
            usage: "Export the most recent run's trace spans to a Chrome/Perfetto JSON file",
            default_display: "",
        },
        FlagSpec {
            name: "export-otlp",
            kind: FlagKind::Str,
            usage: "Export the most recent run as OpenTelemetry OTLP/JSON to a file path or http(s):// endpoint",
            default_display: "",
        },
        FlagSpec {
            name: "prune",
            kind: FlagKind::Bool,
            usage: "Compact ledger, remove malformed lines, and keep only the latest --keep runs",
            default_display: "",
        },
        FlagSpec {
            name: "keep",
            kind: FlagKind::Int,
            usage: "Maximum runs to retain when running with --prune",
            default_display: "500",
        },
        FlagSpec {
            name: "check-bin-alts",
            kind: FlagKind::Bool,
            usage: "Query AUR RPC v5 to verify -bin alternatives for slow source packages",
            default_display: "",
        },
    ];
    let values = match parse_flags("metrics", args, &specs) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    let as_json = flag_bool(&values, "json", false);
    let last_n = flag_int(&values, "last", 10).max(1) as usize;
    let trace_out = flag_str(&values, "export-chrome-trace", "");
    let otlp_out = flag_str(&values, "export-otlp", "");
    let do_prune = flag_bool(&values, "prune", false);
    let keep = flag_int(&values, "keep", metrics::max_ledger_runs() as i64);
    let check_bin_alts = flag_bool(&values, "check-bin-alts", false);

    let path = metrics::default_metrics_path()?;

    if do_prune {
        if keep < 1 {
            return Err(format!("--keep must be >= 1 (got {})", keep));
        }
        let stats = metrics::prune_ledger(&path, keep as usize)?;
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&stats).unwrap_or_else(|_| "{}".to_string())
            );
        } else {
            println!(
                "Pruned {} -> kept {} run(s), dropped {} old and {} malformed ({} -> {} bytes)",
                stats.path,
                stats.kept,
                stats.dropped_old,
                stats.dropped_malformed,
                stats.bytes_before,
                stats.bytes_after
            );
        }
        return Ok(());
    }

    let runs = metrics::load_runs(&path)?;

    if !trace_out.is_empty() {
        let Some(latest) = runs.last() else {
            return Err("no recorded runs yet to export trace from".to_string());
        };
        let trace_json = metrics::export_chrome_trace(latest);
        write_export_file_atomic(&trace_out, &trace_json)?;
        println!(
            "Exported Chrome/Perfetto trace ({} spans) to {} (open in https://ui.perfetto.dev)",
            latest.spans.len(),
            trace_out
        );
        return Ok(());
    }

    if !otlp_out.is_empty() {
        let Some(latest) = runs.last() else {
            return Err("no recorded runs yet to export OTLP trace from".to_string());
        };
        let otlp_json = metrics::export_otlp_json(latest);
        let span_count = 1 + latest.spans.len();
        if otlp_out.contains("://") {
            let parsed = net::parse_url(&otlp_out)?;
            if parsed.scheme != "http" && parsed.scheme != "https" {
                return Err(format!(
                    "unsupported OTLP endpoint scheme \"{}\" (expected http or https)",
                    parsed.scheme
                ));
            }
            let client = net::HttpClient::new();
            let resp = client.post_json(
                &otlp_out,
                otlp_json.as_bytes(),
                std::time::Duration::from_secs(10),
            )?;
            let code = net::status_u16(&resp);
            if !(200..300).contains(&code) {
                return Err(format!(
                    "OTLP endpoint {} returned HTTP {}",
                    otlp_out,
                    net::status_line(code)
                ));
            }
            println!(
                "Exported OTLP/JSON trace ({} spans) to {} (HTTP {})",
                span_count, otlp_out, code
            );
        } else {
            write_export_file_atomic(&otlp_out, &otlp_json)?;
            println!(
                "Exported OTLP/JSON trace ({} spans) to {}",
                span_count, otlp_out
            );
        }
        return Ok(());
    }

    let mut summary = metrics::summarize_runs(&runs, &path);
    if check_bin_alts {
        let mut seen = std::collections::HashSet::new();
        let slow_pkgs: Vec<aur::ForeignPkg> = summary
            .anomalies
            .iter()
            .filter(|a| a.kind == "aur_slow_src" && seen.insert(a.subject.clone()))
            .map(|a| aur::ForeignPkg {
                name: a.subject.clone(),
                version: String::new(),
            })
            .collect();
        if !slow_pkgs.is_empty() {
            let alts = aur::find_bin_alternatives(cancel, &slow_pkgs, &aur::default_rpc_url())?;
            metrics::enrich_anomalies_with_bin_alts(&mut summary, &alts);
        }
    }

    if as_json {
        let start = runs.len().saturating_sub(last_n);
        let payload = serde_json::json!({
            "summary": summary,
            "recent_runs": &runs[start..],
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return Ok(());
    }

    print!(
        "{}",
        metrics::format_report_with_summary(&runs, &summary, last_n)
    );
    Ok(())
}

fn cmd_tune(args: &[String]) -> Result<(), String> {
    let specs = [
        FlagSpec {
            name: "parallel",
            kind: FlagKind::Int,
            usage: "ParallelDownloads value for /etc/pacman.conf (1-32)",
            default_display: "10",
        },
        FlagSpec {
            name: "countries",
            kind: FlagKind::Str,
            usage: "Countries for /etc/xdg/reflector/reflector.conf (e.g. India,Singapore,Japan)",
            default_display: "",
        },
        FlagSpec {
            name: "with-tmpfs",
            kind: FlagKind::Bool,
            usage: "Also set per-user RAM tmpfs BUILDDIR in makepkg drop-in",
            default_display: "",
        },
        FlagSpec {
            name: "keep-debug",
            kind: FlagKind::Bool,
            usage: "Keep OPTIONS=(debug) instead of disabling -debug package generation",
            default_display: "",
        },
        FlagSpec {
            name: "disable-lto",
            kind: FlagKind::Bool,
            usage: "Also add OPTIONS+=(!lto) for faster AUR linking",
            default_display: "",
        },
        FlagSpec {
            name: "apply",
            kind: FlagKind::Bool,
            usage: "Validate, back up, and apply changes (requires root for /etc)",
            default_display: "",
        },
    ];
    let values = match parse_flags("tune", args, &specs) {
        Ok(v) => v,
        Err(FlagError::Help) => return Err("__help__".to_string()),
        Err(FlagError::Message(m)) => return Err(m),
    };
    let mut opts = tune::default_options(num_cpus());
    opts.parallel_downloads = flag_int(&values, "parallel", 10);
    opts.countries = flag_str(&values, "countries", "");
    opts.with_tmpfs = flag_bool(&values, "with-tmpfs", false);
    opts.keep_debug = flag_bool(&values, "keep-debug", false);
    opts.disable_lto = flag_bool(&values, "disable-lto", false);
    opts.apply = flag_bool(&values, "apply", false);

    let changes = tune::build_plan(&opts)?;
    let mut any_change = false;
    for ch in &changes {
        if !ch.changed {
            println!("[OK]   {} (already optimal)", ch.path);
            continue;
        }
        any_change = true;
        println!("\n[EDIT] {}", ch.path);
        for s in &ch.summary {
            println!("  - {}", s);
        }
        print!("{}", ch.diff);
    }
    if !any_change {
        println!("\nAll checked configs are already tuned.");
        return Ok(());
    }
    if !opts.apply {
        println!("\nPreview only (no files modified). Apply with: sudo pacbolt tune --apply");
        return Ok(());
    }
    match tune::apply(&changes) {
        Ok(backups) => {
            println!("\nApplied changes successfully.");
            if !backups.is_empty() {
                println!("Backups created:");
                for b in &backups {
                    println!("  {}", b);
                }
            }
        }
        Err(e) => {
            if is_permission_error_message(&e) {
                return Err(format!("{} (re-run with: sudo pacbolt tune --apply)", e));
            }
            return Err(e);
        }
    }
    Ok(())
}

fn main() {
    install_signal_handlers();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(1);
    }
    let cancel = Cancel::new();
    let result: Result<(), String> = match args[1].as_str() {
        "diagnose" | "diag" => cmd_diagnose(&cancel),
        "mirrors" | "mirror" => cmd_mirrors(&cancel, &args[2..]),
        "update" | "up" => cmd_update(&cancel, &args[2..]),
        "aur" => cmd_aur(&cancel, &args[2..]),
        "tune" => cmd_tune(&args[2..]),
        "metrics" | "stats" => cmd_metrics(&cancel, &args[2..]),
        "version" | "-v" | "--version" => {
            println!("pacbolt {}", VERSION);
            Ok(())
        }
        "help" | "-h" | "--help" => {
            print_usage();
            Ok(())
        }
        other => {
            eprintln!("unknown command: {}\n", other);
            print_usage();
            std::process::exit(1);
        }
    };
    match result {
        Ok(()) => {}
        Err(e) if e == "__help__" => std::process::exit(0),
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs() -> Vec<FlagSpec> {
        vec![
            FlagSpec {
                name: "j",
                kind: FlagKind::Int,
                usage: "jobs",
                default_display: "12",
            },
            FlagSpec {
                name: "dry-run",
                kind: FlagKind::Bool,
                usage: "dry",
                default_display: "",
            },
            FlagSpec {
                name: "sig",
                kind: FlagKind::Bool,
                usage: "sig",
                default_display: "true",
            },
            FlagSpec {
                name: "country",
                kind: FlagKind::Str,
                usage: "country",
                default_display: "",
            },
        ]
    }

    #[test]
    fn go_style_flag_parsing() {
        let args: Vec<String> = [
            "-dry-run",
            "--j=0x10",
            "--country",
            "IN,SG",
            "-sig=false",
            "positional",
            "-j=99",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = parse_flags("t", &args, &specs()).unwrap();
        assert_eq!(parsed.get("dry-run").map(String::as_str), Some("true"));
        assert_eq!(parsed.get("j").map(String::as_str), Some("0x10"));
        assert_eq!(parsed.get("country").map(String::as_str), Some("IN,SG"));
        assert_eq!(parsed.get("sig").map(String::as_str), Some("false"));
        assert!(parse_flags("t", &["--".to_string()], &specs())
            .unwrap()
            .is_empty());
        assert!(matches!(
            parse_flags("t", &["-nope".to_string()], &specs()),
            Err(FlagError::Message(_))
        ));
        assert!(matches!(
            parse_flags("t", &["-sig=maybe".to_string()], &specs()),
            Err(FlagError::Message(_))
        ));
        assert!(matches!(
            parse_flags("t", &["-j".to_string()], &specs()),
            Err(FlagError::Message(_))
        ));
        assert!(matches!(
            parse_flags("t", &["-h".to_string()], &specs()),
            Err(FlagError::Help)
        ));
        assert_eq!(parse_go_int("0x10").unwrap(), 16);
        assert_eq!(parse_go_int("-7").unwrap(), -7);
        assert!(parse_go_int("12x").is_err());
        assert!(checked_secs_to_ns("x", i64::MAX).is_err());
    }
}
