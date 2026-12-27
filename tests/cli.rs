use std::io::Write;
use std::process::{Command, Stdio};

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
fn cli_json_output_is_valid_typed_json_and_deterministic_across_runs() {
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

    // Parse stdout strictly via Python's stdlib json.loads and assert exact typed fields.
    let mut py = Command::new("python3")
        .args([
            "-c",
            "import json, sys; d = json.loads(sys.stdin.read()); \
             assert d['seed'] == 42 and d['peers'] == 8 and d['pieces'] == 16; \
             assert d['all_complete'] is True and d['completed_peers'] == 8; \
             assert d['pieces_verified'] == 112 and d['pieces_rejected'] == 0; \
             assert d['dht_nodes'] == 8 and d['dht_lookup_found'] is True; \
             assert sorted(d['completion_order']) == list(range(8)); \
             assert len(d['torrent_root_hash']) == 64 and len(d['swarm_state_hash']) == 64",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python3 json validator");
    py.stdin
        .as_mut()
        .expect("stdin")
        .write_all(&a.stdout)
        .expect("write stdout to python");
    let py_out = py.wait_with_output().expect("wait python3");
    assert!(
        py_out.status.success(),
        "JSON validation failed: {}",
        String::from_utf8_lossy(&py_out.stderr)
    );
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

#[cfg(unix)]
#[test]
fn cli_rejects_non_utf8_argument_with_exit_code_2() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let bad_os = OsStr::from_bytes(&[0xff, 0xfe]);
    let out = Command::new(bin_path())
        .arg(bad_os)
        .output()
        .expect("run with non-utf8 arg");
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn python_baseline_rejects_nonpositive_bandwidth() {
    let bench_dir = format!("{}/benchmarks", env!("CARGO_MANIFEST_DIR"));
    let script = "\
import sys
sys.path.insert(0, sys.argv[1])
import bench
for bad in [(1, 0, 64), (1, 64, 0), (1, -1, 64), (-1, 64, 64)]:
    try:
        bench.transfer_time_ms(*bad)
        raise SystemExit(1)
    except ValueError:
        pass
";
    let out = Command::new("python3")
        .args(["-c", script, &bench_dir])
        .output()
        .expect("run python bandwidth guard test");
    assert!(
        out.status.success(),
        "python guard test failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
