//! A CLI `--attach` outside the allowed set is operator input (#91), end to end.
//!
//! `tests/attach.rs` hands `AttachOrigin::Operator` to the resolver directly, so it cannot
//! see which origin `src/cli.rs` passes. These tests run the real binary, so changing a
//! call site in `cli.rs` to `Caller` turns them red. `decide` has its own case in
//! `tests/decide_cli.rs`. Each test starts from a blank environment.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use tempfile::tempdir;

/// A line no other file or prompt contains, so seeing it in a request proves the file was read.
const MARKER: &str = "OPERATOR-ATTACH-MARKER-7f3a";

const COMPLETION: &str = r#"{"id":"c1","object":"chat.completion","created":0,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// One canned reply on a local port; the raw request it saw comes back on the channel.
fn serve_once(body: &'static str) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = sock.read(&mut buf).unwrap_or(0);
            req.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&req).to_string();
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if req.len() >= end + 4 + len {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(reply.as_bytes());
        let _ = tx.send(String::from_utf8_lossy(&req).into_owned());
    });
    (base, rx)
}

/// An `openai`-kind backend at `base_url` (no key) and a cast `t` whose synth runs on it.
/// `lane` is empty for an interactive synth or `, lane = "batch"` for a batch one.
fn config(home: &Path, base_url: &str, kind: &str, lane: &str) {
    let dir = home.join("config").join("kaibo");
    std::fs::create_dir_all(&dir).unwrap(); // test-only temp dir, not the project
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[backends.loc]\nkind = \"{kind}\"\nbase_url = \"{base_url}\"\nkey_optional = true\n\n\
             [casts.t]\nexplorer = \"loc/m\"\nsynth = {{ backend = \"loc\", id = \"m\"{lane} }}\n\n\
             [server]\ncast = \"t\"\n"
        ),
    )
    .unwrap(); // test-only temp file, not the project
}

/// Run `kaibo <args>` from `cwd` with a blank environment rooted at `home`.
fn kaibo(cwd: &Path, home: &Path, args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_kaibo"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("NO_COLOR", "1")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn kaibo");
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The project (`work`, the launch cwd) and a file in a different directory.
fn fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    tempfile::TempDir,
    String,
) {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let far = outside.path().join("note.txt");
    std::fs::write(&far, format!("{MARKER}\n")).unwrap(); // test-only temp file
    let far = far.to_str().unwrap().to_owned();
    (home, work, outside, far)
}

/// `oneshot --attach` sends a file from outside the launch directory.
#[test]
fn oneshot_sends_a_file_outside_the_allowed_set() {
    let (home, work, _outside, far) = fixture();
    let (base, rx) = serve_once(COMPLETION);
    config(home.path(), &format!("{base}/v1"), "openai", "");

    let run = kaibo(
        work.path(),
        home.path(),
        &["oneshot", "what is in the file?", "--attach", &far],
    );
    assert_eq!(run.code, 0, "stdout: {} stderr: {}", run.stdout, run.stderr);
    let req = rx.recv().unwrap();
    assert!(req.contains(MARKER), "the request carries the file: {req}");
}

/// `consult --attach` inlines a file from outside the project root when it fits the budget.
#[test]
fn consult_inlines_a_file_outside_the_project_root() {
    let (home, work, _outside, far) = fixture();
    std::fs::write(work.path().join("Cargo.toml"), "[package]\n").unwrap(); // test-only temp file
    let (base, rx) = serve_once(COMPLETION);
    config(home.path(), &format!("{base}/v1"), "openai", "");

    let run = kaibo(
        work.path(),
        home.path(),
        &["consult", "what is in the file?", "--attach", &far],
    );
    assert_eq!(run.code, 0, "stdout: {} stderr: {}", run.stdout, run.stderr);
    let req = rx.recv().unwrap();
    assert!(req.contains(MARKER), "the request carries the file: {req}");
}

/// `batch submit --attach` passes the attachment check for a file outside the allowed set.
/// The provider is a closed port, so the command fails later, at the network. The test
/// asserts it got that far: a refusal at the attachment check names the allowed set.
#[test]
fn batch_submit_gets_past_the_attachment_check_for_a_file_outside_the_allowed_set() {
    let (home, work, _outside, far) = fixture();
    config(
        home.path(),
        "http://127.0.0.1:1",
        "gemini",
        ", lane = \"batch\"",
    );

    let run = kaibo(
        work.path(),
        home.path(),
        &["batch", "submit", "one prompt", "--attach", &far],
    );
    let text = format!("{}{}", run.stdout, run.stderr);
    assert_ne!(
        run.code, 0,
        "a closed provider port must fail the submit: {text}"
    );
    assert!(
        !text.contains("allowed set") && !text.contains("outside"),
        "the attachment was refused at the boundary: {text}"
    );
    assert!(
        text.contains("127.0.0.1") || text.to_lowercase().contains("connect"),
        "the failure should come from the provider call, not an earlier step: {text}"
    );
}
