//! `kaibo decide` end to end: the real binary, a blank environment, a local listener
//! standing in for the Gemini Decisions API.
//!
//! The exit codes are the contract under test. 2 means the request was wrong (bad
//! `--questions`), 3 means the environment blocked a valid request (a missing attached
//! file, a missing key), 0 means answers printed.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use tempfile::tempdir;

const NOUL: &str = r#"{"v":{"type":"noul","instructions":"The image shows a circle."}}"#;

/// A PNG signature plus filler: enough for the content sniffer, never decoded here.
fn png() -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    v.extend_from_slice(&[0u8; 32]);
    v
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Write a config with one Gemini backend at `base_url` and a `judge` decision cast.
fn config(home: &Path, base_url: &str, key_file: &Path) {
    let dir = home.join("config").join("kaibo");
    std::fs::create_dir_all(&dir).unwrap(); // test-only temp dir, not the project
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[backends.gem]\nkind = \"gemini\"\nbase_url = \"{base_url}\"\n\
             api_key_file = {:?}\n\n[casts.judge]\ndecision = \"gem/gemini-decision-1\"\n\n\
             [server]\ncast = \"judge\"\n",
            key_file.display().to_string()
        ),
    )
    .unwrap(); // test-only temp file, not the project
}

/// Run `kaibo decide` from `cwd` with a blank environment rooted at `home`.
fn decide(cwd: &Path, home: &Path, args: &[&str], stdin: Option<&str>) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kaibo"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("NO_COLOR", "1")
        .current_dir(cwd)
        .arg("decide")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kaibo");
    // Close stdin at once when nothing is piped, so the CLI sees an empty pipe.
    let mut pipe = child.stdin.take().unwrap();
    if let Some(text) = stdin {
        pipe.write_all(text.as_bytes()).unwrap();
    }
    drop(pipe);
    let out = child.wait_with_output().expect("kaibo exits");
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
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

const ANSWER: &str = r#"{"answers":{"v":{"type":"noul","noul":0.91,"confidence":0.91}},"usage":{"total_input_tokens":1100,"total_output_tokens":0,"total_tokens":1100}}"#;

/// The same reply for a question the flags named `ask1`.
const ASK_ANSWER: &str = r#"{"answers":{"ask1":{"type":"noul","noul":0.91,"confidence":0.91}},"usage":{"total_input_tokens":1100,"total_output_tokens":0,"total_tokens":1100}}"#;

/// An image rides to the provider as a typed part, the answers print, and exit is 0.
#[test]
fn an_attached_image_is_sent_and_the_answers_print() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    std::fs::write(work.path().join("shot.png"), png()).unwrap(); // test-only temp file
    let (base, rx) = serve_once(ANSWER);
    config(home.path(), &base, &key);

    let run = decide(
        work.path(),
        home.path(),
        &[
            "a screenshot",
            "--questions",
            NOUL,
            "--attach",
            "shot.png",
            "--image-resolution",
            "low",
        ],
        None,
    );
    assert_eq!(run.code, 0, "stderr: {}", run.stderr);
    assert!(run.stdout.contains("\"noul\": 0.91"), "{}", run.stdout);
    assert!(run.stdout.contains("cast `judge`"), "{}", run.stdout);
    let req = rx.recv().unwrap();
    assert!(req.contains("\"type\":\"image\""), "{req}");
    assert!(req.contains("\"mime_type\":\"image/png\""), "{req}");
    assert!(req.contains("\"resolution\":\"low\""), "{req}");
    assert!(req.contains("a screenshot"), "{req}");
}

/// `--json` wraps the answers, cast, model, and usage in one envelope.
#[test]
fn json_prints_one_envelope() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    let (base, _rx) = serve_once(ANSWER);
    config(home.path(), &base, &key);

    let run = decide(
        work.path(),
        home.path(),
        &["s", "--questions", NOUL, "--json"],
        None,
    );
    assert_eq!(run.code, 0, "stderr: {}", run.stderr);
    let v: serde_json::Value = serde_json::from_str(run.stdout.trim()).expect("one JSON value");
    assert_eq!(v["cast"], "judge");
    assert_eq!(v["usage"]["input_tokens"], 1100);
    assert_eq!(v["answers"]["v"]["noul"], 0.91);
}

