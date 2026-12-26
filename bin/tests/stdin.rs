//! `rustranslator translate -` end to end: the real binary, a mock translator on a local socket.
//!
//! The mock answers every chat completion with `PT: ` plus the last line of the prompt (the block's
//! text), and counts the requests — which is how the resumption test proves that a second run
//! never calls the translator for a block that is already in the registry.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const BIN: &str = env!("CARGO_BIN_EXE_rustranslator");

struct Mock {
    base_url: String,
    calls: Arc<AtomicUsize>,
}

fn start_mock() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let counter = counter.clone();
            std::thread::spawn(move || {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                // Read until the headers are in and Content-Length bytes of body follow.
                let body = loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let head = text[..split].to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if raw.len() >= split + 4 + len {
                            break text[split + 4..].to_string();
                        }
                    }
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                let prompt = request["messages"][0]["content"].as_str().unwrap();
                let last = prompt.lines().last().unwrap_or("");
                let answer = serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": format!("PT: {last}") } }]
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    Mock { base_url, calls }
}

/// A scratch directory with a config that points at the mock and has NO reviewer.
fn workspace(tag: &str, mock: &Mock) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rustranslator-stdin-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out = dir.join("out");
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.json");
    std::fs::write(
        &config,
        serde_json::json!({
            "target": "pt-BR",
            "translator": { "base_url": mock.base_url, "model": "mock" },
            "output": out,
        })
        .to_string(),
    )
    .unwrap();
    (config, out)
}

