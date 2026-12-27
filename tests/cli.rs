use std::process::Command;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_bittorrent-sim")
}

#[test]
fn cli_help_exits_zero() {
    let out = Command::new(bin_path())
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--peers"));
    assert!(stdout.contains("--pieces"));
    assert!(stdout.contains("--seed"));
    assert!(stdout.contains("--json"));
}

#[test]
fn cli_json_output_is_deterministic_across_runs() {
    let run = || {
        Command::new(bin_path())
            .args(["--peers", "8", "--pieces", "16", "--seed", "42", "--json"])
            .output()
            .expect("run --json")
    };
    let a = run();
    let b = run();
    assert!(a.status.success());
    assert!(b.status.success());
    assert_eq!(a.stdout, b.stdout);
    let text = String::from_utf8(a.stdout).expect("utf8");
    assert!(text.contains("\"all_complete\":true"));
    assert!(text.contains("\"completed_peers\":8"));
    assert!(text.contains("\"pieces_verified\":112"));
    assert!(text.contains("\"dht_nodes\":8"));
    assert!(text.contains("\"dht_lookup_found\":true"));
}

#[test]
fn cli_rejects_bad_flags_and_invalid_config_with_nonzero_codes() {
    let bad_flag = Command::new(bin_path())
        .arg("--does-not-exist")
        .output()
        .expect("bad flag");
    assert_eq!(bad_flag.status.code(), Some(2));

    let bad_value = Command::new(bin_path())
        .args(["--peers", "abc"])
        .output()
        .expect("bad value");
    assert_eq!(bad_value.status.code(), Some(2));

    let bad_cfg = Command::new(bin_path())
        .args(["--peers", "1", "--pieces", "8"])
        .output()
        .expect("bad cfg");
    assert_eq!(bad_cfg.status.code(), Some(1));
}