/// Text piped on stdin is appended to the state, after a blank line.
#[test]
fn piped_text_is_appended_to_the_state() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    let (base, rx) = serve_once(ANSWER);
    config(home.path(), &base, &key);

    let run = decide(
        work.path(),
        home.path(),
        &["the command:", "--questions", NOUL],
        Some("git push --force\n"),
    );
    assert_eq!(run.code, 0, "stderr: {}", run.stderr);
    let req = rx.recv().unwrap();
    assert!(req.contains(r"the command:\n\ngit push --force"), "{req}");
}

/// A file named on the command line is operator input, so one outside the allowed set
/// is still sent (#91): the boundary bounds MCP callers and the model, not `--attach`.
#[test]
fn a_file_outside_the_allowed_set_is_sent() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    std::fs::write(outside.path().join("shot.png"), png()).unwrap(); // test-only temp file
    let (base, rx) = serve_once(ANSWER);
    config(home.path(), &base, &key);

    let far = outside.path().join("shot.png");
    let run = decide(
        work.path(),
        home.path(),
        &["s", "--questions", NOUL, "--attach", far.to_str().unwrap()],
        None,
    );
    assert_eq!(run.code, 0, "stdout: {} stderr: {}", run.stdout, run.stderr);
    let req = rx.recv().unwrap();
    assert!(req.contains("\"mime_type\":\"image/png\""), "{req}");
}

/// A missing file is still refused before any request: exit 3, naming the path.
#[test]
fn a_missing_attachment_exits_3() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    config(home.path(), "http://127.0.0.1:1", &key);

    let far = outside.path().join("missing.png");
    let run = decide(
        work.path(),
        home.path(),
        &["s", "--questions", NOUL, "--attach", far.to_str().unwrap()],
        None,
    );
    assert_eq!(run.code, 3, "stdout: {} stderr: {}", run.stdout, run.stderr);
    assert!(run.stderr.contains("missing.png"), "{}", run.stderr);
}

/// A missing key file is an environment problem, not a mistake in the command: exit 3.
#[test]
fn a_missing_key_exits_3() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    config(
        home.path(),
        "http://127.0.0.1:1",
        &home.path().join("no-such-key"),
    );

    let run = decide(work.path(), home.path(), &["s", "--questions", NOUL], None);
    assert_eq!(run.code, 3, "stdout: {} stderr: {}", run.stdout, run.stderr);
}

/// A malformed `--questions` is a usage error: exit 2, and the message shows the shape.
#[test]
fn malformed_questions_exit_2() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    config(home.path(), "http://127.0.0.1:1", &key);

    let run = decide(
        work.path(),
        home.path(),
        &["s", "--questions", "{nope"],
        None,
    );
    assert_eq!(run.code, 2, "stderr: {}", run.stderr);
    assert!(run.stderr.contains("question"), "{}", run.stderr);
}

/// `--print-questions` prints the JSON the flags expand to and exits 0, with no config
/// and no key: the flags are literal, so `--choice` labels are sent as typed.
#[test]
fn print_questions_shows_the_expansion_without_a_key() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let run = decide(
        work.path(),
        home.path(),
        &[
            "--print-questions",
            "--ask",
            "The image shows an error dialog.",
            "--choice",
            "Which app? | terminal, browser, other",
            "--score",
            "How severe? | none, low, high",
        ],
        None,
    );
    assert_eq!(run.code, 0, "stderr: {}", run.stderr);
    let v: serde_json::Value = serde_json::from_str(&run.stdout).expect("stdout is JSON");
    assert_eq!(v["ask1"]["type"], "noul");
    assert_eq!(
        v["ask1"]["instructions"],
        "The image shows an error dialog."
    );
    assert_eq!(v["choice1"]["criteria"]["browser"], "browser");
    assert!(v["choice1"]["criteria"].get("other").is_some());
    assert_eq!(
        v["choice1"]["criteria"].as_object().unwrap().len(),
        3,
        "no label added"
    );
    assert_eq!(
        v["score1"]["criteria"],
        serde_json::json!(["none", "low", "high"])
    );
}

