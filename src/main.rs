#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use bittorrent_sim::sha256;
use bittorrent_sim::sim::{Swarm, SwarmConfig, SwarmSummary};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOptions {
    config: SwarmConfig,
    json: bool,
    help: bool,
}

fn usage() -> &'static str {
    "Usage: bittorrent-sim [OPTIONS]\n\
     \n\
     Options:\n\
       --peers <N>        Total peers in swarm including 1 seeder (default: 20)\n\
       --pieces <N>       Number of torrent pieces (default: 64)\n\
       --piece-len <N>    Bytes per piece (default: 4096)\n\
       --up-kbps <N>      Per-peer upload cap in kbps (default: 64)\n\
       --down-kbps <N>    Per-peer download cap in kbps (default: 256)\n\
       --rtt-ms <N>       Link round-trip latency in ms (default: 40)\n\
       --seed <N>         Deterministic simulation PRNG seed (default: 42)\n\
       --json             Emit machine-readable JSON telemetry\n\
       -h, --help         Print this help message\n"
}

fn parse_args<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut config = SwarmConfig::default();
    let mut json = false;
    let mut help = false;
    let mut iter = args.into_iter();

    while let Some(raw_os) = iter.next() {
        let raw = raw_os
            .into_string()
            .map_err(|_| "non-UTF-8 CLI argument is not supported".to_string())?;
        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (raw, None),
        };

        let mut next_val = |name: &str| -> Result<String, String> {
            if let Some(v) = inline_val.clone() {
                Ok(v)
            } else {
                let raw_val = iter
                    .next()
                    .ok_or_else(|| format!("missing value for {name}"))?;
                raw_val
                    .into_string()
                    .map_err(|_| format!("non-UTF-8 value for {name}"))
            }
        };

        match flag.as_str() {
            "-h" | "--help" => {
                if inline_val.is_some() {
                    return Err(format!("flag {flag} does not accept a value"));
                }
                help = true;
            }
            "--json" => {
                if inline_val.is_some() {
                    return Err("--json does not accept a value".to_string());
                }
                json = true;
            }
            "--peers" => {
                let v = next_val("--peers")?;
                config.peer_count = v
                    .parse()
                    .map_err(|_| format!("invalid integer for --peers: {v}"))?;
            }
            "--pieces" => {
                let v = next_val("--pieces")?;
                config.piece_count = v
                    .parse()
                    .map_err(|_| format!("invalid integer for --pieces: {v}"))?;
            }
            "--piece-len" => {
                let v = next_val("--piece-len")?;
                config.piece_len = v
                    .parse()
                    .map_err(|_| format!("invalid integer for --piece-len: {v}"))?;
            }
            "--up-kbps" => {
                let v = next_val("--up-kbps")?;
                config.up_kbps = v
                    .parse()
                    .map_err(|_| format!("invalid integer for --up-kbps: {v}"))?;
            }
            "--down-kbps" => {
                let v = next_val("--down-kbps")?;
                config.down_kbps = v
                    .parse()
                    .map_err(|_| format!("invalid integer for --down-kbps: {v}"))?;
            }
            "--rtt-ms" => {
                let v = next_val("--rtt-ms")?;
                config.rtt_ms = v
                    .parse()
                    .map_err(|_| format!("invalid integer for --rtt-ms: {v}"))?;
            }
            "--seed" => {
                let v = next_val("--seed")?;
                config.seed = v
                    .parse()
                    .map_err(|_| format!("invalid integer for --seed: {v}"))?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(CliOptions { config, json, help })
}

fn format_u32_array(vals: &[u32]) -> String {
    let mut out = String::from("[");
    for (i, v) in vals.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&v.to_string());
    }
    out.push(']');
    out
}

fn format_u64_array(vals: &[u64]) -> String {
    let mut out = String::from("[");
    for (i, v) in vals.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&v.to_string());
    }
    out.push(']');
    out
}

fn format_json(s: &SwarmSummary) -> String {
    format!(
        "{{\"seed\":{},\"peers\":{},\"pieces\":{},\"piece_len\":{},\"completed_peers\":{},\"all_complete\":{},\"completion_ms\":{},\"events_processed\":{},\"pieces_verified\":{},\"pieces_rejected\":{},\"cancels_sent\":{},\"unchoke_rounds\":{},\"opt_unchoke_rounds\":{},\"completion_order\":{},\"completion_ticks_ms\":{},\"torrent_root_hash\":\"{}\",\"swarm_state_hash\":\"{}\",\"dht_nodes\":{},\"dht_lookup_hops\":{},\"dht_lookup_found\":{}}}",
        s.seed,
        s.peers,
        s.pieces,
        s.piece_len,
        s.completed_peers,
        s.all_complete,
        s.completion_ms,
        s.events_processed,
        s.pieces_verified,
        s.pieces_rejected,
        s.cancels_sent,
        s.unchoke_rounds,
        s.opt_unchoke_rounds,
        format_u32_array(&s.completion_order),
        format_u64_array(&s.completion_ticks_ms),
        sha256::to_hex(&s.torrent_root_hash),
        sha256::to_hex(&s.swarm_state_hash),
        s.dht_nodes,
        s.dht_lookup_hops,
        s.dht_lookup_found,
    )
}

fn write_stdout_line(text: &str) -> Result<(), io::Error> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")
}

fn write_stdout_raw(text: &str) -> Result<(), io::Error> {
    let mut out = io::stdout().lock();
    write!(out, "{text}")
}

fn handle_stdout_result(res: Result<(), io::Error>, ok_code: ExitCode) -> ExitCode {
    match res {
        Ok(()) => ok_code,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "error writing stdout: {err}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    let opts = match parse_args(env::args_os().skip(1)) {
        Ok(o) => o,
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "error: {err}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };

    if opts.help {
        return handle_stdout_result(write_stdout_raw(usage()), ExitCode::SUCCESS);
    }

    let mut swarm = match Swarm::new(opts.config) {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "error: {err}");
            return ExitCode::from(1);
        }
    };

    let summary = match swarm.run() {
        Ok(s) => s,
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "error: {err}");
            return ExitCode::from(1);
        }
    };

    let output = if opts.json {
        format_json(&summary)
    } else {
        format!(
            "seed={} peers={} pieces={} completed={}/{} completion_ms={} events={} verified={} cancels={} dht_hops={} state_hash={}",
            summary.seed,
            summary.peers,
            summary.pieces,
            summary.completed_peers,
            summary.peers,
            summary.completion_ms,
            summary.events_processed,
            summary.pieces_verified,
            summary.cancels_sent,
            summary.dht_lookup_hops,
            sha256::to_hex(&summary.swarm_state_hash),
        )
    };

    let code = if summary.all_complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    };
    handle_stdout_result(write_stdout_line(&output), code)
}
