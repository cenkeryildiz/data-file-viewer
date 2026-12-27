//! `dfv-pdf --stdio`: the native PDF engine worker, protocol v1 over stdin/stdout.
//!
//! Stdout is the protocol, so it is guarded at the descriptor level, as the reference worker
//! does (ENGINE_HOST_CONTRACT.md §2 "Standard streams"): the real stdout is duplicated to a
//! private close-on-exec descriptor only the frame writer holds, then descriptor 1 is pointed
//! at stderr and descriptor 0 at /dev/null. Anything a library or a child writes "to stdout"
//! lands in the diagnostic stream; no child can read a request meant for the worker.
//! Diagnostics are `pdf_worker:`-prefixed lines on stderr and never carry document text.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::process::ExitCode;

const USAGE: &str = "usage: dfv-pdf --stdio";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["--stdio"] => {}
        ["--help"] | ["-h"] => {
            println!(
                "{USAGE}\n\nPDF engine worker (NDJSON over stdio, protocol v1).\n  --stdio  speak the protocol on stdin/stdout (the only transport)"
            );
            return ExitCode::SUCCESS;
        }
        ["--version"] => {
            println!(
                "dfv-pdf {} (protocol 1; native PDF; pdfcraft {})",
                env!("CARGO_PKG_VERSION"),
                dfv_pdf_engine::PDFCRAFT_REV
            );
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}\ndfv-pdf: error: the following arguments are required: --stdio");
            return ExitCode::from(2);
        }
    }

    install_panic_hook();
    let (proto_in, proto_out) = match isolate_stdio() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("pdf_worker: ERROR cannot isolate stdio ({:?})", e.kind());
            return ExitCode::from(1);
        }
    };
    if !dfv_pdf_engine::available() {
        eprintln!(
            "pdf_worker: WARNING native engine not implemented in this build (D4.1 stub); the worker answers protocol methods only"
        );
    }
    let mut out = BufWriter::new(proto_out);
    let status = dfv_pdf_protocol::serve_scheduled(
        dfv_pdf_engine::PdfcraftEngine::default,
        BufReader::with_capacity(1 << 16, proto_in),
        &mut out,
    )
    .unwrap_or(1);
    let _ = out.flush();
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}

/// Panics are reported by location only: a payload could quote text being edited.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let at = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown".into());
        eprintln!("pdf_worker: ERROR panic at {at}");
    }));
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
    // TODO(D4.x Windows): SetStdHandle equivalents. Until then use the handles directly.
    use std::os::windows::io::AsHandle;
    let proto_out = File::from(std::io::stdout().as_handle().try_clone_to_owned()?);
    let proto_in = File::from(std::io::stdin().as_handle().try_clone_to_owned()?);
    Ok((proto_in, proto_out))
}
