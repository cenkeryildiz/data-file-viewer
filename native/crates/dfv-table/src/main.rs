//! `dfv-table --stdio`: the native table worker, protocol v1 over stdin/stdout.
//!
//! Stdout is the protocol, so it is guarded at the descriptor level as in `dfv-pdf`: the real
//! stdout is duplicated to a private close-on-exec descriptor only the frame writer holds, then
//! descriptor 1 is pointed at stderr and descriptor 0 at /dev/null. Diagnostics are
//! `table_worker:`-prefixed stderr lines and never carry file contents.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::process::ExitCode;

const USAGE: &str = "usage: dfv-table --stdio [--memory-mb N] [--threads N] [--deadline-ms N]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["--stdio", limits @ ..] => {
            if let Err(why) =
                engine_limits_from(limits).and_then(dfv_table_engine::set_engine_limits)
            {
                eprintln!("{USAGE}\ndfv-table: error: {why}");
                return ExitCode::from(2);
            }
        }
        ["--help"] | ["-h"] => {
            println!(
                "{USAGE}\n\nTable engine worker (NDJSON over stdio, protocol v1).\n  --stdio  speak the protocol on stdin/stdout (the only transport)\n  --memory-mb, --threads, --deadline-ms  engine limits for this worker (defaults: unlimited memory, all cores, no deadline)"
            );
            return ExitCode::SUCCESS;
        }
        ["--version"] => {
            println!(
                "dfv-table {} (protocol 1; native table worker)",
                env!("CARGO_PKG_VERSION")
            );
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}\ndfv-table: error: the following arguments are required: --stdio");
            return ExitCode::from(2);
        }
    }
    // Panics are reported by location only: a payload could quote file contents.
    std::panic::set_hook(Box::new(|info| {
        let at = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown".into());
        eprintln!("table_worker: ERROR panic at {at}");
    }));
    let (proto_in, proto_out) = match isolate_stdio() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("table_worker: ERROR cannot isolate stdio ({:?})", e.kind());
            return ExitCode::from(1);
        }
    };
    let mut out = BufWriter::new(proto_out);
    let input = BufReader::with_capacity(1 << 16, proto_in);
    let limits = dfv_table_protocol::Limits {
        deadline_ms: dfv_table_engine::engine_limits().deadline_ms,
        ..Default::default()
    };
    // The test-only document engine needs both the feature and the variable; a default build cannot reach it.
    #[cfg(feature = "test-doc")]
    if std::env::var_os("DFV_TABLE_TEST_DOC").is_some() {
        eprintln!("table_worker: WARNING test document engine (D3.3): not a table format");
        let status = dfv_table_protocol::serve_scheduled(
            dfv_table_engine::testdoc::TestDoc::default,
            input,
            &mut out,
            limits,
        )
        .unwrap_or(1);
        let _ = out.flush();
        return ExitCode::from(u8::try_from(status).unwrap_or(1));
    }

    let status = dfv_table_protocol::serve_scheduled(
        dfv_table_engine::Tables::default,
        input,
        &mut out,
        limits,
    )
    .unwrap_or(1);
    let _ = out.flush();
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}

/// `--memory-mb N --threads N --deadline-ms N`, each at most once, any order; unnamed = default.
fn engine_limits_from(flags: &[&str]) -> Result<dfv_table_engine::EngineLimits, String> {
    let mut limits = dfv_table_engine::EngineLimits::defaults();
    let mut seen = Vec::new();
    for pair in flags.chunks(2) {
        let [name, value] = pair else {
            return Err(format!("{} needs a value", pair[0]));
        };
        if seen.contains(name) {
            return Err(format!("{name} given twice"));
        }
        seen.push(*name);
        let bad = || format!("{name} must be a whole number");
        match *name {
            "--memory-mb" => limits.memory_mb = value.parse().map_err(|_| bad())?,
            "--threads" => limits.threads = value.parse().map_err(|_| bad())?,
            "--deadline-ms" => limits.deadline_ms = value.parse().map_err(|_| bad())?,
            _ => return Err(format!("unknown argument {name}")),
        }
    }
    limits.validate()
}

#[cfg(test)]
mod tests {
    use super::engine_limits_from;

    #[test]
    fn limit_flags_parse_in_any_order_and_bad_ones_are_refused() {
        let d = dfv_table_engine::EngineLimits::defaults();
        assert_eq!(engine_limits_from(&[]), Ok(d));
        let l = engine_limits_from(&[
            "--deadline-ms",
            "5000",
            "--memory-mb",
            "256",
            "--threads",
            "1",
        ])
        .unwrap();
        assert_eq!((l.memory_mb, l.threads, l.deadline_ms), (256, 1, 5000));
        for bad in [
            &["--threads"][..],
            &["--threads", "x"],
            &["--threads", "1", "--threads", "1"],
            &["--memory-mb", "10"],
            &["--spill", "1"],
        ] {
            assert!(engine_limits_from(bad).is_err(), "{bad:?}");
        }
    }
}

#[cfg(unix)]
fn isolate_stdio() -> std::io::Result<(File, File)> {
    use std::os::fd::{AsFd, AsRawFd};
    let _ = std::io::stdout().flush();
    // try_clone_to_owned is F_DUPFD_CLOEXEC: the copies are not inherited by children.
    let proto_out = File::from(std::io::stdout().as_fd().try_clone_to_owned()?);
    let proto_in = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let devnull = File::open("/dev/null")?;
    // SAFETY: dup2 on descriptors this process owns; 0/1/2 stay open throughout.
    unsafe {
        if libc::dup2(2, 1) < 0 || libc::dup2(devnull.as_raw_fd(), 0) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((proto_in, proto_out))
}

#[cfg(not(unix))]
fn isolate_stdio() -> std::io::Result<(File, File)> {
    // shortcut: no descriptor redirection on Windows, port SetStdHandle when a Windows target is qualified.
    use std::os::windows::io::AsHandle;
    let proto_out = File::from(std::io::stdout().as_handle().try_clone_to_owned()?);
    let proto_in = File::from(std::io::stdin().as_handle().try_clone_to_owned()?);
    Ok((proto_in, proto_out))
}
