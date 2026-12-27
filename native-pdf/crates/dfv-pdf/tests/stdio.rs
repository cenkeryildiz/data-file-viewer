//! The real `dfv-pdf` process: launch, stdout discipline, exit status.

use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_dfv-pdf"))
}

fn exchange(input: &[u8]) -> (Vec<Value>, String, Option<i32>) {
    let mut child = bin()
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dfv-pdf");
    let mut stdin = child.stdin.take().unwrap();
    let data = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    }); // dropping stdin at the end of the thread is end of input
    let out = child.wait_with_output().expect("wait");
    writer.join().unwrap();
    let text = String::from_utf8(out.stdout).expect("stdout is UTF-8");
    let frames = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("non-frame on stdout: {l}")))
        .collect();
    (
        frames,
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

#[test]
fn stdio_round_trip_and_clean_eof() {
    let input = b"{\"protocol_version\":1,\"request_id\":1,\"method\":\"get_capabilities\"}\n\
{\"protocol_version\":1,\"request_id\":2,\"method\":\"release_resource\",\"session_id\":\"s\",\"params\":{\"handle\":\"missing\"}}\n";
    let (f, stderr, code) = exchange(input);
    assert_eq!(code, Some(0));
    assert_eq!(f.len(), 2);
    assert_eq!(f[0]["result"]["service_available"], true);
    assert_eq!(f[0]["result"]["engine"]["editing"], true);
    assert_eq!(f[0]["result"]["engine"]["history"], true);
    // Inline operations settle before EOF; queued engine work may be cancelled.
    assert_eq!(f[1]["result"]["released"], false);
    assert!(
        stderr.lines().all(|l| l.starts_with("pdf_worker: ")),
        "{stderr}"
    );
}

#[test]
fn shutdown_exits_zero_with_unread_input() {
    let (f, _, code) = exchange(
        b"{\"protocol_version\":1,\"request_id\":1,\"method\":\"shutdown\"}\n{\"protocol_version\":1,\"request_id\":2,\"method\":\"get_capabilities\"}\n",
    );
    assert_eq!(code, Some(0));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0]["result"]["ok"], true);
}

#[test]
fn oversize_and_truncated_through_the_pipe() {
    let mut input = vec![b'x'; 8 * 1024 * 1024 + 1];
    input.push(b'\n');
    input.extend_from_slice(
        b"{\"protocol_version\":1,\"request_id\":1,\"method\":\"get_capabilities\"}\n{\"trunc",
    );
    let (f, _, code) = exchange(&input);
    assert_eq!(code, Some(0));
    let reasons: Vec<&str> = f
        .iter()
        .map(|x| x["error"]["reason"].as_str().unwrap_or("ok"))
        .collect();
    assert_eq!(reasons, ["frame_too_large", "ok", "truncated_frame"]);
}

#[test]
fn immediate_eof() {
    let (f, _, code) = exchange(b"");
    assert_eq!(code, Some(0));
    assert!(f.is_empty());
}

#[test]
fn usage_errors_never_touch_stdout() {
    for args in [&[][..], &["--bogus"][..], &["--stdio", "extra"][..]] {
        let out = bin().args(args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--stdio"));
    }
}
