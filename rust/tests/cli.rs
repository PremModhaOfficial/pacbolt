use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pacbolt")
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