/// A flag question that reuses a `--questions` id is refused, not silently replaced.
#[test]
fn a_repeated_question_id_exits_2() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let run = decide(
        work.path(),
        home.path(),
        &[
            "--print-questions",
            "--ask",
            "x",
            "--questions",
            r#"{"ask1":{"type":"noul","instructions":"y"}}"#,
        ],
        None,
    );
    assert_eq!(run.code, 2, "stderr: {}", run.stderr);
    assert!(run.stderr.contains("ask1"), "{}", run.stderr);
}

/// A `--choice` with no `|` is a usage error that shows the shape.
#[test]
fn a_choice_without_labels_exits_2() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let run = decide(
        work.path(),
        home.path(),
        &["--print-questions", "--choice", "Which app?"],
        None,
    );
    assert_eq!(run.code, 2, "stderr: {}", run.stderr);
    assert!(run.stderr.contains("QUESTION | item"), "{}", run.stderr);
}

/// No question flag at all is a usage error, and so is no state with no file.
#[test]
fn no_questions_or_no_state_exits_2() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let run = decide(work.path(), home.path(), &["s"], None);
    assert_eq!(run.code, 2, "stderr: {}", run.stderr);
    assert!(run.stderr.contains("no questions"), "{}", run.stderr);

    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    config(home.path(), "http://127.0.0.1:1", &key);
    let run = decide(work.path(), home.path(), &["--ask", "x"], None);
    assert_eq!(run.code, 2, "stderr: {}", run.stderr);
    assert!(run.stderr.contains("no state"), "{}", run.stderr);
}

/// With only a file, the state is the placeholder; piped text is appended to it, and the
/// questions come from `--ask`.
#[test]
fn an_attachment_with_no_state_sends_the_placeholder_and_piped_text() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let key = home.path().join("key");
    std::fs::write(&key, "k\n").unwrap(); // test-only temp file
    std::fs::write(work.path().join("shot.png"), png()).unwrap(); // test-only temp file
    let (base, rx) = serve_once(ASK_ANSWER);
    config(home.path(), &base, &key);

    let run = decide(
        work.path(),
        home.path(),
        &[
            "--attach",
            "shot.png",
            "--ask",
            "The image shows a timeout.",
        ],
        Some("Focus on the error code\n"),
    );
    assert_eq!(run.code, 0, "stderr: {}", run.stderr);
    let req = rx.recv().unwrap();
    assert!(
        req.contains(r"See the attached file.\n\nFocus on the error code"),
        "{req}"
    );
    assert!(req.contains("The image shows a timeout."), "{req}");
    assert!(req.contains("\"type\":\"image\""), "{req}");
}

/// A preview does not read config: a broken one does not stop it.
#[test]
fn print_questions_ignores_a_broken_config() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config/kaibo")).unwrap(); // test-only temp dir
    std::fs::write(home.path().join("config/kaibo/config.toml"), "[[[nope").unwrap(); // test-only temp file
    let run = decide(
        work.path(),
        home.path(),
        &["--print-questions", "--ask", "x"],
        None,
    );
    assert_eq!(run.code, 0, "stderr: {}", run.stderr);
    assert!(run.stdout.contains("ask1"), "{}", run.stdout);
}

/// A blank `--ask` and a non-question `--questions` value fail the preview too.
#[test]
fn print_questions_refuses_what_the_real_call_would() {
    let home = tempdir().unwrap();
    let work = tempdir().unwrap();
    let run = decide(
        work.path(),
        home.path(),
        &["--print-questions", "--ask", "  "],
        None,
    );
    assert_eq!(run.code, 2, "stderr: {}", run.stderr);
    let run = decide(
        work.path(),
        home.path(),
        &["--print-questions", "--questions", r#"{"q":42}"#],
        None,
    );
    assert_eq!(run.code, 2, "stderr: {}", run.stderr);
}
