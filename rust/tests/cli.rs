use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pacbolt")
}

fn effective_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin()).args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn version_and_help_exit_zero() {
    let (rc, out, err) = run(&["version"]);
    assert_eq!(rc, 0);
    assert_eq!(out, "pacbolt 0.3.0\n");
    assert!(err.is_empty());
    let (rc, out, _) = run(&["--version"]);
    assert_eq!(rc, 0);
    assert_eq!(out, "pacbolt 0.3.0\n");

    let (rc, out, err) = run(&["help"]);
    assert_eq!(rc, 0);
    assert!(err.is_empty());
    assert!(out.starts_with("pacbolt - Fast Arch Linux unified pacman + AUR updater"));
    assert!(out.contains("pacbolt diagnose             Analyze"));
    assert!(out.contains("pacbolt tune    [flags]"));
    assert!(out.contains("pacbolt completions <shell>"));
    let (rc, out2, _) = run(&["--help"]);
    assert_eq!(rc, 0);
    assert_eq!(out, out2);
}

#[test]
fn no_args_and_unknown_command() {
    let (rc, out, err) = run(&[]);
    assert_eq!(rc, 1);
    assert!(err.is_empty());
    assert!(out.starts_with("pacbolt - Fast Arch Linux"));

    let (rc, out, err) = run(&["frobnicate"]);
    assert_eq!(rc, 1);
    assert_eq!(err, "unknown command: frobnicate\n\n");
    assert!(out.starts_with("pacbolt - Fast Arch Linux"));
}

#[test]
fn flag_errors_and_validation() {
    let (rc, out, err) = run(&["tune", "--parallel", "99"]);
    assert_eq!(rc, 1);
    assert!(out.is_empty());
    assert_eq!(err, "error: --parallel must be between 1 and 32 (got 99)\n");

    let (rc, _, err) = run(&["tune", "--countries", "India\nGermany"]);
    assert_eq!(rc, 1);
    assert_eq!(
        err,
        "error: --countries cannot contain newlines or control characters\n"
    );

    let (rc, _, err) = run(&["tune", "--countries", ""]);
    assert_eq!(rc, 1);
    assert_eq!(err, "error: --countries must not be empty\n");

    for bad in ["US;id", "US --protocol http", "US -p http", "-US", ","] {
        let (rc, _, err) = run(&["tune", "--countries", bad]);
        assert_eq!(rc, 1, "bad={:?} stderr={}", bad, err);
        assert!(err.contains("--countries"), "bad={:?} stderr={}", bad, err);
    }

    for good in ["Côte d'Ivoire", "O'Brien"] {
        let (_, _, err) = run(&["tune", "--countries", good]);
        assert!(
            !err.contains("--countries") && !err.contains("invalid --countries"),
            "valid country {:?} must not be rejected: {}",
            good,
            err
        );
    }

    for (args, want) in [
        (&["update", "--j", "0"][..], "--j must be >= 1"),
        (
            &["update", "--aur-jobs", "0"][..],
            "--aur-jobs must be >= 1",
        ),
        (&["update", "--mirrors", "0"][..], "--mirrors must be >= 1"),
        (
            &["update", "--pacman-only", "--aur-only"][..],
            "--pacman-only and --aur-only are mutually exclusive",
        ),
        (
            &["mirrors", "--protocol", "ftp"][..],
            "invalid --protocol \"ftp\": expected https, http, or any",
        ),
        (&["mirrors", "--top", "0"][..], "--top must be >= 1"),
    ] {
        let (rc, out, err) = run(args);
        assert_eq!(rc, 1, "args={:?} out={} err={}", args, out, err);
        assert_eq!(err, format!("error: {}\n", want), "args={:?}", args);
    }

    let (rc, _, err) = run(&["mirrors", "--bogus"]);
    assert_eq!(rc, 1);
    assert!(err.starts_with("flag provided but not defined: -bogus\nUsage of mirrors:\n"));
    assert!(err.ends_with("error: flag provided but not defined: -bogus\n"));

    let (rc, _, err) = run(&["mirrors", "-h"]);
    assert_eq!(rc, 0);
    assert!(err.starts_with("Usage of mirrors:\n"));
    assert!(err.contains("  -timeout int\n    \tPer-mirror probe timeout in seconds (default 4)\n"));

    let (rc, _, err) = run(&["mirrors", "--j", "abc"]);
    assert_eq!(rc, 1);
    assert!(err.starts_with("invalid value \"abc\" for flag -j: parse error\n"));

    let (rc, _, err) = run(&["mirrors", "--top"]);
    assert_eq!(rc, 1);
    assert!(err.starts_with("flag needs an argument: -top\n"));

    let (rc, _, err) = run(&["mirrors", "--timeout", "999999999999"]);
    assert_eq!(rc, 1);
    assert!(err.contains("out of range"));
}