fn translate(config: &std::path::Path, stdin: &[u8], args: &[&str]) -> Output {
    let mut child = Command::new(BIN)
        .arg("translate")
        .args(args)
        .arg("--config")
        .arg(config)
        .arg("--quiet")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

const DOC: &str = "# Title\n\n<!-- page 12 -->\n\nFirst paragraph.\n\nSecond paragraph.\n";

#[test]
fn a_piped_document_is_translated_and_the_second_run_translates_nothing() {
    let mock = start_mock();
    let (config, out) = workspace("resume", &mock);

    let first = translate(&config, DOC.as_bytes(), &["-", "--name", "book"]);
    assert_eq!(first.status.code(), Some(0), "{}", String::from_utf8_lossy(&first.stderr));

    // Standard output is the path of the document, and nothing else.
    let expected = out.join("book_pt-br.md");
    let stdout = String::from_utf8(first.stdout).unwrap();
    assert_eq!(stdout, format!("{}\n", expected.display()));

    // The report is on standard error.
    let stderr = String::from_utf8(first.stderr).unwrap();
    assert!(stderr.contains("blocks     3 in the document, 3 translated now"), "{stderr}");

    // Content: translated blocks, and the page anchor untouched, in place.
    let written = std::fs::read_to_string(&expected).unwrap();
    assert_eq!(
        written,
        "# PT: Title\n\n<!-- page 12 -->\n\nPT: First paragraph.\n\nPT: Second paragraph.\n"
    );
    assert!(written.contains("\n\n<!-- page 12 -->\n\n"), "the anchor moved:\n{written}");
    assert!(written.contains("PT: First paragraph."), "{written}");
    assert!(written.contains("PT: Second paragraph."), "{written}");

    // The registry and the report are named after --name.
    assert!(out.join("book.pipeline.jsonl").is_file());
    assert!(out.join("book.review.md").is_file());
    let after_first = mock.calls.load(Ordering::SeqCst);
    assert_eq!(after_first, 3);

    // The same pipe again: every block is already in the registry.
    let second = translate(&config, DOC.as_bytes(), &["-", "--name", "book"]);
    assert_eq!(second.status.code(), Some(0));
    assert_eq!(mock.calls.load(Ordering::SeqCst), after_first, "a block was translated twice");
    let stderr = String::from_utf8(second.stderr).unwrap();
    assert!(stderr.contains("0 translated now, 3 already done"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&expected).unwrap(), written);
}

#[test]
fn dash_o_dash_puts_the_document_on_standard_output() {
    let mock = start_mock();
    let (config, out) = workspace("stdout", &mock);
    let run = translate(&config, DOC.as_bytes(), &["-", "--name", "book", "-o", "-"]);
    assert_eq!(run.status.code(), Some(0));
    let stdout = String::from_utf8(run.stdout).unwrap();
    assert!(stdout.contains("\n\n<!-- page 12 -->\n\n"), "{stdout}");
    assert!(stdout.contains("PT: First paragraph."), "{stdout}");
    assert!(!stdout.contains("registry"), "a report line leaked to stdout: {stdout}");
    assert!(!out.join("book_pt-br.md").exists(), "the file was written as well");
    // The registry is still kept, so the run is resumable.
    assert!(out.join("book.pipeline.jsonl").is_file());
}

#[test]
fn a_file_and_a_pipe_split_and_key_the_blocks_the_same_way() {
    let mock = start_mock();
    let (config, out) = workspace("same", &mock);
    let file = out.parent().unwrap().join("book.md");
    std::fs::write(&file, DOC).unwrap();

    let from_file = translate(&config, b"", &[file.to_str().unwrap()]);
    assert_eq!(from_file.status.code(), Some(0), "{}", String::from_utf8_lossy(&from_file.stderr));
    let calls = mock.calls.load(Ordering::SeqCst);

    // The registry the file run wrote answers the pipe run: same stem, same keys.
    let piped = translate(&config, DOC.as_bytes(), &["-", "--name", "book"]);
    assert_eq!(piped.status.code(), Some(0));
    assert_eq!(mock.calls.load(Ordering::SeqCst), calls, "the pipe did not reuse the file's registry");
}

#[test]
fn input_errors_are_exit_2_with_one_line_on_stderr() {
    let mock = start_mock();
    let (config, out) = workspace("errors", &mock);
    let cases: Vec<(&[u8], Vec<&str>, &str)> = vec![
        (DOC.as_bytes(), vec!["-"], "--name"),
        (b"", vec!["-", "--name", "book"], "empty"),
        (b"  \n\n", vec!["-", "--name", "book"], "empty"),
        (&[0xff, 0xfe, 0xfd], vec!["-", "--name", "book"], "UTF-8"),
        (DOC.as_bytes(), vec!["-", "--name", "a/b"], "separator"),
        (DOC.as_bytes(), vec!["-", "--name", ".x"], "dot"),
        (DOC.as_bytes(), vec!["-", "--name", ""], "empty"),
    ];
    for (input, args, needle) in cases {
        let run = translate(&config, input, &args);
        assert_eq!(run.status.code(), Some(2), "{args:?}");
        assert!(run.stdout.is_empty(), "{args:?}: stdout must stay empty");
        let stderr = String::from_utf8(run.stderr).unwrap();
        assert_eq!(stderr.trim_end().lines().count(), 1, "{args:?}: {stderr}");
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
    }
    // An option where a value should be is a missing value, and a bad number is not zero.
    for args in [
        vec!["-", "--name", "--force"],
        vec!["-", "--name"],
        vec!["-", "--name", "book", "--target", "--force"],
        vec!["-", "--name", "book", "--limit", "1O"],
        vec!["-", "--name", "book", "--from", "--force"],
    ] {
        let run = translate(&config, DOC.as_bytes(), &args);
        // `translate` appends `--config` and `--quiet`, so a trailing flag is followed by one.
        assert_eq!(run.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8(run.stderr).unwrap();
        assert_eq!(stderr.trim_end().lines().count(), 1, "{args:?}: {stderr}");
        assert!(stderr.contains("needs a"), "{args:?}: {stderr}");
    }
    // --name with a file is refused too, and nothing was written for any of them.
    let file = out.parent().unwrap().join("x.md");
    std::fs::write(&file, DOC).unwrap();
    let run = translate(&config, b"", &[file.to_str().unwrap(), "--name", "y"]);
    assert_eq!(run.status.code(), Some(2));
    assert!(!out.exists(), "something was written");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
}
