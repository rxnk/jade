//! The decode worker, talked to directly. Also makes cargo build the jade binary, which the unit
//! tests start as their worker.

use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

fn worker(job: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jade"));
    command.arg("--decode-worker").stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(job.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn a_job_it_cannot_read_ends_the_worker() {
    for job in ["", "{}", "not json"] {
        let output = worker(job);
        assert!(!output.status.success() && output.stdout.is_empty(), "{job:?}");
    }
}

#[test]
fn the_worker_checks_the_address_too() {
    let output = worker(
        r#"{"probe": true, "url": "http://127.0.0.1:1/a.mp3", "headers": [], "length": null,
            "public_only": true, "start_ms": 0, "ffmpeg": "ffmpeg"}"#,
    );
    assert_eq!(output.stdout[0], b'F');
    assert!(String::from_utf8_lossy(&output.stdout[5..]).contains("not an address on the public internet"));
}