#[test]
fn apply_validation_fails_before_auto_sudo() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-sudo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_sudo = dir.join("sudo");
    std::fs::write(&fake_sudo, "#!/bin/sh\n: > \"$0.called\"\nexit 99\n").unwrap();
    std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let called = dir.join("sudo.called");

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["tune", "--apply", "--countries", "India\nGermany"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: --countries cannot contain newlines or control characters\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on validation error"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["tune", "--apply", "--countries", ""])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: --countries must not be empty\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on empty --countries"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--timeout", "999999999999"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("out of range"));
    assert!(
        !called.exists(),
        "sudo must not be invoked on timeout range error"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--protocol", "ftp"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: invalid --protocol \"ftp\": expected https, http, or any\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on invalid --protocol"
    );

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--top", "0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: --top must be >= 1\n"
    );
    assert!(
        !called.exists(),
        "sudo must not be invoked on invalid --top"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn auto_sudo_positive_propagates_exit_code_and_argv() {
    if effective_uid() == 0 {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-sudo-pos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake_sudo = dir.join("sudo");
    std::fs::write(
        &fake_sudo,
        "#!/bin/sh\n{\n  for a in \"$@\"; do printf '%s\\n' \"$a\"; done\n} > \"$0.record\"\nexit 42\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(bin())
        .env("PATH", &dir)
        .env_remove("PACBOLT_ELEVATED")
        .env_remove("PACBOLT_NO_AUTO_SUDO")
        .args(["mirrors", "--apply", "--country", "US"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Elevating via sudo"), "{}", stdout);

    let canonical_bin = std::fs::canonicalize(bin()).unwrap();
    let mut record_os = fake_sudo.clone().into_os_string();
    record_os.push(".record");
    let recorded = std::fs::read_to_string(std::path::PathBuf::from(record_os)).unwrap();
    assert_eq!(
        recorded,
        format!(
            "--\n{}\nmirrors\n--apply\n--country\nUS\n",
            canonical_bin.display()
        )
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn metrics_json_otlp_export_and_prune() {
    let dir = std::env::temp_dir().join(format!("pacbolt-cli-metrics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ledger = dir.join("metrics.jsonl");
    let otlp = dir.join("trace.otlp.json");

    let mk = |ts: u64, dur: u64| {
        format!(
            r#"{{"timestamp_unix":{ts},"version":"0.3.0","command":"update","mode":"full","success":true,"duration_ms":{dur},"official_downloaded":2,"official_cached":1,"official_failed":0,"bytes_downloaded":4096,"avg_speed_mbs":10.0,"peak_speed_mbs":12.0,"mirror_failovers":1,"aur_foreign":1,"aur_outdated":0,"aur_built":0,"aur_cached":0,"aur_failed":0,"aur_layers":0,"peak_rss_kib":5600,"cpu_cores":4,"mirrors":[{{"host":"m1.example","downloads":2,"failures":1,"bytes":4096,"ewma_mbs":10.0,"cooldown":false,"error_counts":{{"http_5xx":1}}}}],"aur_packages":[],"spans":[{{"id":"syu","tag":"[syu]","label":"sudo pacman -Syu","status":"done","start_ms":0,"end_ms":{dur},"duration_ms":{dur},"detail":"2 pkg(s)"}}]}}"#
        )
    };
    std::fs::write(
        &ledger,
        format!(
            "{}\nnot-valid-json\n{}\n{}\n",
            mk(1_767_100_000, 1000),
            mk(1_767_100_100, 2000),
            mk(1_767_100_200, 3000)
        ),
    )
    .unwrap();

    let run_with_ledger = |args: &[&str]| {
        let out = Command::new(bin())
            .env("PACBOLT_METRICS_PATH", &ledger)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (rc, out, err) = run_with_ledger(&["metrics", "--json"]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(out.contains("\"mirror_error_totals\""));
    assert!(out.contains("\"http_5xx\": 3"));

    let (rc, out, err) = run_with_ledger(&["metrics", "--export-otlp", otlp.to_str().unwrap()]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(out.contains("Exported OTLP/JSON trace"));
    let otlp_text = std::fs::read_to_string(&otlp).unwrap();
    assert!(otlp_text.contains("\"resourceSpans\""));
    assert!(otlp_text.contains("\"pacbolt.mirror.errors.http_5xx\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&otlp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "exported OTLP trace should be 0o600");
    }

    let (rc, _, err) =
        run_with_ledger(&["metrics", "--export-otlp", "htps://bad.example/v1/traces"]);
    assert_eq!(rc, 1);
    assert!(
        err.contains("unsupported OTLP endpoint scheme"),
        "stderr={}",
        err
    );
    assert!(!std::path::Path::new("htps:").exists());

    let (rc, out, err) = run_with_ledger(&["metrics", "--prune", "--keep", "2", "--json"]);
    assert_eq!(rc, 0, "stderr={}", err);
    assert!(out.contains("\"kept\": 2"));
    assert!(out.contains("\"dropped_old\": 1"));
    assert!(out.contains("\"dropped_malformed\": 1"));

    let (rc, _, err) = run_with_ledger(&["metrics", "--prune", "--keep", "0"]);
    assert_eq!(rc, 1);
    assert!(err.contains("--keep must be >= 1"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn completions_subcommand_and_errors() {
    let cases = [
        (&["completions", "bash"][..], "complete -F _pacbolt pacbolt"),
        (&["completions", "zsh"][..], "#compdef pacbolt"),
        (&["completions", "fish"][..], "complete -c pacbolt"),
        (&["completions", "nushell"][..], "export extern pacbolt"),
        (&["completions", "nu"][..], "export extern pacbolt"),
        (
            &["completions", "elvish"][..],
            "edit:completion:arg-completer[pacbolt]",
        ),
        (
            &["completions", "powershell"][..],
            "Register-ArgumentCompleter",
        ),
        (&["completions", "pwsh"][..], "Register-ArgumentCompleter"),
        (&["completion", "fish"][..], "complete -c pacbolt"),
    ];
    for (args, needle) in cases {
        let (rc, out, err) = run(args);
        assert_eq!(rc, 0, "args={:?} stderr={}", args, err);
        assert!(err.is_empty(), "args={:?} unexpected stderr={}", args, err);
        assert!(out.contains(needle), "args={:?} missing {:?}", args, needle);
    }

    for help_flag in ["-h", "--help"] {
        let (rc, out, err) = run(&["completions", help_flag]);
        assert_eq!(rc, 0);
        assert!(out.is_empty());
        assert!(err.contains("Usage of completions:"));
        for sh in ["bash", "zsh", "fish", "nushell", "elvish", "powershell"] {
            assert!(err.contains(sh), "help missing shell {}", sh);
        }
    }

    let (rc, _, err) = run(&["completions"]);
    assert_eq!(rc, 1);
    assert!(err.contains("missing shell name"));

    let (rc, _, err) = run(&["completions", "tcsh"]);
    assert_eq!(rc, 1);
    assert!(err.contains("unsupported shell"));

    let (rc, _, err) = run(&["completions", "bash", "zsh"]);
    assert_eq!(rc, 1);
    assert!(err.contains("unexpected extra argument: zsh"));

    let (rc, _, err) = run(&["completions", "--bogus"]);
    assert_eq!(rc, 1);
    assert!(err.contains("flag provided but not defined: -bogus"));

    let (rc, _, err) = run(&["diagnose", "-h"]);
    assert_eq!(rc, 0);
    assert!(err.starts_with("Usage of diagnose:\n"));

    let (rc, _, err) = run(&["diagnose", "--bogus"]);
    assert_eq!(rc, 1);
    assert!(err.contains("flag provided but not defined: -bogus"));
}
