//! End-to-end smoke tests: drive the real binary against the real C compiler.
//!
//! The unit tests are all pure functions, so this file is the only place the
//! toolchain detection, GNU flag dialect, crash isolation and value printing
//! actually get exercised. In CI it runs on Linux (gcc/clang), macOS (clang)
//! and Windows (WinLibs GCC), which is precisely the coverage a dev machine
//! cannot provide.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tungstenite::{
    Message as WebSocketMessage, client::IntoClientRequest, connect, stream::MaybeTlsStream,
};

struct ChildGuard(Child);

fn test_compiler() -> std::path::PathBuf {
    if let Some(cc) = std::env::var_os("CC").filter(|c| !c.is_empty())
        && let Ok(path) = which::which(&cc)
    {
        return path;
    }
    for name in ["ftlc", "clang", "gcc"] {
        if let Ok(path) = which::which(name) {
            return path;
        }
    }
    panic!("no supported test compiler (ftlc, clang, gcc) found on PATH");
}

#[cfg(unix)]
fn is_ftlc_binary(path: &std::path::Path) -> bool {
    Command::new(path)
        .arg("--version")
        .output()
        .ok()
        .is_some_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("ftlc")
        })
}

#[cfg(unix)]
fn test_non_ftlc_compiler() -> std::path::PathBuf {
    if let Some(cc) = std::env::var_os("CC").filter(|c| !c.is_empty())
        && let Ok(path) = which::which(&cc)
        && !is_ftlc_binary(&path)
    {
        return path;
    }
    for name in ["clang", "gcc"] {
        if let Ok(path) = which::which(name) {
            return path;
        }
    }
    panic!("no non-FTLC test compiler (clang, gcc) found on PATH");
}

#[cfg(any(unix, windows))]
fn clang_repl_available() -> bool {
    match std::env::var("C_SHELL_TEST_REQUIRE_CLANG_REPL")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("0" | "false" | "none" | "skip") => false,
        Some(v) if !v.is_empty() => {
            assert!(
                which::which("clang-repl").is_ok(),
                "C_SHELL_TEST_REQUIRE_CLANG_REPL={v} is set, but clang-repl is not on PATH"
            );
            true
        }
        _ => which::which("clang-repl").is_ok(),
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
struct WebTerminal {
    _server: ChildGuard,
    _stdout: BufReader<std::process::ChildStdout>,
    socket: tungstenite::WebSocket<MaybeTlsStream<TcpStream>>,
    transcript: Vec<u8>,
    cursor_reports: usize,
}

#[cfg(unix)]
impl WebTerminal {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .args(["--web", "--no-open", "--lang", "en", "--no-color"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let url = line
            .split_whitespace()
            .find(|word| word.starts_with("http://127.0.0.1:"))
            .expect("browser terminal URL");
        let origin = url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        let mut request = format!("{}ws", url.replacen("http://", "ws://", 1))
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Origin", format!("http://{origin}").parse().unwrap());
        let (mut socket, _) = connect(request).unwrap();
        if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
        }
        Self {
            _server: ChildGuard(child),
            _stdout: stdout,
            socket,
            transcript: Vec::new(),
            cursor_reports: 0,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.socket
            .send(WebSocketMessage::Binary(bytes.to_vec().into()))
            .unwrap();
    }

    fn until(&mut self, from: usize, needle: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        while !String::from_utf8_lossy(&self.transcript[from..])
            .replace("\r\n", "\n")
            .contains(needle)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "missing {needle:?}: {}",
                String::from_utf8_lossy(&self.transcript)
            );
            match self.socket.read().unwrap_or_else(|error| {
                panic!(
                    "{error}; missing {needle:?}: {}",
                    String::from_utf8_lossy(&self.transcript)
                )
            }) {
                WebSocketMessage::Binary(bytes) => self.transcript.extend(bytes),
                WebSocketMessage::Text(text) => self.transcript.extend(text.as_bytes()),
                WebSocketMessage::Ping(bytes) => {
                    self.socket.send(WebSocketMessage::Pong(bytes)).unwrap()
                }
                WebSocketMessage::Close(_) => panic!(
                    "terminal closed before {needle:?}: {}",
                    String::from_utf8_lossy(&self.transcript)
                ),
                _ => {}
            }
            let queries = self
                .transcript
                .windows(4)
                .filter(|bytes| *bytes == b"\x1b[6n")
                .count();
            while self.cursor_reports < queries {
                self.send(b"\x1b[1;1R");
                self.cursor_reports += 1;
            }
        }
    }

    fn after(&self, from: usize, text: &str) -> usize {
        let crlf = text.replace('\n', "\r\n");
        [text.as_bytes(), crlf.as_bytes()]
            .into_iter()
            .filter_map(|needle| {
                self.transcript[from..]
                    .windows(needle.len())
                    .rposition(|bytes| bytes == needle)
                    .map(|index| from + index + needle.len())
            })
            .max()
            .expect("observed terminal text")
    }

    fn until_painted(&mut self, from: usize, text: &str) {
        self.until(from, text);
        let text_end = self.after(from, text);
        // Reedline finishes a repaint by restoring cursor visibility. Wait
        // for the complete paint before typing; merely seeing the prompt can
        // leave input queued while the previous read_line is still exiting.
        // Cursor-position queries (ESC[6n) are Unix-only and are not a barrier
        // on Windows, where crossterm queries the console API directly.
        self.until(text_end, "\x1b[?25h");
    }

    fn prompt(&mut self, from: usize, number: usize) {
        self.until_painted(from, &format!("In [{number}]:"));
    }

    fn evaluate(&mut self, code: &str, expected: &str) -> usize {
        let start = self.transcript.len();
        self.send(format!("{code}\r").as_bytes());
        self.until(start, expected);
        self.after(start, expected)
    }
}

#[cfg(unix)]
impl Drop for WebTerminal {
    fn drop(&mut self) {
        let _ = self.socket.send(WebSocketMessage::Binary(vec![3].into()));
        std::thread::sleep(Duration::from_millis(50));
        let _ = self.socket.close(None);
    }
}

#[cfg(unix)]
#[test]
fn interactive_terminal_recovers_from_interrupts_in_edit_compile_run_and_input() {
    let dir = tempfile::tempdir().unwrap();
    let wrapper = dir.path().join(if cfg!(windows) {
        "cc.cmd"
    } else {
        "cc-interrupt"
    });
    let trigger = dir.path().join("slow");
    let ready = dir.path().join("ready");
    let survived = dir.path().join("survived");
    if cfg!(windows) {
        std::fs::write(&wrapper, "@echo off\r\nif exist \"%C_SHELL_SLOW_TRIGGER%\" (\r\n echo ready>\"%C_SHELL_SLOW_READY%\"\r\n powershell.exe -NoProfile -NonInteractive -Command \"Start-Sleep -Seconds 2; Set-Content -LiteralPath $env:C_SHELL_SLOW_SURVIVED -Value leaked; Start-Sleep -Seconds 30\"\r\n)\r\n\"%C_SHELL_TEST_CC%\" %*\r\n").unwrap();
    } else {
        std::fs::write(&wrapper, "#!/bin/sh\nif [ -f \"$C_SHELL_SLOW_TRIGGER\" ]; then\n printf ready > \"$C_SHELL_SLOW_READY\"\n sleep 2\n printf leaked > \"$C_SHELL_SLOW_SURVIVED\"\n sleep 30\nfi\nexec \"$C_SHELL_TEST_CC\" \"$@\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let compiler = test_compiler();
    let make_command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
        command
            .arg("--cc")
            .arg(&wrapper)
            .env("C_SHELL_TEST_CC", &compiler)
            .env("C_SHELL_SLOW_TRIGGER", &trigger)
            .env("C_SHELL_SLOW_READY", &ready)
            .env("C_SHELL_SLOW_SURVIVED", &survived);
        command
    };
    // Distinguish a broken wrapper from a PTY environment problem without
    // waiting for a missing first prompt and a WebSocket read timeout.
    let preflight = make_command()
        .args(["--lang", "en", "-e", "1 + 1"])
        .output()
        .expect("run compiler wrapper preflight");
    assert!(
        preflight.status.success(),
        "compiler wrapper preflight failed:\n{}\n{}",
        String::from_utf8_lossy(&preflight.stdout),
        String::from_utf8_lossy(&preflight.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&preflight.stdout), "2\n");
    let mut terminal = WebTerminal::start(&mut make_command());
    terminal.prompt(0, 1);
    let editing = terminal.transcript.len();
    terminal.send(b"int discarded = 1");
    terminal.until_painted(editing, "int discarded = 1");
    let cancelled = terminal.transcript.len();
    terminal.send(b"\x03");
    terminal.prompt(cancelled, 1);
    let start = terminal.evaluate("1 + 1", "Out[1]: 2");
    terminal.prompt(start, 2);

    std::fs::write(&trigger, "slow").unwrap();
    terminal.send(b"2 + 2\r");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "compiler wrapper never started"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::remove_file(&trigger).unwrap();
    let start = terminal.transcript.len();
    terminal.send(b"\x03");
    terminal.until(start, "interrupted");
    terminal.prompt(start, 3);
    let start = terminal.evaluate("3 + 3", "Out[3]: 6");
    terminal.prompt(start, 4);

    terminal.evaluate(
        "{ puts(\"loop-ready\"); fflush(stdout); for (;;) {} }",
        "loop-ready\n",
    );
    let start = terminal.transcript.len();
    terminal.send(b"\x03");
    terminal.prompt(start, 5);
    let start = terminal.evaluate("40 + 2", "Out[5]: 42");
    terminal.prompt(start, 6);

    terminal.evaluate(
        "{ int value; fputs(\"input-ready\\n\", stderr); fflush(stderr); scanf(\"%d\", &value); }",
        "input-ready\n",
    );
    let start = terminal.transcript.len();
    terminal.send(b"\x03");
    terminal.prompt(start, 7);
    let start = terminal.evaluate("6 * 7", "Out[7]: 42");
    terminal.prompt(start, 8);
    let start = terminal.transcript.len();
    terminal.send(b"char text[16];\r");
    terminal.prompt(start, 9);
    let start = terminal.evaluate(
        "fputs(\"line-ready\\n\", stderr); fflush(stderr); fgets(text, sizeof text, stdin);",
        "line-ready\n",
    );
    terminal.send(b"hello\r");
    terminal.prompt(start, 10);
    let start = terminal.evaluate("text", "Out[10]: \"hello\\n\"");
    terminal.prompt(start, 11);
    // WinLibs GCC ships no ASan/UBSan runtime, so the checked-input portion
    // only runs where %check can actually select a backend.
    let checks_available =
        !runtime_check_unavailable(&runtime_check_output("en", &["%check 1 + 1"]));
    if checks_available {
        let start = terminal.evaluate(
            "%check fprintf(stderr, \"runtime error: demo\\n\");",
            "runtime error: demo\n",
        );
        terminal.prompt(start, 11);
        let start = terminal.transcript.len();
        let output_end = terminal.evaluate(
            "%check fprintf(stderr, \"example.c:1:2: runtime error: demo\\n\");",
            "example.c:1:2: runtime error: demo\n",
        );
        assert!(!String::from_utf8_lossy(&terminal.transcript[start..]).contains("Runtime check:"));
        terminal.prompt(output_end, 11);
        let start = terminal.transcript.len();
        terminal.evaluate(
            "%check { int n = 0; fprintf(stderr, \"example.c:1:2: runtime error: demo\\n\"); puts(\"checked-input-ready\"); fflush(stdout); scanf(\"%d\", &n); printf(\"read=%d\\n\", n); }",
            "checked-input-ready\n",
        );
        terminal.send(b"42\r");
        terminal.until(start, "read=42\n");
        terminal.until(start, "example.c:1:2: runtime error: demo\n");
        let output_end = terminal.after(start, "example.c:1:2: runtime error: demo\n");
        terminal.prompt(output_end, 11);
        let current = String::from_utf8_lossy(&terminal.transcript[start..]).replace("\r\n", "\n");
        assert_eq!(
            current
                .matches("example.c:1:2: runtime error: demo\n")
                .count(),
            1,
            "{current}"
        );
        assert!(!current.contains("Runtime check:"), "{current}");
    }
    std::thread::sleep(Duration::from_millis(2100));
    assert!(
        !survived.exists(),
        "interrupted compiler descendants kept running"
    );
}

#[cfg(unix)]
#[test]
fn expression_strategy_cache_saves_compilations_and_invalidates_on_context_changes() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let wrapper = dir.path().join("cc-plans");
    let log = dir.path().join("compiles");
    std::fs::write(&wrapper, "#!/bin/sh\nfor arg in \"$@\"; do\n case \"$arg\" in */input.c) printf 'compile\\n' >> \"$C_SHELL_PLAN_LOG\" ;; esac\ndone\nexec \"$C_SHELL_PLAN_CC\" \"$@\"\n").unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
    command
        .arg("--cc")
        .arg(&wrapper)
        .args(["--lang", "en"])
        .env("C_SHELL_PLAN_LOG", &log)
        .env("C_SHELL_PLAN_CC", test_compiler());
    for input in [
        "int matrix[2][2] = {{1,2},{3,4}};",
        "matrix",
        "matrix",
        "int matrix[3] = {7,8,9};",
        "matrix",
        "matrix",
        "%std c17",
        "matrix",
    ] {
        command.args(["-e", input]);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows = stdout
        .lines()
        .filter(|line| line.starts_with('{'))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 5, "{stdout}");
    assert_eq!(rows[0], rows[1]);
    assert_eq!(rows[2], rows[3]);
    assert_eq!(rows[3], rows[4]);
    assert_ne!(
        rows[0], rows[2],
        "a stale array-dimension plan survived shadowing"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().lines().count(),
        12,
        "expected cold/warm matrix queries 3/1, shadowing 2 compiles, new array queries 2/1, and standard-change query 2"
    );
}

/// Feed `lines` to c-shell on stdin, return everything it printed to stdout.
fn run(lines: &[&str]) -> String {
    run_with_timeout(15, lines)
}

fn run_with_timeout(secs: u32, lines: &[&str]) -> String {
    run_with_language_and_timeout("en", secs, lines)
}

fn run_with_language(language: &str, lines: &[&str]) -> String {
    run_with_language_and_timeout(language, 15, lines)
}

fn run_with_language_and_timeout(language: &str, secs: u32, lines: &[&str]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .arg("--no-color")
        .args(["--lang", language])
        .arg("--timeout")
        .arg(secs.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start c-shell");

    let mut stdin = child.stdin.take().expect("stdin piped");
    for l in lines {
        writeln!(stdin, "{l}").expect("write to c-shell stdin");
    }
    drop(stdin); // EOF ends the REPL loop

    let out = child.wait_with_output().expect("wait for c-shell");
    assert!(
        out.status.success(),
        "c-shell exited abnormally: {:?}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn run_evals_with_stdin(codes: &[&str], input: &str) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
    command.args(["--no-color", "--lang", "en"]);
    for code in codes {
        command.args(["-e", code]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start c-shell -e with program stdin");
    child
        .stdin
        .take()
        .expect("program stdin")
        .write_all(input.as_bytes())
        .expect("write program stdin");
    child.wait_with_output().expect("wait for c-shell -e")
}

#[test]
fn web_mode_serves_a_local_pty_repl_behind_a_random_path() {
    let child = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--web", "--no-open", "--lang", "en", "--no-color"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start c-shell --web");
    let mut child = ChildGuard(child);
    let stdout = child.0.stdout.take().expect("web server stdout");
    let mut stdout = BufReader::new(stdout);
    let mut first_line = String::new();
    stdout
        .read_line(&mut first_line)
        .expect("read browser terminal URL");
    let url = first_line
        .split_whitespace()
        .find(|word| word.starts_with("http://127.0.0.1:"))
        .unwrap_or_else(|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let mut status = child.0.try_wait().expect("web server status");
            while status.is_none() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                status = child.0.try_wait().expect("web server status");
            }
            let mut errors = String::new();
            if status.is_some() && let Some(mut stderr) = child.0.stderr.take() {
                let _ = stderr.read_to_string(&mut errors);
            }
            panic!("missing local browser terminal URL: {first_line:?}; status: {status:?}; stderr: {errors}");
        })
        .to_string();
    assert!(
        url.ends_with('/')
            && url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .is_some_and(|token| {
                    token.len() == 32
                        && token
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                }),
        "URL did not contain a random 128-bit path: {url}"
    );

    let origin = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .map(|(authority, _)| format!("http://{authority}"))
        .expect("URL authority");
    let (authority, token_path) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .expect("HTTP URL parts");
    let mut http = TcpStream::connect(authority).expect("connect browser page");
    http.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set HTTP timeout");
    write!(
        http,
        "GET /{token_path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .expect("request browser page");
    let mut page = String::new();
    http.read_to_string(&mut page).expect("read browser page");
    assert!(
        page.starts_with("HTTP/1.1 200 OK\r\n")
            && page.contains("content-security-policy:")
            && page.contains("<link rel=\"icon\" type=\"image/svg+xml\" href=\"favicon.svg\">")
            && page.contains("<script defer src=\"xterm.js\"></script>")
            && page.contains("<main id=\"terminal\""),
        "random-path page was incomplete:\n{page}"
    );

    let mut favicon_http = TcpStream::connect(authority).expect("connect browser favicon");
    favicon_http
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set favicon HTTP timeout");
    write!(
        favicon_http,
        "GET /{token_path}favicon.svg HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .expect("request browser favicon");
    let mut favicon = String::new();
    favicon_http
        .read_to_string(&mut favicon)
        .expect("read browser favicon");
    assert!(
        favicon.starts_with("HTTP/1.1 200 OK\r\n")
            && favicon.contains("content-type: image/svg+xml; charset=utf-8\r\n")
            && favicon.contains("x-content-type-options: nosniff\r\n")
            && favicon.contains("<svg ")
            && favicon.contains("</svg>"),
        "favicon response was incomplete:\n{favicon}"
    );

    let websocket_url = format!("{}ws", url.replacen("http://", "ws://", 1));

    let mut forbidden = websocket_url
        .clone()
        .into_client_request()
        .expect("invalid-origin request");
    forbidden
        .headers_mut()
        .insert("Origin", "http://example.invalid".parse().unwrap());
    let error = connect(forbidden).expect_err("foreign WebSocket origin was accepted");
    assert!(
        matches!(
            error,
            tungstenite::Error::Http(ref response)
                if response.status() == tungstenite::http::StatusCode::FORBIDDEN
        ),
        "unexpected invalid-origin result: {error}"
    );

    let mut request = websocket_url
        .into_client_request()
        .expect("local WebSocket request");
    request
        .headers_mut()
        .insert("Origin", origin.parse().unwrap());
    let (mut socket, response) = connect(request).expect("connect local browser terminal");
    assert_eq!(
        response.status(),
        tungstenite::http::StatusCode::SWITCHING_PROTOCOLS
    );
    if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set WebSocket timeout");
    }
    socket
        .send(WebSocketMessage::Text("resize:100:30".into()))
        .expect("resize browser terminal");

    let mut transcript = Vec::new();
    let mut cursor_reports = 0;
    let mut sent_expression = false;
    while !String::from_utf8_lossy(&transcript).contains("Out[1]: 2") {
        let message = socket.read().unwrap_or_else(|error| {
            panic!(
                "read browser terminal output: {error}\ntranscript:\n{}",
                String::from_utf8_lossy(&transcript)
            )
        });
        match message {
            WebSocketMessage::Binary(bytes) => transcript.extend_from_slice(&bytes),
            WebSocketMessage::Text(text) => transcript.extend_from_slice(text.as_bytes()),
            WebSocketMessage::Close(_) => panic!(
                "browser terminal closed early:\n{}",
                String::from_utf8_lossy(&transcript)
            ),
            WebSocketMessage::Ping(bytes) => {
                socket
                    .send(WebSocketMessage::Pong(bytes))
                    .expect("reply to WebSocket ping");
            }
            WebSocketMessage::Pong(_) | WebSocketMessage::Frame(_) => {}
        }
        let cursor_queries = transcript
            .windows(b"\x1b[6n".len())
            .filter(|window| *window == b"\x1b[6n")
            .count();
        while cursor_reports < cursor_queries {
            // Reedline asks the terminal for its cursor position. xterm.js
            // answers this automatically; this raw WebSocket test client must
            // provide the minimum terminal response itself.
            socket
                .send(WebSocketMessage::Binary(b"\x1b[1;1R".to_vec().into()))
                .expect("answer cursor-position query");
            cursor_reports += 1;
        }
        if !sent_expression && String::from_utf8_lossy(&transcript).contains("In [1]:") {
            socket
                .send(WebSocketMessage::Binary(b"1 + 1\r".to_vec().into()))
                .expect("send C expression");
            sent_expression = true;
        }
    }
    assert!(
        String::from_utf8_lossy(&transcript)
            .contains(&format!("c-shell {}", env!("CARGO_PKG_VERSION"))),
        "PTY did not run the regular interactive REPL:\n{}",
        String::from_utf8_lossy(&transcript)
    );
    assert!(
        !String::from_utf8_lossy(&transcript).contains("c-shell --web"),
        "browser PTY repeated the terminal-only web hint:\n{}",
        String::from_utf8_lossy(&transcript)
    );
    let _ = socket.close(None);
}

#[test]
fn web_notebook_supports_file_tree_execution_checkpoints_and_export() {
    let workspace = tempfile::tempdir().expect("notebook workspace tempdir");
    let child = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .current_dir(workspace.path())
        .args(["--web", "--no-open", "--lang", "en", "--no-color"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start c-shell --web in workspace");
    let mut child = ChildGuard(child);
    let stdout = child.0.stdout.take().expect("web server stdout");
    let mut stdout = BufReader::new(stdout);
    let mut first_line = String::new();
    stdout
        .read_line(&mut first_line)
        .expect("read browser workbench URL");
    let url = first_line
        .split_whitespace()
        .find(|word| word.starts_with("http://127.0.0.1:"))
        .expect("missing local browser URL")
        .to_string();
    let (authority, token_path) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .expect("HTTP URL parts");
    let origin = format!("http://{authority}");

    let http_req = |method: &str, path: &str, body: Option<&str>, custom_origin: Option<&str>| {
        let mut stream = TcpStream::connect(authority).expect("connect local web API");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set HTTP read timeout");
        let payload = body.unwrap_or("");
        let origin_hdr = custom_origin
            .map(|o| format!("Origin: {o}\r\n"))
            .unwrap_or_default();
        let content_hdr = if body.is_some() {
            format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            )
        } else {
            String::new()
        };
        write!(
            stream,
            "{method} /{token_path}{path} HTTP/1.1\r\nHost: {authority}\r\n{origin_hdr}{content_hdr}Connection: close\r\n\r\n{payload}"
        )
        .expect("send HTTP request");
        let mut raw = String::new();
        stream.read_to_string(&mut raw).expect("read HTTP response");
        let (head, resp_body) = raw.split_once("\r\n\r\n").expect("HTTP split head/body");
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .expect("HTTP status code");
        (status, head.to_string(), resp_body.to_string())
    };

    // 1. Default page keeps Terminal active and serves CodeMirror 6 + notebook.js,
    //    bottom-left Light/Dark/System theme controls (defaulting to System), and top tooltips.
    let (status, _, page) = http_req("GET", "", None, None);
    assert_eq!(status, 200);
    assert!(page.contains("<script defer src=\"codemirror.js\"></script>"));
    assert!(page.contains("<script defer src=\"notebook.js\"></script>"));
    assert!(page.contains("id=\"tab-terminal\""));
    assert!(page.contains("id=\"tab-notebook\""));
    assert!(page.contains("id=\"bottombar\""));
    assert!(page.contains("id=\"theme-system\""));
    assert!(page.contains("id=\"theme-light\""));
    assert!(page.contains("id=\"theme-dark\""));
    assert!(page.contains("id=\"ui-tooltip\""));

    let (cm_status, cm_head, cm_body) = http_req("GET", "codemirror.js", None, None);
    assert_eq!(cm_status, 200);
    assert!(cm_head.contains("content-type: text/javascript"));
    assert!(cm_body.contains("CShellCM"));

    // 2. Security: reject cross-origin mutating requests and path traversal.
    let (forbid, _, _) = http_req(
        "POST",
        "api/file",
        Some(r#"{"dir":"","kind":"notebook"}"#),
        Some("http://evil.invalid"),
    );
    assert_eq!(forbid, 403);

    let (trav, _, _) = http_req("GET", "api/tree?path=..", None, None);
    assert_eq!(trav, 400);

    // 3. Create a notebook in workspace and list it via the file tree.
    let (created_status, _, created_body) = http_req(
        "POST",
        "api/file",
        Some(r#"{"dir":"","kind":"notebook"}"#),
        Some(&origin),
    );
    assert_eq!(created_status, 201, "{created_body}");
    assert!(
        created_body.contains("\"Untitled.ipynb\""),
        "{created_body}"
    );
    assert!(
        workspace.path().join("Untitled.ipynb").is_file(),
        "notebook was not written to workspace"
    );
    assert!(
        workspace
            .path()
            .join(".ipynb_checkpoints/Untitled-checkpoint.ipynb")
            .is_file(),
        "initial Jupyter checkpoint was not created"
    );

    let (tree_status, _, tree_body) = http_req("GET", "api/tree?path=", None, None);
    assert_eq!(tree_status, 200, "{tree_body}");
    assert!(tree_body.contains("\"Untitled.ipynb\""), "{tree_body}");
    assert!(!tree_body.contains(".ipynb_checkpoints"), "{tree_body}");

    // 4. Execute a multi-statement C cell and a %type magic via the kernel API.
    let (exec_status, _, exec_body) = http_req(
        "POST",
        "api/kernel/execute",
        Some(
            r#"{"id":"Untitled.ipynb","code":"int add(int a, int b) { return a + b; }\nint v = add(19, 23);\nv"}"#,
        ),
        Some(&origin),
    );
    assert_eq!(exec_status, 200, "{exec_body}");
    assert!(exec_body.contains("\"ok\":true"), "{exec_body}");
    assert!(exec_body.contains("\"42\""), "{exec_body}");

    let (magic_status, _, magic_body) = http_req(
        "POST",
        "api/kernel/execute",
        Some(r#"{"id":"Untitled.ipynb","code":"%type v"}"#),
        Some(&origin),
    );
    assert_eq!(magic_status, 200, "{magic_body}");
    assert!(magic_body.contains("int\\n"), "{magic_body}");

    let (src_status, _, src_body) = http_req(
        "POST",
        "api/kernel/execute",
        Some(r#"{"id":"Untitled.ipynb","code":"%src"}"#),
        Some(&origin),
    );
    assert_eq!(src_status, 200, "{src_body}");
    assert!(
        src_body.contains("\"kind\":\"source\"")
            && src_body.contains("\"text/x-csrc\"")
            && src_body.contains("int main(void)"),
        "expected structured highlighted C source output:\n{src_body}"
    );

    // 5. CodeMirror Tab completion endpoint returns session symbols and C keywords.
    let (comp_status, _, comp_body) = http_req(
        "POST",
        "api/kernel/complete",
        Some(r#"{"id":"Untitled.ipynb","line":"pri","pos":3}"#),
        Some(&origin),
    );
    assert_eq!(comp_status, 200, "{comp_body}");
    assert!(comp_body.contains("\"printf\""), "{comp_body}");

    // 6. Jupyter save conflict detection (409), autosave without overwriting
    //    checkpoint, checkpoint revert, and .c / .ipynb export.
    let (load_status, _, load_body) = http_req("GET", "api/file?path=Untitled.ipynb", None, None);
    assert_eq!(load_status, 200, "{load_body}");
    let loaded: serde_json::Value = serde_json::from_str(&load_body).expect("parse loaded");
    let mtime = loaded["mtime_ms"].as_u64().expect("mtime_ms");

    let save_v1 = serde_json::json!({
        "path": "Untitled.ipynb",
        "expected_mtime_ms": mtime,
        "force": false,
        "create_checkpoint": true,
        "notebook": {
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [{
                "id": "c1",
                "cell_type": "code",
                "metadata": {},
                "source": ["int saved_v1 = 10;\n", "saved_v1"],
                "execution_count": 1,
                "outputs": []
            }]
        }
    });
    let (s1, _, s1_body) = http_req("PUT", "api/file", Some(&save_v1.to_string()), Some(&origin));
    assert_eq!(s1, 200, "{s1_body}");
    let s1_json: serde_json::Value = serde_json::from_str(&s1_body).unwrap();
    let mtime1 = s1_json["mtime_ms"].as_u64().unwrap();

    // Autosave writes v2 without touching the checkpoint.
    let save_v2 = serde_json::json!({
        "path": "Untitled.ipynb",
        "expected_mtime_ms": mtime1,
        "force": false,
        "create_checkpoint": false,
        "notebook": {
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [{
                "id": "c1",
                "cell_type": "code",
                "metadata": {},
                "source": ["int autosaved_v2 = 99;"],
                "execution_count": 2,
                "outputs": []
            }]
        }
    });
    let (s2, _, s2_body) = http_req("PUT", "api/file", Some(&save_v2.to_string()), Some(&origin));
    assert_eq!(s2, 200, "{s2_body}");

    // Stale expected_mtime_ms returns 409 Conflict.
    let stale_save = serde_json::json!({
        "path": "Untitled.ipynb",
        "expected_mtime_ms": 1,
        "force": false,
        "create_checkpoint": false,
        "notebook": save_v1["notebook"]
    });
    let (conflict_status, _, conflict_body) = http_req(
        "PUT",
        "api/file",
        Some(&stale_save.to_string()),
        Some(&origin),
    );
    assert_eq!(conflict_status, 409, "{conflict_body}");
    assert!(
        conflict_body.contains("\"conflict\":true"),
        "{conflict_body}"
    );

    // Revert to checkpoint brings back saved_v1 (not autosaved_v2).
    let (rev_status, _, rev_body) = http_req(
        "POST",
        "api/checkpoint/revert",
        Some(r#"{"path":"Untitled.ipynb"}"#),
        Some(&origin),
    );
    assert_eq!(rev_status, 200, "{rev_body}");
    assert!(rev_body.contains("saved_v1"), "{rev_body}");
    assert!(!rev_body.contains("autosaved_v2"), "{rev_body}");

    // Export as standalone .c and .ipynb.
    let (exp_c_status, exp_c_head, exp_c_body) =
        http_req("GET", "api/export?path=Untitled.ipynb&format=c", None, None);
    assert_eq!(exp_c_status, 200, "{exp_c_body}");
    assert!(
        exp_c_head.contains("filename=\"Untitled.c\""),
        "{exp_c_head}"
    );
    assert!(exp_c_body.contains("int main(void)"), "{exp_c_body}");
    assert!(exp_c_body.contains("int saved_v1 = 10;"), "{exp_c_body}");

    // Import a .c file into the workspace as a notebook.
    let (imp_status, _, imp_body) = http_req(
        "POST",
        "api/import",
        Some(r#"{"dir":"","filename":"hello.c","content":"int k = 7;\nk * 6"}"#),
        Some(&origin),
    );
    assert_eq!(imp_status, 201, "{imp_body}");
    assert!(imp_body.contains("\"hello.ipynb\""), "{imp_body}");
    assert!(workspace.path().join("hello.ipynb").is_file());
}

#[test]
fn web_mode_prefers_clang_repl_and_falls_back_with_recommendation() {
    let start_and_query = |extra_args: &[&str],
                           custom_path: Option<&std::ffi::OsStr>,
                           lang: &str,
                           expect_tip: bool| {
        let workspace = tempfile::tempdir().expect("temp workspace");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_c-shell"));
        cmd.current_dir(workspace.path())
            .args(["--web", "--no-open", "--lang", lang, "--no-color"])
            .args(extra_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path_env) = custom_path {
            cmd.env("PATH", path_env);
        }
        let child = cmd.spawn().expect("start c-shell --web");
        let mut child = ChildGuard(child);
        let stdout = child.0.stdout.take().expect("web stdout");
        let mut reader = BufReader::new(stdout);

        let mut line1 = String::new();
        reader.read_line(&mut line1).expect("read URL line");
        let url = line1
            .find("http://127.0.0.1:")
            .map(|start| line1[start..].split_whitespace().next().unwrap_or(""))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| panic!("missing URL line: {line1:?}"))
            .to_string();
        let mut line2 = String::new();
        reader.read_line(&mut line2).expect("read stop hint");
        let mut line3 = String::new();
        if expect_tip {
            reader.read_line(&mut line3).expect("read fallback hint");
        }

        let (authority, token_path) = url
            .strip_prefix("http://")
            .and_then(|rest| rest.split_once('/'))
            .expect("URL parts");
        let origin = format!("http://{authority}");

        let mut stream = TcpStream::connect(authority).expect("connect status");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        write!(
                stream,
                "GET /{token_path}api/kernel/status HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
            )
            .expect("send status request");
        let mut raw = String::new();
        stream.read_to_string(&mut raw).expect("read status");
        let (_, body) = raw.split_once("\r\n\r\n").expect("split status");
        let status: serde_json::Value = serde_json::from_str(body).expect("parse status json");

        // Also execute a trivial C cell to prove the selected toolchain works.
        let payload = r#"{"code":"6 * 7"}"#;
        let mut exec_stream = TcpStream::connect(authority).expect("connect execute");
        exec_stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("exec timeout");
        write!(
                exec_stream,
                "POST /{token_path}api/kernel/execute HTTP/1.1\r\nHost: {authority}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
            .expect("send execute request");
        let mut exec_raw = String::new();
        exec_stream
            .read_to_string(&mut exec_raw)
            .expect("read execute");
        let (_, exec_body) = exec_raw.split_once("\r\n\r\n").expect("split execute");
        let exec: serde_json::Value = serde_json::from_str(exec_body).expect("parse execute json");

        (line3, status, exec)
    };

    // 1. When `clang-repl` is available on PATH, `--web` auto-selects it.
    if clang_repl_available() {
        let (_, status, exec) = start_and_query(&[], None, "en", false);
        assert_eq!(status["resident"], true, "{status}");
        assert!(status["fallback_hint"].is_null(), "{status}");
        assert!(
            status["compiler"]
                .as_str()
                .is_some_and(|c| c.contains("clang-repl")),
            "{status}"
        );
        assert_eq!(exec["ok"], true, "{exec}");
        assert!(exec.to_string().contains("42"), "{exec}");
    }

    // 2. Explicit `--cc <compiler>` keeps replay mode without a fallback hint.
    let cc = test_compiler();
    let cc_str = cc.to_string_lossy().into_owned();
    let (_, explicit_status, explicit_exec) =
        start_and_query(&["--cc", &cc_str], None, "en", false);
    assert_eq!(explicit_status["resident"], false, "{explicit_status}");
    assert!(
        explicit_status["fallback_hint"].is_null(),
        "{explicit_status}"
    );
    assert_eq!(explicit_exec["ok"], true, "{explicit_exec}");
    assert!(explicit_exec.to_string().contains("42"), "{explicit_exec}");

    // 3. When `clang-repl` is absent/unusable on PATH, `--web` falls back to
    //    replay mode while keeping the real toolchain on PATH, and surfaces
    //    the localized recommendation to install `clang-repl`.
    let shadow_bin = tempfile::tempdir().expect("shadow PATH dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let stub = shadow_bin.path().join("clang-repl");
        std::fs::write(&stub, "#!/bin/sh\nexit 1\n").expect("write clang-repl stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700))
            .expect("chmod clang-repl stub");
    }
    #[cfg(windows)]
    {
        let stub = shadow_bin.path().join("clang-repl.exe");
        std::fs::write(&stub, b"not-a-valid-pe").expect("write clang-repl.exe stub");
    }
    let shadowed_path = match std::env::var_os("PATH") {
        Some(existing) => {
            let mut paths = vec![shadow_bin.path().to_path_buf()];
            paths.extend(std::env::split_paths(&existing));
            std::env::join_paths(paths).expect("join shadowed PATH")
        }
        None => std::ffi::OsString::from(shadow_bin.path()),
    };

    for (lang, expected) in [
        ("en", "Install LLVM clang-repl"),
        ("zh", "推荐安装 LLVM clang-repl"),
    ] {
        let (startup_tip, status, exec) =
            start_and_query(&[], Some(shadowed_path.as_os_str()), lang, true);
        assert_eq!(status["resident"], false, "{lang}: {status}");
        assert!(
            startup_tip.contains(expected),
            "{lang}: missing startup tip: {startup_tip:?}"
        );
        assert!(
            status["fallback_hint"]
                .as_str()
                .is_some_and(|s| s.contains(expected)),
            "{lang}: missing status fallback_hint: {status}"
        );
        assert_eq!(exec["ok"], true, "{lang}: {exec}");
        assert!(exec.to_string().contains("42"), "{lang}: {exec}");
    }
}

#[cfg(unix)]
#[test]
fn web_mode_stops_promptly_on_ctrl_c_in_a_tty() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use std::sync::mpsc;

    struct PtyChildGuard(Box<dyn portable_pty::Child + Send + Sync>);
    impl Drop for PtyChildGuard {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let workspace = tempfile::tempdir().expect("temp workspace");
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open PTY");
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_c-shell"));
    cmd.cwd(workspace.path());
    cmd.args(["--web", "--no-open", "--lang", "en", "--no-color"]);
    let child = pair.slave.spawn_command(cmd).expect("spawn web in PTY");
    drop(pair.slave);
    let mut child = PtyChildGuard(child);

    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let mut writer = pair.master.take_writer().expect("pty writer");
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0_u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    // Wait for the listening URL to appear on the PTY.
    let mut output = String::new();
    let url_deadline = std::time::Instant::now() + Duration::from_secs(15);
    let url = loop {
        if let Some(start) = output.find("http://127.0.0.1:") {
            let tail = &output[start..];
            if let Some(end) = tail.find(['\r', '\n', ' ']) {
                let candidate = &tail[..end];
                if candidate.ends_with('/') {
                    break candidate.to_string();
                }
            }
        }
        let remaining = url_deadline
            .checked_duration_since(std::time::Instant::now())
            .unwrap_or_else(|| panic!("timed out waiting for --web URL; output:\n{output}"));
        let chunk = rx
            .recv_timeout(remaining)
            .unwrap_or_else(|_| panic!("PTY closed before --web URL; output:\n{output}"));
        output.push_str(&String::from_utf8_lossy(&chunk));
    };

    let (authority, token_path) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .expect("URL parts");
    let origin = format!("http://{authority}");

    // 1. Execute a Notebook cell so `LiveKernel` / `proc` runs inside the
    //    `--web` process (which previously overwrote SIGINT when stdin is a TTY).
    let payload = r#"{"code":"2 + 3"}"#;
    let mut exec_stream = TcpStream::connect(authority).expect("connect execute");
    exec_stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("exec timeout");
    write!(
        exec_stream,
        "POST /{token_path}api/kernel/execute HTTP/1.1\r\nHost: {authority}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    )
    .expect("send execute request");
    let mut exec_raw = String::new();
    exec_stream
        .read_to_string(&mut exec_raw)
        .expect("read execute response");
    assert!(
        exec_raw.contains("\"ok\":true") && exec_raw.contains("5"),
        "unexpected execute response:\n{exec_raw}"
    );

    // 2. Also keep an active terminal WebSocket open when Ctrl-C arrives.
    let ws_url = format!("{}ws", url.replacen("http://", "ws://", 1));
    let mut ws_req = ws_url.into_client_request().expect("ws request");
    ws_req
        .headers_mut()
        .insert("Origin", origin.parse().unwrap());
    let (_socket, ws_resp) = connect(ws_req).expect("connect ws");
    assert_eq!(
        ws_resp.status(),
        tungstenite::http::StatusCode::SWITCHING_PROTOCOLS
    );

    // 3. Send a real Ctrl-C over the controlling PTY and ensure the server exits.
    writer.write_all(&[0x03]).expect("send Ctrl-C");
    writer.flush().expect("flush Ctrl-C");

    let exit_deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("poll web child") {
            break status;
        }
        assert!(
            std::time::Instant::now() < exit_deadline,
            "`c-shell --web` did not exit after Ctrl-C in a TTY"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        status.success(),
        "`c-shell --web` exited unsuccessfully after Ctrl-C: {status:?}"
    );
}

#[test]
fn scanf_stdin_tape_replays_functions_and_loops_without_reading_again() {
    let output = run_evals_with_stdin(
        &[
            "int read_number(void) { int value; scanf(\"%d\", &value); return value; }",
            "int first = read_number();",
            "int second = 0; for (int k = 0; k < 2; ++k) { second += read_number(); }",
            "first + second",
        ],
        "3\n4\n5\n",
    );
    assert!(
        output.status.success(),
        "stdin tape session failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "12");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("external side-effect"),
        "supported scanf still used the generic replay warning"
    );

    let divergent = run_evals_with_stdin(
        &[
            "int read_once(void) { int value; scanf(\"%d\", &value); return value; }",
            "int kept = read_once();",
            "int read_once(void) { return 99; }",
            "kept",
        ],
        "3\n",
    );
    assert!(!divergent.status.success(), "divergent tape was accepted");
    assert!(
        String::from_utf8_lossy(&divergent.stderr).contains("stdin tape diverged"),
        "missing divergence diagnostic:\n{}",
        String::from_utf8_lossy(&divergent.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&divergent.stdout).trim(),
        "3",
        "rejected replacement corrupted the retained tape/session"
    );
}

#[test]
fn evaluates_expressions_against_session_state() {
    let out = run(&["int x = 41;", "x + 1"]);
    assert!(out.contains("Out[2]: 42"), "unexpected output:\n{out}");
}

#[test]
fn prints_floating_point_and_bool() {
    let out = run(&["3.0 / 2", "1 == 2"]);
    assert!(out.contains("Out[1]: 1.5"), "unexpected output:\n{out}");
    assert!(out.contains("Out[2]: 0"), "unexpected output:\n{out}");
}

#[test]
fn explicit_u8_literals_get_a_safe_utf8_preview_only() {
    // Before C23 a u8 literal has char elements and initially goes through the
    // ordinary string printer. The explicit-source probe must still refine it
    // into validated UTF-8 rather than depending on an address-shaped result.
    // Invalid UTF-8 payload fallback is tested below the C compiler boundary:
    // Clang may reject deliberately malformed u8 literals as source.
    // A universal character name asks every compiler to encode the character;
    // spelling its UTF-8 bytes as \xF0... is not portable before C23.
    let out = run(&[
        r#"u8"\U0001F642""#,
        "unsigned char bytes[] = { 240, 159, 153, 130, 0 };",
        "bytes",
    ]);
    assert!(
        out.contains("Out[1]: u8\"🙂\"\ncode units: {0xf0, 0x9f, 0x99, 0x82, 0x00}"),
        "valid explicit UTF-8 literal was not rendered as text:\n{out}"
    );
    assert!(
        out.contains("Out[3]: {240, 159, 153, 130, 0}"),
        "ordinary unsigned char array must stay numeric:\n{out}"
    );
    assert_eq!(
        out.matches("u8\"🙂\"").count(),
        1,
        "numeric byte array was also treated as explicit UTF-8:\n{out}"
    );
}

#[test]
fn unicode_magics_decode_explicit_code_units_without_changing_session() {
    let out = run(&[
        "int untouched = 0;",
        r#"%utf8 ((++untouched == 1) ? u8"A\u597D\U0001F600" : u8"twice")"#,
        r#"%utf16 u"A\u597D\U0001F600""#,
        r#"%utf32 U"A\u597D\U0001F600""#,
        "%utf8 -n 3 (const unsigned char[]){0x41, 0, 0x42}",
        "%utf16 (const unsigned short[]){0xd800, 0}",
        "%utf32 (const unsigned int[]){0x110000, 0}",
        "%utf8 (const unsigned int[]){0x41, 0}",
        "%utf8 42",
        r#"%utf8 -n 4097 u8"x""#,
        "untouched",
    ]);
    assert!(
        out.contains("text: u8\"A好😀\"")
            && out.contains("code units: {0x41, 0xe5, 0xa5, 0xbd, 0xf0, 0x9f, 0x98, 0x80, 0x00}"),
        "UTF-8 magic failed:\n{out}"
    );
    assert!(
        out.contains("text: u\"A好😀\"") && out.contains("0x0041, 0x597d, 0xd83d, 0xde00, 0x0000"),
        "UTF-16 magic failed:\n{out}"
    );
    assert!(
        out.contains("text: U\"A好😀\"")
            && out.contains("0x00000041, 0x0000597d, 0x0001f600, 0x00000000"),
        "UTF-32 magic failed:\n{out}"
    );
    assert!(
        out.contains("text: u8\"A\\0B\""),
        "-n did not preserve an embedded NUL:\n{out}"
    );
    assert!(
        out.contains("unpaired UTF-16 high surrogate at index 0")
            && out.contains("invalid UTF-32 scalar value at index 0"),
        "invalid Unicode was silently replaced:\n{out}"
    );
    assert!(
        out.contains("expected 1-byte code units")
            && out.contains("%utf8 supports pointers and arrays of integer code-unit types")
            && out.contains("-n is limited to 4096 code units"),
        "Unicode magic error paths were not actionable:\n{out}"
    );
    assert!(
        out.contains("Out[2]: 0"),
        "Unicode magic evaluated more than once, retained its expression, or consumed an input number:\n{out}"
    );
}

#[cfg(not(windows))]
#[test]
fn strict_iso_mode_keeps_the_runtime_timer_available() {
    let out = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--no-color", "--lang", "en", "--std", "c11", "-e", "1"])
        .output()
        .expect("run c-shell in strict C11 mode");
    assert!(
        out.status.success(),
        "strict ISO mode broke generated runtime:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
}

#[test]
fn complete_main_definition_gets_actionable_guidance() {
    let out = run(&[
        "int main(void) { printf(\"hello-main\\n\"); return 0; }",
        "1 + 1",
    ]);
    assert!(
        out.contains("already provides main()")
            && out.contains("enter the statements from its body directly"),
        "missing main guidance:\n{out}"
    );
    assert!(
        !out.contains("warning"),
        "-Wmain-style noise leaked:\n{out}"
    );
    assert!(
        !out.lines().any(|line| line == "hello-main"),
        "user main was unexpectedly executed:\n{out}"
    );
    assert!(
        out.contains("Out[2]: 2"),
        "session did not continue after guidance:\n{out}"
    );
}

#[test]
fn defines_and_calls_functions() {
    let out = run(&["int add(int a, int b) { return a + b; }", "add(3, 4)"]);
    assert!(out.contains("Out[2]: 7"), "unexpected output:\n{out}");
}

#[test]
fn statements_execute_and_mutate_state() {
    let out = run(&["int n = 1;", "n = n * 10;", "n"]);
    assert!(out.contains("Out[3]: 10"), "unexpected output:\n{out}");
}

#[test]
fn file_scope_redefinition_replaces_in_place_portably() {
    let out = run(&[
        "int f(int n) { return n * 2; }",
        "f(3)",
        "int f(int n) { return n * 3; }",
        "f(3)",
    ]);
    assert!(
        out.contains("Out[2]: 6"),
        "old function result missing:\n{out}"
    );
    assert!(
        out.contains("replaced previous file-scope definition"),
        "replacement was not reported:\n{out}"
    );
    assert!(out.contains("Out[4]: 9"), "new function not used:\n{out}");
    assert!(
        !out.contains("kept inside main"),
        "function was silently demoted:\n{out}"
    );
}

#[test]
fn tag_redefinition_replaces_the_old_type_when_retained_session_still_compiles() {
    let out = run(&[
        "struct Box { int old_value; };",
        "struct Box box = { 3 };",
        "struct Box { int new_value; };",
        "box.new_value",
    ]);
    assert!(
        out.contains("replaced previous file-scope definition"),
        "tag definition was not replaced:\n{out}"
    );
    assert!(
        out.contains("Out[4]: 3"),
        "retained declaration did not use the new type:\n{out}"
    );
}

#[test]
fn file_scope_replacement_and_functions_never_demote() {
    let out = run(&[
        "int g(int n) { return n * 2; }",
        "int g(int n) { return n * 3; }",
        "g(3)",
        "int local = 7;",
        "int illegal(void) { return local; }",
        "local",
    ]);
    assert!(
        out.contains("Out[3]: 9"),
        "replacement did not update the function:\n{out}"
    );
    assert!(
        out.contains("error") && out.contains("local"),
        "file-scope failure was hidden by nested-function demotion:\n{out}"
    );
    assert!(
        out.contains("Out[6]: 7"),
        "session did not survive the rejected function:\n{out}"
    );
}

#[test]
fn compound_literal_initializer_stays_at_block_scope() {
    let out = run(&[
        "typedef struct { int x, y; } Point;",
        "(int){ 7 }",
        "Point p = (Point){ 1, 2 };",
        "p.x + p.y",
    ]);
    assert_eq!(
        out.matches("added at file scope").count(),
        1,
        "compound literal declaration was mistaken for a function:\n{out}"
    );
    assert!(
        out.contains("Out[2]: 7"),
        "scalar compound literal stopped being an expression:\n{out}"
    );
    assert!(out.contains("Out[4]: 3"), "unexpected result:\n{out}");
}

#[test]
fn struct_printing_never_implicitly_dereferences_pointer_members() {
    let out = run(&[
        "struct Person { char *name; int age; int scores[3]; struct Person *next; };",
        "struct Person p = { (char *)(uintptr_t)0x1234, 30, { 0, 7, 0 }, NULL };",
        "p",
        "p.name = \"Alice\";",
        "p.name",
        "struct Person *person_ptr = &p;",
        "person_ptr",
        "*person_ptr",
        "struct Pair { int x, y; };",
        "struct Pair pair = { 1, 2 };",
        "pair",
        "1 + 1",
    ]);
    assert!(
        out.contains(".name = (void *)") && out.contains("1234"),
        "pointer member was not rendered as an address:\n{out}"
    );
    assert!(
        out.contains("Out[5]: \"Alice\""),
        "an explicit char-pointer member did not use string formatting:\n{out}"
    );
    assert_eq!(
        out.matches(".age = 30").count(),
        2,
        "a struct value and explicit *ptr should both expand:\n{out}"
    );
    assert!(
        out.contains(".scores = {0, 7, 0}"),
        "array member missing:\n{out}"
    );
    assert!(out.contains(".next = NULL"), "NULL member missing:\n{out}");
    assert!(
        out.contains("<struct Pair raw bytes:"),
        "unsupported multi-declarator did not fall back safely:\n{out}"
    );
    assert!(
        out.contains("Out[12]: 2"),
        "printing the invalid pointer dereferenced or crashed:\n{out}"
    );
}

#[test]
fn survives_compile_errors() {
    let out = run(&["int x = ;", "1 + 1"]);
    assert!(out.contains("error"), "no diagnostic shown:\n{out}");
    assert!(out.contains("Out[2]: 2"), "session did not survive:\n{out}");
}

#[test]
fn diagnostics_hide_generated_wrappers_and_marker_tokens() {
    let out = run(&["int number = 1;", "numbr + 1", "1 + 1"]);
    assert!(out.contains("numbr"), "real diagnostic missing:\n{out}");
    assert!(
        !out.contains("CS_PRINT") && !out.contains("CS_MARK"),
        "generated source leaked:\n{out}"
    );
    assert!(
        !out.contains("'do'") && !out.contains("‘do’") && !out.contains("`do'"),
        "generated marker expansion leaked:\n{out}"
    );
    assert!(
        !out.contains("expected ';'") && !out.contains("expected ‘;’"),
        "synthetic statement-fallback diagnostic leaked:\n{out}"
    );
    assert!(
        out.contains("Out[3]: 2"),
        "session did not survive cleaned diagnostic:\n{out}"
    );

    let incomplete = run(&["1 +", "1 + 1"]);
    assert!(
        incomplete.contains("expected expression at end of input"),
        "incomplete expression lost its diagnostic:\n{incomplete}"
    );
    assert!(
        !incomplete.contains("before ‘)’") && !incomplete.contains("before ')'"),
        "closing expression wrapper leaked:\n{incomplete}"
    );
}

#[test]
fn survives_a_crashing_input() {
    // The null write must crash on every platform, be reported, and be kept
    // out of the session so the next input still works.
    let out = run(&["int x = 7;", "char *p = 0; *p = 1;", "x"]);
    assert!(out.contains("Out[3]: 7"), "session did not survive:\n{out}");
}

#[test]
fn defining_things_without_using_them_warns_nothing() {
    // At a REPL everything is unused the moment it is defined; the -Wunused
    // family must stay suppressed or every function definition and every
    // deliberate `expr;` drowns the prompt in noise.
    let out = run(&[
        "int foo(int x) { return x; }",
        "int unused_yet = 1;",
        "unused_yet + 1;",
    ]);
    assert!(
        !out.contains("warning"),
        "unused-style warning leaked:\n{out}"
    );
}

#[test]
fn real_warnings_still_show() {
    // Suppressing REPL noise must not take genuine diagnostics with it, even
    // after several earlier session statements emitted the same warning kind
    // (FTLC caps shown warnings per kind unless --all-warnings is passed).
    let out = run(&[
        "int neg = -1;",
        "unsigned pos = 0;",
        "neg > pos;",
        "neg < pos;",
        "neg >= pos;",
        "neg <= pos;",
        "neg == pos",
    ]);
    assert!(
        out.contains("warning"),
        "sign-compare warning disappeared:\n{out}"
    );
    assert!(
        out.contains("Out[7]: 0"),
        "final expression value missing:\n{out}"
    );
}

#[test]
fn disguised_calls_commit_their_side_effects() {
    // P0 regression: `f/**/()` evaluated correctly but was misjudged as a
    // pure expression and never committed, silently losing session state.
    // The counter lives inside f to keep the scenario portable: a
    // file-scope function cannot see main's locals, and c-shell deliberately
    // never demotes function-shaped input into GCC's nested-function mode.
    let out = run(&[
        "int f(void) { static int n; return ++n; }",
        "int (*fp)(void) = f;",
        "f/**/()",
        "f /* comment */ ()",
        "(f)()",
        "(*fp)()",
        "f()",
    ]);
    assert!(out.contains("Out[3]: 1"), "first call:\n{out}");
    // The last call sees all four disguised calls replayed before it.
    assert!(
        out.contains("Out[7]: 5"),
        "a disguised call was dropped:\n{out}"
    );
}

#[test]
fn eval_flag_prints_bare_value_and_exits_clean() {
    let out = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--lang", "en", "-e", "1 + 1"])
        .output()
        .expect("run c-shell -e");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2");
}

#[test]
fn eval_flag_failure_sets_exit_code_and_uses_stderr() {
    let out = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--lang", "en", "-e", "no_such_variable"])
        .output()
        .expect("run c-shell -e");
    assert!(!out.status.success(), "failure must be visible to scripts");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("error"),
        "diagnostic missing from stderr"
    );
}

#[test]
fn redirected_file_input_accumulates_multi_line_definitions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("t.csh");
    std::fs::write(
        &path,
        "// a comment-only line is skipped
int mul(int a, int b)
{
    return a * b;
}
mul(6, 7)
",
    )
    .expect("write redirected input");
    let out = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--lang", "en"])
        .stdin(std::fs::File::open(&path).expect("open redirected input"))
        .output()
        .expect("run c-shell with redirected input");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Out[2]: 42"),
        "unexpected output:\n{stdout}"
    );
}

#[test]
fn removed_script_and_quiet_options_are_not_advertised_or_accepted() {
    for language in ["en", "zh"] {
        let help = Command::new(env!("CARGO_BIN_EXE_c-shell"))
            .args(["--lang", language, "--help"])
            .output()
            .unwrap();
        assert!(help.status.success());
        let help = String::from_utf8_lossy(&help.stdout);
        for option in ["--script", "--quiet", "-q,"] {
            assert!(!help.contains(option), "removed option in help: {help}");
        }
        for option in ["--script", "--quiet", "-q"] {
            let output = Command::new(env!("CARGO_BIN_EXE_c-shell"))
                .args(["--lang", language, option])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{option} was not rejected");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(option), "{stderr}");
            assert!(
                stderr.contains(if language == "zh" {
                    "无法识别参数"
                } else {
                    "unexpected argument"
                }),
                "{stderr}"
            );
        }
    }
}

#[test]
fn piped_stdin_keeps_else_with_preceding_if() {
    let out = run(&[
        "int x = 0;",
        "if (x) {",
        "    puts(\"wrong\");",
        "}",
        "else {",
        "    puts(\"else-ok\");",
        "}",
        "1 + 1",
    ]);
    assert!(out.contains("else-ok"), "else was detached from if:\n{out}");
    assert!(
        out.contains("Out[3]: 2"),
        "unexpected input numbering:\n{out}"
    );
}

#[test]
fn piped_stdin_accumulates_conditional_preprocessor_group() {
    let out = run(&[
        "#if 1",
        "#define CS_TEST_ANSWER 42",
        "#else",
        "#define CS_TEST_ANSWER 0",
        "#endif",
        "CS_TEST_ANSWER",
    ]);
    assert!(out.contains("Out[2]: 42"), "unexpected output:\n{out}");
}

#[test]
fn piped_stdin_accumulates_control_body_and_do_while() {
    let out = run(&[
        "int n = 0;",
        "if (1)",
        "    n++;",
        "do {",
        "    n++;",
        "} while (0);",
        "n",
    ]);
    assert!(out.contains("Out[4]: 2"), "unexpected output:\n{out}");
}

#[test]
fn piped_stdin_accumulates_multi_line_definitions() {
    // The batch reader gives pipes the same multi-line handling the
    // interactive validator provides at a terminal.
    let out = run(&["int sq(int a)", "{", "    return a * a;", "}", "sq(9)"]);
    assert!(out.contains("Out[2]: 81"), "unexpected output:\n{out}");

    // A tag's closing brace does not complete its declaration: the following
    // semicolon must stay in the same input rather than becoming a new In[n].
    let tag = run(&[
        "struct P { int x; int y; }",
        ";",
        "struct P point = { 3, 4 };",
        "point",
    ]);
    assert!(
        tag.contains("Out[3]: { .x = 3, .y = 4 }"),
        "tag definition was submitted before its semicolon:\n{tag}"
    );
}

#[test]
fn type_magic_reports_expression_types_without_evaluating_them() {
    let out = run(&[
        "int n = 0;",
        "const char *message = \"hello\";",
        "%type n",
        "%type message",
        "%type n + 0.5",
        "%type n++",
        "n",
    ]);
    let lines: Vec<_> = out.lines().collect();
    assert!(lines.contains(&"int"), "integer type missing:\n{out}");
    assert!(
        lines.contains(&"const char *"),
        "qualified pointer type missing:\n{out}"
    );
    assert!(lines.contains(&"double"), "expression type missing:\n{out}");
    assert!(
        out.contains("Out[3]: 0"),
        "%type evaluated its controlling expression or consumed an input number:\n{out}"
    );
}

#[test]
fn type_magic_recognizes_named_and_typedef_aggregates() {
    let out = run(&[
        "struct Pair { int x, y; };",
        "struct Node { int x; struct Node *next; };",
        "struct Opaque;",
        "union Number { int i; double d; };",
        "typedef struct { int code; } Result;",
        "typedef union Number Numeric;",
        "int helper(void) { struct Local { int z; }; struct Local l = { 1 }; return l.z; }",
        "struct Pair pair = { 1, 2 };",
        "struct Node first = { 1, NULL };",
        "struct Node second = { 2, &first };",
        "const struct Node *cnode = &first;",
        "struct Opaque *opaque = NULL;",
        "Numeric number = { 3 };",
        "Result result = { 0 };",
        "const char *words[] = { \"a\", \"b\" };",
        "int val = 1; int *vp = &val; int **vpp = &vp;",
        "%type pair",
        "%type number",
        "%type result",
        "%type second.next",
        "%type *second.next",
        "%type &second.next",
        "%type cnode",
        "%type opaque",
        "%type &number",
        "%type &result",
        "%type words",
        "%type vpp",
        "%type stdout",
        "%type helper()",
    ]);
    let lines: Vec<_> = out.lines().collect();
    for expected in [
        "Struct Pair",
        "Union Number",
        "Struct Result",
        "struct Node *",
        "Struct Node",
        "struct Node **",
        "const struct Node *",
        "struct Opaque *",
        "union Number *",
        "Result *",
        "const char **",
        "int **",
        "FILE *",
        "int",
    ] {
        assert!(
            lines.contains(&expected),
            "expected type `{expected}` missing:\n{out}"
        );
    }

    if clang_repl_available() {
        let resident_out = resident_stdout(&[
            "struct Node { int x; struct Node *next; };",
            "struct Opaque;",
            "struct Node first = { 1, NULL };",
            "struct Node second = { 2, &first };",
            "struct Opaque *op = NULL;",
            "%type second.next",
            "%type *second.next",
            "%type &second.next",
            "%type op",
            "%type stdout",
        ]);
        let rlines: Vec<_> = resident_out.lines().collect();
        for expected in [
            "struct Node *",
            "Struct Node",
            "struct Node **",
            "struct Opaque *",
            "FILE *",
        ] {
            assert!(
                rlines.contains(&expected),
                "resident mode missing `{expected}`:\n{resident_out}"
            );
        }
    }
}

#[test]
fn bits_magic_inspects_object_representations_and_evaluates_once() {
    let out = run(&[
        "int n = 0;",
        "%bits ++n",
        "%bits 0.1f",
        "%bits (unsigned char)255",
        "%Bits 0.1f",
        "%Bits (unsigned char)255",
        "%BITS 1",
        "%bits (struct { int x; }){1}",
        "n",
    ])
    .replace("\r\n", "\n");
    assert!(
        out.contains("type: int\nsize: 4 bytes\nvalue: 1\nhex: 0x00000001\nbinary: 00000000"),
        "integer representation missing:\n{out}"
    );
    assert!(
        out.contains("type: float")
            && out.contains("hex: 0x3dcccccd")
            && out.contains("sign: 0")
            && out.contains("exponent: 123 (-4)")
            && out.contains("fraction: 0x4ccccd"),
        "IEEE-754 fields missing:\n{out}"
    );
    assert!(
        out.contains("type: unsigned char")
            && out.contains("binary: 11111111")
            && out.contains("memory: ff"),
        "byte representation missing:\n{out}"
    );
    assert!(
        out.contains("hex: 0X3DCCCCCD")
            && out.contains("memory: CD CC CC 3D")
            && out.contains("fraction: 0X4CCCCD")
            && out.contains("hex: 0XFF"),
        "uppercase hexadecimal representation missing:\n{out}"
    );
    assert!(
        out.contains("unknown command %BITS"),
        "unexpected case-insensitive magic matching:\n{out}"
    );
    assert!(
        out.contains("byte order: ") && out.contains("Out[2]: 0"),
        "%bits evaluated its expression more than once, retained it, or consumed an input number:\n{out}"
    );
    assert!(
        out.contains("%bits supports standard scalar values and pointers to scalar types"),
        "unsupported type diagnostic missing:\n{out}"
    );
}

#[test]
fn where_magic_uses_the_iso_index_without_consuming_input_number() {
    let out = run(&[
        "int marker = 7;",
        "%where printf",
        "%where sqrt",
        "%where gets",
        "%where ckd_add",
        "%where getline",
        "%where",
        "marker",
    ])
    .replace("\r\n", "\n");
    assert!(
        out.contains("name: printf")
            && out.contains("| header    | documentation")
            && out.contains("| <stdio.h> | https://en.cppreference.com/c/header/stdio")
            && out.contains("signature: int printf("),
        "stdio lookup missing:\n{out}"
    );
    assert!(
        out.contains("name: sqrt")
            && out.contains("| <math.h>   | https://en.cppreference.com/c/header/math")
            && out.contains("| <tgmath.h> | https://en.cppreference.com/c/header/tgmath")
            && out.contains("kind: function / type-generic macro"),
        "multi-header lookup missing:\n{out}"
    );
    assert!(
        out.contains("name: gets")
            && out.contains("removed in C11")
            && out.contains("note: deprecated;"),
        "removed/deprecated metadata missing:\n{out}"
    );
    assert!(
        out.contains("name: ckd_add")
            && out.contains("| <stdckdint.h> | https://en.cppreference.com/c/header/stdckdint")
            && out.contains("ISO C availability: C23 and later"),
        "C23 lookup missing:\n{out}"
    );
    assert!(
        out.contains("getline was not found in c-shell's ISO C standard library index"),
        "POSIX identifier was not excluded:\n{out}"
    );
    assert!(
        out.contains("usage: %where <identifier>"),
        "bare %where did not show usage:\n{out}"
    );
    assert!(
        out.contains("Out[2]: 7"),
        "%where changed session state or consumed an input number:\n{out}"
    );
}

#[test]
fn src_defaults_to_user_view_and_raw_keeps_scaffolding() {
    let user = run(&["int source_value = 7;", "%src"]);
    assert!(user.contains("int main(void)"), "main missing:\n{user}");
    assert!(
        user.contains("int source_value = 7;"),
        "retained statement missing:\n{user}"
    );
    assert!(
        !user.contains("CS_PRINT") && !user.contains("CS_MARK"),
        "runtime scaffolding leaked into default source view:\n{user}"
    );

    let raw = run(&["int source_value = 7;", "%src --raw"]);
    assert!(
        raw.contains("CS_PRINT") && raw.contains("CS_MARK"),
        "raw source omitted runtime scaffolding:\n{raw}"
    );
}

#[test]
fn edit_without_previous_or_matching_c_input_is_safe() {
    let out = run(&["%edit", "1 + 1"]);
    assert!(
        out.contains("nothing to edit"),
        "unexpected edit result:\n{out}"
    );
    assert!(
        out.contains("Out[1]: 2"),
        "edit consumed an input number:\n{out}"
    );

    let missing = run(&["1 + 1", "%edit 7"]);
    assert!(
        missing.contains("no C input In[7]"),
        "missing numbered input was not diagnosed:\n{missing}"
    );

    let batch = run(&["1 + 1", "%edit 1", "2 + 2"]);
    assert!(
        batch.contains("%edit is available only in interactive REPL mode"),
        "batch edit did not explain that no prompt can be pre-filled:\n{batch}"
    );
    assert!(
        batch.contains("Out[2]: 4"),
        "batch edit consumed an input number or stopped the session:\n{batch}"
    );
}

#[test]
fn clear_erases_screen_without_resetting_session() {
    let out = run(&["int kept = 42;", "%clear", "kept"]);
    assert!(
        out.contains("\x1b[2J\x1b[H"),
        "clear sequence missing:\n{out:?}"
    );
    assert!(
        out.contains("Out[2]: 42"),
        "clear changed session state or input numbering:\n{out:?}"
    );
}

#[test]
fn piped_stdin_shows_no_banner_or_prompt_noise() {
    let out = run(&["1 + 1"]);
    assert!(
        !out.contains("____"),
        "ASCII banner leaked into pipe:\n{out}"
    );
    assert!(!out.contains("bye"), "interactive farewell leaked:\n{out}");
    assert!(out.contains("Out[1]: 2"), "unexpected output:\n{out}");
}

#[cfg(unix)]
#[test]
fn timeout_kills_forked_descendants_too() {
    // The program forks; parent and child both hang forever, and the child
    // keeps the stdout pipe open. Killing only the direct child would leave
    // the REPL blocked on its reader thread — the whole process group must
    // die. The final input proves the prompt survived.
    let out = run_with_timeout(
        2,
        &[
            "#include <unistd.h>",
            "if (fork() == 0) { for (;;) pause(); } for (;;) pause();",
            "1 + 1",
        ],
    );
    assert!(out.contains("killed after 2s"), "no timeout report:\n{out}");
    assert!(out.contains("Out[3]: 2"), "REPL did not survive:\n{out}");
}

#[test]
fn successful_early_exit_is_not_committed() {
    // Exit status 0 is not enough: the generated completion marker must be
    // reached, or replaying this statement would wedge every later input.
    let out = run(&["exit(0);", "1 + 1"]);
    assert!(
        out.contains("exited before the input completed"),
        "missing protocol failure:\n{out}"
    );
    assert!(out.contains("Out[2]: 2"), "session stayed wedged:\n{out}");
}

#[test]
fn unsupported_value_category_is_explained_and_not_misclassified() {
    let out = run(&["((struct { int x; }){ 1 })", "1 + 1"]);
    assert!(
        out.contains("value category has no printer"),
        "missing printer explanation:\n{out}"
    );
    assert!(
        out.contains("Out[2]: 2"),
        "session did not continue:\n{out}"
    );
}

#[test]
fn unsupported_explicit_standard_is_an_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args([
            "--lang",
            "en",
            "--std",
            "definitely-not-a-c-standard",
            "-e",
            "1",
        ])
        .output()
        .expect("run c-shell with invalid standard");
    assert!(!out.status.success(), "invalid --std was silently ignored");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not support requested standard"),
        "unexpected diagnostic:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn external_side_effect_replay_warning_is_shown_once() {
    let out = run(&[
        "void write_risk(FILE *fp) { fprintf(fp, \"line\\n\"); fclose(fp); }",
        "void process_risk(void) { system(\"echo not-called\"); }",
        "1 + 1",
    ]);
    assert!(
        out.contains("external side-effect call detected (fprintf(), fclose())"),
        "missing actionable replay warning:\n{out}"
    );
    assert_eq!(
        out.matches("file or process effects may happen repeatedly")
            .count(),
        1,
        "replay warning was not once-per-session:\n{out}"
    );
    assert!(
        out.contains("Out[3]: 2"),
        "session did not continue:\n{out}"
    );
}

#[test]
fn program_output_is_shown_once() {
    // Replay must not re-show output from earlier inputs.
    let out = run(&["puts(\"marker-once\");", "1 + 1"]);
    let hits = out.matches("marker-once").count();
    assert_eq!(hits, 1, "output replayed {hits} times:\n{out}");

    // The visible partial-line marker is terminal UI, never program output in
    // a deterministic batch transcript.
    let partial = run(&["printf(\"partial\");", "1 + 1"]);
    assert!(
        partial.contains("partial\n"),
        "partial output lost:\n{partial}"
    );
    assert!(
        !partial.contains('↵'),
        "TTY marker leaked into pipe:\n{partial}"
    );
}

#[test]
fn time_and_timeit_magics_work() {
    let out = run(&[
        "int acc = 0;",
        "%time ++acc",
        "acc",
        "%timeit acc += 5",
        "acc",
        "%time exit(0);",
    ]);
    assert!(
        out.contains("Wall time:"),
        "missing %time output:
{out}"
    );
    assert!(
        out.contains("Out[2]: 1"),
        "%time expression was evaluated more than once:
{out}"
    );
    assert!(
        out.contains("Out[3]: 1"),
        "%time side effect was not retained:
{out}"
    );
    assert!(
        out.contains("\"%timeit input\" may execute repeatedly and is not retained for replay"),
        "missing %timeit non-replay warning:
{out}"
    );
    assert!(
        out.contains("per loop"),
        "missing %timeit report:
{out}"
    );
    assert!(
        out.contains("Out[4]: 1"),
        "%timeit modified session state:
{out}"
    );
    assert!(
        !out.contains("c-shell/time"),
        "internal timing marker leaked:
{out}"
    );
    assert!(
        out.contains("Wall time: unavailable (input did not complete)"),
        "incomplete %time input fell back to whole-process timing:
{out}"
    );
}

#[test]
fn timeit_pure_function_does_not_warn() {
    let out = run(&[
        "long long fib(int n) { if (n <= 1) return n; return fib(n - 1) + fib(n - 2); }",
        "%timeit fib(8)",
    ]);
    assert!(out.contains("per loop"), "missing %timeit report:\n{out}");
    assert!(
        !out.contains("\"%timeit input\" may execute repeatedly"),
        "pure function benchmark emitted a warning:\n{out}"
    );
}

#[test]
fn help_lists_commands_and_keeps_usage_notes_behind_verbose() {
    let plain = run(&["%help"]);
    assert!(
        plain.contains("Commands:"),
        "missing Commands list:
{plain}"
    );
    assert!(
        plain.contains("%where <identifier>"),
        "missing %where command:
{plain}"
    );
    assert!(
        plain.contains("%utf8/%utf16/%utf32"),
        "missing Unicode commands:
{plain}"
    );
    assert!(
        !plain.contains("Notes:"),
        "%help unexpectedly printed Notes:
{plain}"
    );

    let verbose = run(&["%help --verbose"]);
    assert!(
        verbose.contains("Commands:"),
        "missing Commands list:
{verbose}"
    );
    assert!(
        verbose.contains("Notes:"),
        "missing Notes in verbose help:
{verbose}"
    );
}

#[test]
fn language_override_localizes_c_shell_but_not_compiler_diagnostics() {
    let chinese = run_with_language("zh", &["%help", "%where sqrt", "%bits 1"]);
    assert!(
        chinese.contains("命令：")
            && chinese.contains("名称： sqrt")
            && chinese.contains("头文件：")
            && chinese.contains("类型： int")
            && chinese.contains("大小： 4 字节"),
        "Chinese UI was incomplete:\n{chinese}"
    );
    assert!(
        !chinese.contains("Commands:") && !chinese.contains("Name: sqrt"),
        "English c-shell labels leaked into the Chinese UI:\n{chinese}"
    );

    let help = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--lang", "zh", "--help"])
        .output()
        .expect("run localized --help");
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(
        help.contains("用法：") && help.contains("选项：") && help.contains("（默认：10）"),
        "command-line help was not localized:\n{help}"
    );
    assert!(
        !help.contains("[default:") && !help.contains("[possible values:"),
        "clap's English annotations leaked into Chinese help:\n{help}"
    );

    let invalid_cli = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--lang", "zh", "--timeout", "not-a-number"])
        .output()
        .expect("run invalid localized command line");
    assert!(!invalid_cli.status.success());
    let invalid_cli = String::from_utf8_lossy(&invalid_cli.stderr);
    assert!(
        invalid_cli.contains("错误：")
            && invalid_cli.contains("的值“not-a-number”无效")
            && invalid_cli.contains("用法：c-shell [OPTIONS]")
            && invalid_cli.contains("更多信息请尝试“--help”。"),
        "command-line error was not localized:\n{invalid_cli}"
    );
    assert!(
        !invalid_cli.contains("invalid value") && !invalid_cli.contains("For more information"),
        "English clap text leaked into a Chinese command-line error:\n{invalid_cli}"
    );

    let compiler_error = |language| {
        Command::new(env!("CARGO_BIN_EXE_c-shell"))
            .args([
                "--no-color",
                "--lang",
                language,
                "-e",
                "c_shell_i18n_missing_identifier",
            ])
            .output()
            .expect("run failing C input")
    };
    let english_error = compiler_error("en");
    let chinese_error = compiler_error("zh");
    assert!(!english_error.status.success() && !chinese_error.status.success());
    assert_eq!(
        english_error.stderr, chinese_error.stderr,
        "c-shell modified the compiler's diagnostic for the Chinese UI"
    );
}

#[test]
fn header_lists_the_default_includes() {
    let out = run(&["%header"]);
    assert!(
        out.contains("#include <stdio.h>")
            && out.contains("#include <string.h>")
            && out.contains("#if defined(__has_include)")
            && out.contains("#  if __has_include(<uchar.h>)")
            && out.contains("#include <uchar.h>")
            && out.contains("#include <wchar.h>"),
        "default headers were not listed:\n{out}"
    );
}

#[test]
fn macro_expansions_retain_mutations_and_stdin_events() {
    let output = run_evals_with_stdin(
        &[
            "#define READ scanf(\"%*d\")",
            "READ",
            "int n = 0;",
            "#define INC (++n)",
            "#define ALIAS INC",
            "ALIAS",
            "n",
        ],
        "7\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "0\n1\n1\n");
}

#[test]
fn char_array_previews_stop_at_the_array_boundary_and_evaluate_once() {
    let output = run_evals_with_stdin(
        &[
            "struct S { char a[3]; char b[4]; };",
            "struct S s = {{65,66,67}, {88,89,90,0}};",
            "s.a",
            "char rows[2][3] = {{65,66,67}, {88,89,90}};",
            "int next = 0;",
            "rows[next++]",
            "next",
            "char eight[8] = {65,66,67,68,69,70,71,72};",
            "eight",
            "const char constant[3] = {68,69,70};",
            "constant",
            "char *text = \"longer than a pointer\";",
            "text",
            "\"literal\"",
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "\"ABC\"\n\"ABC\"\n1\n\"ABCDEFGH\"\n\"DEF\"\n\"longer than a pointer\"\n\"literal\"\n"
    );
}

#[test]
fn scanf_buffered_and_empty_conversions_replay_without_divergence() {
    for (codes, input, expected) in [
        (
            vec![
                "int a=0,b=0,c=0;",
                "scanf(\"%d\",&a);",
                "scanf(\"%d\",&b);",
                "scanf(\"%d\",&c);",
                "a+b+c",
            ],
            "10 20\n99\n",
            "129\n",
        ),
        (
            vec![
                "char a=0,b=0;",
                "scanf(\"%c\",&a);",
                "scanf(\"%c\",&b);",
                "(int)b",
            ],
            "a\nb\n",
            "10\n",
        ),
        (vec!["scanf(\"\");", "42"], "unused\n", "42\n"),
        (vec!["int n=0;", "scanf(\"%d\",&n);", "n"], "7", "7\n"),
    ] {
        let output = run_evals_with_stdin(&codes, input);
        assert!(
            output.status.success(),
            "{codes:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{codes:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn buffered_scanf_does_not_wait_for_another_parent_input_line() {
    for codes in [
        vec![
            "char a=0,b=0;",
            "scanf(\"%c\",&a);",
            "scanf(\"%c\",&b);",
            "(int)b",
        ],
        vec!["scanf(\"\");", "10"],
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
        command.args(["--lang", "en", "--no-color"]);
        for code in &codes {
            command.args(["-e", code]);
        }
        let mut child = ChildGuard(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        // Keep the pipe open: an unnecessary read must not be rescued by EOF.
        let mut input = child.0.stdin.take().unwrap();
        input.write_all(b"a\n").unwrap();
        input.flush().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success(), "buffered scanf failed: {codes:?}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "buffered scanf stalled: {codes:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut stdout = String::new();
        child
            .0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        assert_eq!(stdout, "10\n");
    }
}

#[test]
fn leading_and_interleaved_comments_preserve_file_scope() {
    let output = run_evals_with_stdin(
        &[
            "/* type */ struct /* tag */ S /* body */ { int n; };",
            "/* function */ int f(void) { return 42; }",
            "int g(void) { struct S s={f()}; return s.n; }",
            "g()",
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
}

#[test]
fn c23_digit_separators_do_not_join_independent_batch_inputs() {
    let probe = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--std", "c23", "-e", "1'000"])
        .output()
        .unwrap();
    // The host must implement this C23 feature.
    if !probe.status.success() {
        return;
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args(["--std", "c23", "--lang", "en", "--no-color"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"1'000\n2+2\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "Out[1]: 1000\nOut[2]: 4\n"
    );
}

#[test]
fn magic_failures_set_exit_status_and_route_diagnostics_to_stderr() {
    for code in [
        "%type nonexistent_name",
        "%bits",
        "%utf8 -n 4097 text",
        "%unknown",
        "%where nonexistent_name",
        "%std impossible-standard",
        "%cc nonexistent-c-compiler",
        "%edit 999",
        "%time nonexistent_name",
        "%timeit nonexistent_name",
        "%help invalid",
        "%src invalid",
    ] {
        let output = run_evals_with_stdin(&[code], "");
        assert!(!output.status.success(), "magic succeeded: {code}");
        assert!(
            output.stdout.is_empty(),
            "magic error on stdout: {code}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(!output.stderr.is_empty(), "missing diagnostic: {code}");
    }
}

#[test]
fn timed_inputs_preserve_program_output_and_bare_value_formatting() {
    let output = run_evals_with_stdin(&["%time puts(\"hello\");", "%time 40+2"], "");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // C stdout is forwarded verbatim: puts uses CRLF on Windows, while
    // the bare value is rendered by Rust with LF on every platform.
    let expected = if cfg!(windows) {
        "hello\r\n42\n"
    } else {
        "hello\n42\n"
    };
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr)
            .matches("Wall time:")
            .count(),
        2
    );
    let transcript = run(&["%time puts(\"hello\");"]);
    assert_eq!(transcript.matches("hello").count(), 1);
    assert!(transcript.contains("Wall time:"));
}

#[test]
fn eval_and_redirected_input_clean_up_generated_files_even_after_errors() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let input = dir.path().join("example.csh");
    for code in ["42", "int broken = ;"] {
        std::fs::write(&input, format!("{code}\n")).unwrap();
        for redirected_input in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
            command
                .env("TMPDIR", &scratch)
                .env("TMP", &scratch)
                .env("TEMP", &scratch);
            if redirected_input {
                command.stdin(std::fs::File::open(&input).unwrap());
            } else {
                command.args(["-e", code]);
            }
            let output = command.output().unwrap();
            assert_eq!(output.status.success(), redirected_input || code == "42");
            if code != "42" {
                let diagnostics = if redirected_input {
                    &output.stdout
                } else {
                    &output.stderr
                };
                assert!(String::from_utf8_lossy(diagnostics).contains("error"));
            }
            let leftovers = std::fs::read_dir(&scratch).unwrap().collect::<Vec<_>>();
            assert!(
                leftovers.is_empty(),
                "temporary files survived: {leftovers:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn timeit_compiles_once_for_calibration_and_all_rounds() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let wrapper = dir.path().join("cc-logger");
    let log = dir.path().join("compilations");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
for arg in "$@"; do
    case "$arg" in
        */input.c) printf 'compile\n' >> "$C_SHELL_TEST_LOG" ;;
    esac
done
exec "${C_SHELL_TEST_CC:-cc}" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .arg("--cc")
        .arg(&wrapper)
        .args(["--lang", "en", "-e", "%timeit 1+1"])
        .env("C_SHELL_TEST_LOG", &log)
        .env("C_SHELL_TEST_CC", test_compiler())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("5 runs"));
    assert_eq!(
        std::fs::read_to_string(log).unwrap().lines().count(),
        1,
        "calibration and all measured rounds must share one executable"
    );
}

#[test]
fn completed_scanf_calls_cannot_keep_renewing_the_execution_timeout() {
    for input in [
        "while (1) { scanf(\"\"); }",
        "while (1) { scanf(\"%d\", &n); }",
    ] {
        let output = run_with_timeout(1, &["int n=0;", input, "42"]);
        assert!(
            output.contains("killed after 1s"),
            "missing deadline: {output}"
        );
        assert!(
            output.contains("Out[3]: 42"),
            "REPL failed to recover: {output}"
        );
    }
}

#[cfg(unix)]
#[test]
fn variable_length_character_array_expressions_are_evaluated_once() {
    let output = run_evals_with_stdin(
        &[
            "int n=3;",
            "char rows[2][n];",
            "memset(rows,65,sizeof rows);",
            "int next=0;",
            "rows[next++]",
            "next",
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "\"AAA\"\n1\n");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("sequence-point"));
}

#[test]
fn timeit_calibrates_gradually_when_a_single_iteration_measures_zero() {
    // Model a coarse clock deterministically. One iteration is below its
    // resolution; larger batches measure 1 us/iteration. Jumping straight to
    // 100 million iterations makes this otherwise valid benchmark fail.
    let output = run_evals_with_stdin(
        &[
            "struct TimerState { uint64_t iterations; } timer_state = {0};",
            "uint64_t coarse_clock(void) { return timer_state.iterations <= 1 ? 0 : timer_state.iterations * 1000; }",
            "#define cs_timeit_now_ns coarse_clock",
            "%timeit if (++timer_state.iterations > 100000) exit(77);",
            "timer_state.iterations",
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("per loop"), "missing benchmark: {stdout}");
    assert!(
        stdout.contains("5 runs, 100,000 loops each"),
        "bad calibration: {stdout}"
    );
    assert!(
        stdout.ends_with("\n0\n"),
        "benchmark state leaked: {stdout}"
    );
}

fn runtime_check_output(language: &str, inputs: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
    command.args(["--no-color", "--lang", language, "--timeout", "15"]);
    for input in inputs {
        command.args(["-e", input]);
    }
    command.output().expect("run runtime-check experiment")
}

/// Sanitizer runtimes are optional installations, even for a supported C
/// compiler. An unsupported backend must fail explicitly, never claim success.
fn runtime_check_unavailable(output: &std::process::Output) -> bool {
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    let unavailable = diagnostic
        .contains("is unavailable with the current compiler, target, or runtime installation.");
    if unavailable {
        assert!(!output.status.success());
        let required = std::env::var("C_SHELL_TEST_REQUIRE_SANITIZERS").unwrap_or_default();
        let required_backend = required == "all"
            || (required == "address" && !diagnostic.contains("UndefinedBehaviorSanitizer"))
            || (required == "undefined" && !diagnostic.contains("AddressSanitizer"));
        assert!(
            !required_backend,
            "CI required {required} checks but a backend was unavailable: {diagnostic}"
        );
    }
    unavailable
}

#[test]
fn runtime_checks_are_temporary_and_success_is_quiet() {
    let output = runtime_check_output(
        "zh",
        &["int x = 41;", "%check ++x", "x", "%check x = 99;", "x"],
    );
    if runtime_check_unavailable(&output) {
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n41\n41\n");
    assert!(
        stderr.is_empty(),
        "successful checks emitted diagnostics: {stderr}"
    );
}

#[test]
fn runtime_checks_report_undefined_arithmetic_and_leave_session_usable() {
    let output = runtime_check_output(
        "en",
        &[
            "int x = INT_MAX;",
            "%check --undefined x + 1",
            "%check --undefined { volatile int zero = 0; printf(\"%d\", 1 / zero); }",
            "%check --undefined { volatile int shift = -1; printf(\"%u\", 1u << shift); }",
            "x == INT_MAX",
        ],
    );
    if runtime_check_unavailable(&output) {
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    for message in [
        "signed integer overflow",
        "division by zero",
        "invalid bit shift",
    ] {
        assert!(stderr.contains(message), "missing {message}: {stderr}");
    }
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n");
    assert_eq!(stderr.matches("Runtime check:").count(), 3);
}

#[test]
fn runtime_checks_detect_heap_bounds_and_freed_memory() {
    let output = runtime_check_output(
        "en",
        &[
            "int *p = malloc(2 * sizeof *p); if (!p) abort();",
            "%check --address p[2] = 7;",
            "%check --address { free(p); printf(\"%d\", *p); }",
            "%check --address { free(p); free(p); }",
            "6 * 7",
        ],
    );
    if runtime_check_unavailable(&output) {
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    for message in [
        "memory access out of bounds",
        "use after free",
        "double free",
    ] {
        assert!(stderr.contains(message), "missing {message}: {stderr}");
    }
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
    assert!(!stderr.contains("LeakSanitizer"), "{stderr}");
}

#[test]
fn runtime_checks_keep_reports_from_replay_and_exit_handlers() {
    let replay = runtime_check_output(
        "en",
        &[
            "volatile int x = INT_MAX;",
            "x += 1;",
            "%check --undefined 42",
            "42",
        ],
    );
    if !runtime_check_unavailable(&replay) {
        let stderr = String::from_utf8_lossy(&replay.stderr);
        assert!(!replay.status.success());
        assert!(stderr.contains("signed integer overflow"), "{stderr}");
        assert!(!stderr.contains("retained code, line"), "{stderr}");
        assert_eq!(String::from_utf8_lossy(&replay.stdout), "42\n");
    }
    let exit = runtime_check_output(
        "en",
        &[
            "void on_exit_check(void) { volatile int x = INT_MAX; x += 1; }",
            "%check --undefined atexit(on_exit_check)",
            "42",
        ],
    );
    if runtime_check_unavailable(&exit) {
        return;
    }
    let stderr = String::from_utf8_lossy(&exit.stderr);
    assert!(!exit.status.success());
    assert!(stderr.contains("signed integer overflow"), "{stderr}");
    assert!(stderr.contains("Runtime check:"), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&exit.stdout), "42\n");
}

#[test]
fn runtime_checks_reject_invalid_usage_in_english() {
    for input in [
        "%check",
        "%check --address",
        "%check --bogus 42",
        "%check --verbose 42",
    ] {
        let output = runtime_check_output("zh", &[input, "42"]);
        assert!(!output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: %check"));
    }
}

#[cfg(unix)]
#[test]
fn runtime_checks_probe_on_demand_cache_results_and_reject_ignored_flags() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let wrapper = dir.path().join("cc-check-probe");
    let log = dir.path().join("probes");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
for arg in "$@"; do
    case "$arg" in
        -fsanitize=*)
            printf 'probe\n' >> "$C_SHELL_CHECK_LOG"
            printf 'warning: ignoring unknown option %s\n' "$arg" >&2
            exit 0
            ;;
    esac
done
exec "$C_SHELL_CHECK_CC" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let run = |resident: bool, inputs: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
        command
            .arg("--cc")
            .arg(&wrapper)
            .args(["--lang", "zh"])
            .env("C_SHELL_CHECK_LOG", &log);
        if resident {
            let repl = which::which("clang-repl").ok()?;
            command.env("C_SHELL_CHECK_CC", repl);
            command.arg("--resident");
        } else {
            command.env("C_SHELL_CHECK_CC", test_compiler());
        }
        for input in inputs {
            command.args(["-e", input]);
        }
        Some(command.output().unwrap())
    };
    let plain = run(false, &["42"]).unwrap();
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(
        !log.exists(),
        "ordinary evaluation must not probe sanitizers"
    );
    if clang_repl_available() {
        let resident = run(
            true,
            &["%check --address 42", "%check --undefined 43", "42"],
        )
        .unwrap();
        assert!(!resident.status.success());
        assert_eq!(String::from_utf8_lossy(&resident.stdout), "42\n");
        assert!(
            !log.exists(),
            "resident checks must not probe sanitizer support"
        );
    }
    let checked = run(
        false,
        &[
            "%check --undefined 42",
            "%check --undefined 43",
            "%std c17",
            "%check --undefined 44",
            "42",
        ],
    )
    .unwrap();
    assert!(!checked.status.success());
    let stderr = String::from_utf8_lossy(&checked.stderr);
    assert_eq!(
        stderr
            .matches("UndefinedBehaviorSanitizer is unavailable")
            .count(),
        3
    );
    assert_eq!(
        std::fs::read_to_string(log).unwrap().lines().count(),
        2,
        "failed probes are cached until the toolchain or standard changes"
    );
    assert!(String::from_utf8_lossy(&checked.stdout).ends_with("42\n"));
}

#[cfg(unix)]
#[test]
fn runtime_checks_automatically_use_the_available_backend() {
    let supported = runtime_check_output("en", &["%check --undefined 1 + 1"]);
    if runtime_check_unavailable(&supported) {
        return;
    }
    assert!(
        supported.status.success(),
        "{}",
        String::from_utf8_lossy(&supported.stderr)
    );
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let wrapper = dir.path().join("cc-without-address-sanitizer");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
for arg in "$@"; do
    case "$arg" in
        -fsanitize=*address*) printf 'address runtime unavailable\n' >&2; exit 1 ;;
    esac
done
exec "$C_SHELL_CHECK_CC" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .arg("--cc")
        .arg(wrapper)
        .args([
            "--lang",
            "en",
            "-e",
            "int x = INT_MAX;",
            "-e",
            "%check x + 1",
            "-e",
            "42",
        ])
        .env("C_SHELL_CHECK_CC", test_compiler())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("signed integer overflow"), "{stderr}");
    assert!(stderr.contains("Runtime check:"), "{stderr}");
    assert!(!stderr.contains("is unavailable"), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
}

#[test]
fn runtime_check_reports_are_always_concise() {
    let supported = runtime_check_output("en", &["%check --undefined 1 + 1"]);
    if runtime_check_unavailable(&supported) {
        return;
    }
    let concise = runtime_check_output("zh", &["int x = INT_MAX;", "%check x + 1"]);
    if runtime_check_unavailable(&concise) {
        return;
    }
    let stderr = String::from_utf8_lossy(&concise.stderr);
    assert!(!concise.status.success());
    assert!(
        stderr.contains("Runtime check: signed integer overflow."),
        "{stderr}"
    );
    assert!(
        stderr.contains("2147483647 + 1 cannot be represented in type 'int'"),
        "{stderr}"
    );
    assert!(!stderr.contains("--verbose"), "{stderr}");
    assert_eq!(stderr.lines().count(), 2, "{stderr}");
    assert!(!stderr.contains("not retained"), "{stderr}");
    for internal in [
        "#0",
        "BuildId:",
        "input.c:",
        "libc.so",
        "0x",
        "(line ",
        "<input>",
        "<session>",
    ] {
        assert!(
            !stderr.contains(internal),
            "unexpected {internal}: {stderr}"
        );
    }
}

#[test]
fn runtime_check_summary_preserves_program_stderr_separately() {
    let output = runtime_check_output(
        "en",
        &[
            "%check --address { fprintf(stderr, \"program diagnostic\\n\"); volatile int *p = malloc(sizeof *p); if (!p) abort(); p[2] = 7; }",
            "42",
        ],
    );
    if runtime_check_unavailable(&output) {
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert_eq!(stderr.matches("program diagnostic").count(), 1, "{stderr}");
    assert!(stderr.contains("memory access out of bounds"), "{stderr}");
    assert!(!stderr.contains("Shadow bytes"), "{stderr}");
    assert!(!stderr.contains("AddressSanitizer:"), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
}

#[test]
fn runtime_check_does_not_mistake_program_messages_for_sanitizer_reports() {
    let output = runtime_check_output(
        "en",
        &[
            "%check fprintf(stderr, \"runtime error: demo\\n\");",
            "%check fprintf(stderr, \"ERROR: AddressSanitizer is ordinary text\\n\");",
            "%check fprintf(stderr, \"example.c:1:2: runtime error: demo\\n\");",
            "42",
        ],
    );
    if runtime_check_unavailable(&output) {
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    assert_eq!(
        stderr,
        format!(
            "runtime error: demo{newline}ERROR: AddressSanitizer is ordinary text{newline}example.c:1:2: runtime error: demo{newline}"
        )
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
}

#[test]
fn runtime_check_diagnostic_examples_do_not_block_stdin_requests() {
    let output = run_evals_with_stdin(
        &[
            "%check { int n = 0; fprintf(stderr, \"example.c:1:2: runtime error: demo\\n\"); scanf(\"%d\", &n); printf(\"read=%d\\n\", n); }",
            "42",
        ],
        "7\n",
    );
    if runtime_check_unavailable(&output) {
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("read=7{newline}42\n")
    );
    assert!(
        stderr.contains(&format!("example.c:1:2: runtime error: demo{newline}")),
        "{stderr}"
    );
    assert!(!stderr.contains("Runtime check"), "{stderr}");
}

#[test]
fn string_previews_escape_controls_without_changing_program_output() {
    let output = run_evals_with_stdin(
        &[
            r#""line\n\t\r\"\\\033[2J""#,
            "(char)'\\n'",
            r#"puts("real\noutput");"#,
            r#""\xe4\xbd\xa0\xe5\xa5\xbd""#,
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    let expected = format!(
        "\"line\\n\\t\\r\\\"\\\\\\033[2J\"\n'\\n' (10)\nreal{newline}output{newline}\"你好\"\n"
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
}

#[test]
fn piped_input_lines_survive_separate_evaluations_and_reset() {
    let output = run_evals_with_stdin(
        &[
            "int first = 0; scanf(\"%d\", &first);",
            "first",
            "int second = 0; scanf(\"%d\", &second);",
            "second",
            "%reset",
            "int third = 0; scanf(\"%d\", &third);",
            "third",
        ],
        "11\n22\n33\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "11\n22\nsession cleared\n33\n"
    );
}

#[test]
fn character_and_line_input_replay_preserves_buffering_pushback_and_eof() {
    let output = run_evals_with_stdin(
        &[
            "int first = getchar();",
            "int second = getc(stdin);",
            "int pushed = ungetc('X', stdin);",
            "int third = fgetc(stdin);",
            "char line[32];",
            "fgets(line, sizeof line, stdin);",
            "first",
            "second",
            "third",
            "line",
            "int number = 0; scanf(\"%d\", &number);",
            "int separator = getchar();",
            "char small[3]; fgets(small, sizeof small, stdin);",
            "char rest[16]; fgets(rest, sizeof rest, stdin);",
            "number",
            "separator",
            "small",
            "rest",
            "int end = getchar();",
            "end == EOF",
            "feof(stdin) != 0",
            "clearerr(stdin);",
            "getchar() == EOF",
        ],
        "ab tail\n42\nlonger\n",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        stdout,
        "97\n98\n88\n\" tail\\n\"\n42\n10\n\"lo\"\n\"nger\\n\"\n1\n1\n1\n"
    );
    assert!(!stderr.contains("diverged"), "{stderr}");
}

#[test]
fn taped_input_leaves_other_file_streams_with_native_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.txt");
    let path = path.to_str().unwrap().replace('\\', "\\\\");
    let open = format!("FILE *stream = fopen(\"{path}\", \"w+\"); if (!stream) abort();");
    let output = run_evals_with_stdin(
        &[
            &open,
            "fputs(\"ABCDE\\n\", stream); rewind(stream);",
            "char line[3]; fgets(line, sizeof line, stream);",
            "line",
            "fgetc(stream)",
            "getc(stream)",
            "int from_stdin = getchar();",
            "from_stdin",
            "char rest[8]; fgets(rest, sizeof rest, stream);",
            "rest",
        ],
        "Z\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "\"AB\"\n67\n68\n90\n\"E\\n\"\n"
    );
}

#[test]
fn buffered_character_reads_do_not_wait_for_another_input_line() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
    command.args(["--lang", "en", "--timeout", "2", "-e",
        "int a = getchar(); int b = getchar(); int c = getchar(); printf(\"%d %d %d\\n\", a, b, c);",
        "-e", "42"]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"ab\n").unwrap();
    input.flush().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("buffered getchar requested another input line");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("97 98 10{newline}42\n")
    );
}

/// Evaluate `codes` with `-e` in resident (`clang-repl`) mode.
#[cfg(any(unix, windows))]
fn resident_evals(timeout: u32, codes: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
    command.args(["--no-color", "--lang", "en", "--resident"]);
    command.args(["--timeout", &timeout.to_string()]);
    for code in codes {
        command.args(["-e", code]);
    }
    command.output().expect("run c-shell --resident")
}

#[cfg(any(unix, windows))]
fn resident_stdout(codes: &[&str]) -> String {
    let output = resident_evals(15, codes);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

#[cfg(any(unix, windows))]
#[test]
fn resident_requires_clang_repl_without_fallback() {
    // 1. With no `clang-repl` on PATH (even when `gcc`/`clang` or `CC` exist),
    // `--resident` fails immediately and never falls back to another compiler.
    let empty_dir = tempfile::tempdir().unwrap();
    for (lang, expected) in [
        ("en", "clang-repl is required for --resident mode"),
        ("zh", "--resident 常驻模式需要 clang-repl"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_c-shell"))
            .env("PATH", empty_dir.path())
            .env("CC", test_compiler())
            .args(["--no-color", "--lang", lang, "--resident", "-e", "1 + 1"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{lang}: expected failure");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{lang}: {stderr}");
    }

    // 2. Passing a regular compiler via `--cc` in `--resident` mode also fails
    // immediately without falling back to PATH `clang-repl`.
    let cc = test_compiler();
    let rejected = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .args([
            "--no-color",
            "--lang",
            "en",
            "--resident",
            "--cc",
            &cc.display().to_string(),
            "-e",
            "1 + 1",
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        stderr.contains("--resident requires clang-repl")
            || stderr.contains("clang-repl is required for --resident mode"),
        "{stderr}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn resident_rejects_runtime_checks_without_changing_session_state() {
    if !clang_repl_available() {
        return;
    }
    for (language, message) in [
        ("en", "%check is unavailable in resident mode"),
        ("zh", "常驻模式下无法使用 %check"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_c-shell"))
            .args(["--no-color", "--lang", language, "--resident"])
            .args(["-e", "int keep = 7;"])
            .args(["-e", "%check ++keep"])
            .args(["-e", "%check --address puts(\"CHECK_RAN\");"])
            .args(["-e", "%check --undefined int rejected = 99;"])
            .args(["-e", "%check"])
            .args(["-e", "%check --bogus 42"])
            .args(["-e", "keep"])
            .args(["-e", "%src"])
            .output()
            .expect("run resident with runtime-check commands");
        assert!(!output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.matches(message).count(), 5, "{stderr}");
        assert!(stdout.starts_with("7\n"), "{stdout}");
        assert!(stdout.contains("int keep = 7;"), "{stdout}");
        assert!(
            !stdout.contains("CHECK_RAN")
                && !stdout.contains("rejected")
                && !stdout.contains("++keep"),
            "{stdout}"
        );
        assert!(
            !stderr.contains("AddressSanitizer") && !stderr.contains("UndefinedBehaviorSanitizer"),
            "{stderr}"
        );
    }
}

#[cfg(any(unix, windows))]
#[test]
fn resident_state_lives_in_one_process_instead_of_being_replayed() {
    if !clang_repl_available() {
        return;
    }
    let (header, first, query) = if cfg!(windows) {
        (
            "#include <process.h>",
            "long first = _getpid();",
            "first == _getpid()",
        )
    } else {
        (
            "#include <unistd.h>",
            "long first = getpid();",
            "first == getpid()",
        )
    };
    let out = resident_stdout(&[header, first, "int unrelated = 1;", query]);
    assert_eq!(out, "1\n", "later inputs ran in a different process");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_variables_arrays_and_structs_survive_between_inputs() {
    if !clang_repl_available() {
        return;
    }
    let out = resident_stdout(&[
        "int x = 42;",
        "x = x + 1;",
        "x",
        "int a[] = {1, 2, 3};",
        "sizeof a",
        "a[1] = 9;",
        "a",
        "struct P { int x; int y; } p = {1, 2};",
        "p.y = 7;",
        "p",
        "char *s = \"hi\";",
        "s",
        "int add(int a, int b) { return a + b; }",
        "int (*fp)(int, int) = add;",
        "fp(2, 3)",
    ]);
    assert_eq!(out, "43\n12\n{1, 9, 3}\n{ .x = 1, .y = 7 }\n\"hi\"\n5\n");
}

#[cfg(any(unix, windows))]
fn assert_source_compiles_and_runs(source: &str) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("session.c");
    let executable = dir
        .path()
        .join(format!("session{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&file, source).unwrap();
    let compiler = test_compiler();
    let compiled = Command::new(compiler)
        .args(["-std=c11", "-Wall", "-Werror", "-Wno-unused"])
        .arg(&file)
        .arg("-o")
        .arg(&executable)
        .output()
        .expect("compile %src");
    assert!(
        compiled.status.success(),
        "source does not compile:\n{source}\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let result = Command::new(executable).output().expect("run %src");
    assert!(
        result.status.success(),
        "source changed the variable bindings: {source}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn resident_source_preserves_rebinding_scopes_and_old_pointers() {
    if !clang_repl_available() {
        return;
    }
    let source = resident_stdout(&[
        "#include <stdlib.h>",
        "int i = 0;",
        "int *old = &i;",
        "double i = 1.5;",
        "int saved = (int)i + 10;",
        "int i = 2;",
        "if (*old != 0 || i != 2 || saved != 11) abort();",
        "%src",
    ]);
    assert_source_compiles_and_runs(&source);
}

#[cfg(any(unix, windows))]
#[test]
fn resident_raw_source_preserves_rebinding_scopes() {
    if !clang_repl_available() {
        return;
    }
    let source = resident_stdout(&[
        "int i = 0;",
        "int *old = &i;",
        "int i = 1;",
        "if (*old != 0 || i != 1) abort();",
        "%src --raw",
    ]);
    assert_source_compiles_and_runs(&source);
}

#[cfg(any(unix, windows))]
#[test]
fn failed_resident_rebinding_does_not_change_the_source_view() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(15, &["int i = 0;", "int i = missing;", "%src"]);
    assert!(!output.status.success());
    let source = String::from_utf8_lossy(&output.stdout);
    assert!(source.contains("int i = 0;"), "{source}");
    assert!(!source.contains("missing"), "{source}");
    assert_source_compiles_and_runs(&source);
}

#[cfg(any(unix, windows))]
#[test]
fn resident_function_redefinition_rebinds_the_name() {
    if !clang_repl_available() {
        return;
    }
    let out = resident_stdout(&[
        "int f(int n) { return n + 1; }",
        "int g(int n) { return f(n) * 10; }",
        "int f(int n) { return n + 100; }",
        "f(1)",
        "g(1)",
    ]);
    // The new `f` is used by later inputs; `g` still calls the `f` it saw.
    assert_eq!(out, "101\n20\n");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_initializers_use_persistent_addresses() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "int i = 42, *p = &i;",
            "int a[] = {1, 2}, *element = &a[1];",
            "struct Node { struct Node *next; int value; } node = {&node, 7};",
            "const int k = 3, *pk = &k;",
            "p == &i && element == &a[1] && node.next == &node",
            "int i = 99;",
            "*p = 43;",
            "*element = 8;",
            "*p == 43 && i == 99 && a[1] == 8 && node.next == &node && node.next->value == 7 && pk == &k",
            "abort();",
            "*p == 43 && i == 99 && a[1] == 8 && node.next == &node && pk == &k",
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
        "1\n1\n1\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("error:"), "{stderr}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_bindings_respect_members_scopes_and_expanded_macros() {
    if !clang_repl_available() {
        return;
    }
    let out = resident_stdout(&[
        "struct P { int x; };",
        "struct P p = {42};",
        "int x = 3;",
        "#define MEMBER(v) ((v).x)",
        "#define INCREMENT() (++x)",
        "p.x",
        "MEMBER(p)",
        "INCREMENT()",
        "{ int x = 9; printf(\"%d\\n\", INCREMENT()); }",
        "for (int x = 0; x < 2; ++x) printf(\"%d\\n\", x);",
        "{ struct P q = {.x = x}; printf(\"%d\\n\", q.x); }",
        "x",
        "x * 2",
        "%bits p.x",
    ]);
    assert!(out.starts_with("42\n42\n4\n10\n0\n1\n4\n4\n8\n"), "{out}");
    assert!(out.contains("value: 42\n"), "{out}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_rejected_declaration_is_not_executed_or_retained() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "struct P { int x; };",
            "struct P p = {1};",
            "struct P { double x; } q = {2};",
            "p.x",
            "%src",
        ],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`P` is still used"), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("1\n"), "{stdout}");
    assert!(
        !stdout.contains("q =") && !stdout.contains("double x"),
        "{stdout}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn resident_output_overflow_rolls_back_mutations_before_continuing() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "int n = 0;",
            "{ n = 7; for (int k = 0; k < 8400000; k++) putchar('x'); }",
            "n",
            "abort();",
            "n",
        ],
    );
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.ends_with("\n0\n0\n"),
        "unexpected output tail: {:?}",
        &stdout[stdout.len().saturating_sub(30)..]
    );
    assert!(
        stdout.len() <= 8 * 1024 * 1024 + 5,
        "capture limit exceeded"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("was truncated"));
}

#[cfg(any(unix, windows))]
#[test]
fn resident_time_measures_initializers_once_and_commits_variables() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "int n = 0;",
            "%time int value = ++n;",
            "%time int a[] = {++n, ++n};",
            "value == 1 && n == 3 && a[0] == 2 && a[1] == 3",
            "abort();",
            "value == 1 && n == 3 && a[1] == 3",
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
        "1\n1\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("Wall time:").count(), 2, "{stderr}");
    assert!(
        !stderr.contains("unavailable") && !stderr.contains("error:"),
        "{stderr}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn resident_function_addresses_and_heap_objects_survive_across_steps() {
    if !clang_repl_available() {
        return;
    }
    let out = resident_stdout(&[
        "int value = 5;",
        "int *address = &value;",
        "int next(int n) { static int calls = 0; return n + ++calls; }",
        "int (*fp)(int) = next;",
        "fp(10)",
        "next(10)",
        "fp == next",
        "int *heap = malloc(sizeof *heap);",
        "*heap = 7;",
        "*heap",
        "*address == 5",
        "free(heap);",
        "address == &value",
    ]);
    assert_eq!(out, "11\n12\n1\n7\n1\n1\n");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_recovers_cross_step_functions_and_allocations() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "int next(int n) { static int calls = 0; return n + ++calls; }",
            "int *heap = malloc(sizeof *heap);",
            "*heap = next(10);",
            "int *bad = 0;",
            "*bad = 1;",
            "next(10)",
            "*heap",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let crash = if cfg!(windows) {
        "access violation"
    } else {
        "segmentation fault"
    };
    assert!(stderr.contains(crash), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
        "12\n11\n"
    );
}

#[cfg(unix)]
#[test]
fn resident_compiler_change_clears_session() {
    if !clang_repl_available() {
        return;
    }
    let repl = which::which("clang-repl").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let alt_repl = dir.path().join("clang-repl-alt");
    std::os::unix::fs::symlink(&repl, &alt_repl).unwrap();

    // Switching `%cc` to a non-clang-repl compiler is rejected without clearing
    // the active session; switching to another clang-repl path clears it.
    let cc = test_compiler();
    let reject_cmd = format!("%cc {}", cc.display());
    let switch_cmd = format!("%cc {}", alt_repl.display());
    let output = resident_evals(
        15,
        &[
            "int stale = 7;",
            &reject_cmd,
            "stale",
            &switch_cmd,
            "stale",
            "42",
        ],
    );
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--resident requires clang-repl"),
        "{stderr}"
    );
    assert!(stderr.contains("clang-repl changed"), "{stderr}");
    assert!(stderr.contains("stale"), "{stderr}");
    assert!(stdout.starts_with("7\n"), "{stdout}");
    assert!(stdout.trim_end().ends_with("42"), "{stdout}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_unused_type_redefinition_std_switch_and_failed_func_rollback() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "struct Unused { int a; };",
            "struct Unused { int a; int b; };",
            "struct Unused u = { 3, 4 };",
            "u",
            "int f(int n) { return n + 1; }",
            "int f(int n) { return missing_name; }",
            "f(10)",
            "%std c17",
            "f(20)",
        ],
    );
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("missing_name"), "{stderr}");
    assert!(stdout.contains("{ .a = 3, .b = 4 }\n"), "{stdout}");
    assert!(stdout.contains("11\n"), "{stdout}");
    assert!(stdout.contains("(-std=c17)\n"), "{stdout}");
    assert!(stdout.trim_end().ends_with("21"), "{stdout}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_review_fixes_cover_macro_comments_rollback_and_type_safety() {
    if !clang_repl_available() {
        return;
    }

    // 1. Macro bodies with trailing `//` or `/* */` comments must expand cleanly
    //    without swallowing the rest of the line, while string literals with
    //    `//` stay intact; multi-line macros must roll back cleanly on failure;
    //    `#undef` of an opaque macro must leave `%timeit` working cleanly.
    let macro_out = resident_evals(
        15,
        &[
            "#define ANSWER 42 // trailing comment",
            "ANSWER + 1",
            "#define LABEL \"a // b\"",
            "LABEL",
            "#define ADD_ONE(v) \\\n  ((v) + 1)",
            "#define ADD_ONE(v) 0\nint bad_macro_step = missing_sym;",
            "ADD_ONE(10)",
            "int xy = 7;",
            "#define PLUS_ONE(v, ...) ((v) + 1)",
            "PLUS_ONE(xy, 0)",
            "%timeit PLUS_ONE(xy, 0)",
            "#undef PLUS_ONE",
            "%timeit xy + 1",
        ],
    );
    assert!(!macro_out.status.success());
    let stdout = String::from_utf8_lossy(&macro_out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&macro_out.stderr);
    assert!(stderr.contains("missing_sym"), "{stderr}");
    assert!(stdout.contains("43\n"), "{stdout}");
    assert!(stdout.contains("\"a // b\"\n"), "{stdout}");
    assert!(stdout.contains("11\n"), "{stdout}");
    assert!(stdout.contains("8\n"), "{stdout}");
    assert_eq!(stdout.matches("per loop").count(), 2, "{stdout}");

    // 2. A type replacement whose variable initializer crashes (or fails to
    //    compile) must restore the previous journal and aggregate printers.
    let type_crash = resident_evals(
        15,
        &[
            "struct Keep { int y; } kept = { 9 };",
            "struct Swap { int x; };",
            "struct Swap { double z; } bad_compile = { missing_init };",
            "sizeof(struct Swap) == sizeof(int)",
            "struct Swap { double z; } bad_crash = { *(int *)0 };",
            "kept",
            "sizeof(struct Swap) == sizeof(int)",
        ],
    );
    assert!(!type_crash.status.success());
    let stdout = String::from_utf8_lossy(&type_crash.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&type_crash.stderr);
    assert!(stderr.contains("missing_init"), "{stderr}");
    assert!(stdout.contains("{ .y = 9 }\n"), "{stdout}");
    assert_eq!(
        stdout.lines().filter(|&l| l == "1").count(),
        2,
        "{stdout}\n{stderr}"
    );

    // 3. A type referenced by a shadowed variable slot (whose address may still
    //    be held by live pointers) must remain pinned against redefinition, and
    //    pointers to that shadowed slot must survive crash recovery.
    let shadowed = resident_evals(
        15,
        &[
            "struct Pin { int x; } p = { 5 };",
            "int *ptr = &p.x;",
            "int p = 99;",
            "struct Pin { double y; };",
            "abort();",
            "*ptr == 5 && p == 99",
        ],
    );
    assert!(!shadowed.status.success());
    let stdout = String::from_utf8_lossy(&shadowed.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&shadowed.stderr);
    assert!(stderr.contains("`Pin` is still used"), "{stderr}");
    assert_eq!(stdout, "1\n", "{stdout}\n{stderr}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_matches_replay_on_main_unprintable_utf8_time_and_file_replacement() {
    if !clang_repl_available() {
        return;
    }

    // 1. Defining `main` gets the same friendly guidance as replay mode.
    let main_out = resident_evals(15, &["int main(void) { return 0; }", "1 + 1"]);
    assert!(!main_out.status.success());
    let stderr = String::from_utf8_lossy(&main_out.stderr);
    let stdout = String::from_utf8_lossy(&main_out.stdout).replace("\r\n", "\n");
    assert!(
        stderr.contains("c-shell already provides main()"),
        "missing main() guidance in resident mode:\n{stderr}"
    );
    assert_eq!(stdout, "2\n");

    // 2. `%time` with resident-allowed output does not emit replay warnings,
    //    unprintable expressions explain why there is no value, and explicit
    //    UTF-8 literals render with their code units.
    let parity = resident_evals(
        15,
        &[
            "%time fprintf(stderr, \"timed-ok\\n\");",
            "((struct { int x; }){ 1 })",
            "u8\"A好\"",
        ],
    );
    assert!(
        parity.status.success(),
        "{}",
        String::from_utf8_lossy(&parity.stderr)
    );
    let stdout = String::from_utf8_lossy(&parity.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&parity.stderr);
    assert!(stderr.contains("timed-ok"), "{stderr}");
    assert!(stderr.contains("Wall time:"), "{stderr}");
    assert!(
        !stderr.contains("external side-effect call detected"),
        "resident %time emitted replay-only external side-effect warning:\n{stderr}"
    );
    assert!(
        stderr.contains("value category has no printer"),
        "resident mode missed unprintable value guidance:\n{stderr}"
    );
    assert!(
        stdout.contains("u8\"A好\"\ncode units: {0x41, 0xe5, 0xa5, 0xbd, 0x00}"),
        "resident mode did not render explicit UTF-8 array payload:\n{stdout}"
    );

    // 3. Replacing unused types, functions, and macros keeps `%src` free of
    //    duplicate definitions.
    let replaced = resident_evals(
        15,
        &[
            "struct Swap { int a; };",
            "struct Swap { int a; int b; };",
            "int f(int n) { return n + 1; }",
            "int f(int n) { return n + 2; }",
            "#define K 1",
            "#define K 2",
            "%src",
        ],
    );
    assert!(
        replaced.status.success(),
        "{}",
        String::from_utf8_lossy(&replaced.stderr)
    );
    let src = String::from_utf8_lossy(&replaced.stdout).replace("\r\n", "\n");
    assert_eq!(src.matches("struct Swap").count(), 1, "{src}");
    assert!(src.contains("int b;"), "{src}");
    assert_eq!(src.matches("int f(").count(), 1, "{src}");
    assert!(src.contains("n + 2"), "{src}");
    assert_eq!(src.matches("#define K").count(), 1, "{src}");
    assert!(src.contains("#define K 2"), "{src}");
}

#[cfg(windows)]
#[test]
fn resident_closes_dlls_before_removing_the_session_directory() {
    if !clang_repl_available() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let temp = root.path().join("session with spaces");
    std::fs::create_dir(&temp).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .env("TMP", &temp)
        .env("TEMP", &temp)
        .args([
            "--no-color",
            "--lang",
            "en",
            "--resident",
            "-e",
            "int n = 7;",
            "-e",
            "n",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "7\n");
    let remaining = std::fs::read_dir(&temp).unwrap().count();
    assert_eq!(remaining, 0, "resident session left temporary files behind");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_rejects_variable_length_arrays_and_busy_type_redefinition() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(15, &["int n = 3;", "int v[n];"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "expected VLA session variable to be rejected\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.contains("variable length array"), "{stderr}");
    assert!(
        !stderr.contains("cs_p") && !stderr.contains("cs_vla"),
        "generated names leaked into diagnostics: {stderr}"
    );

    // Pointers to variably-modified types are also rejected at session scope.
    let vm_output = resident_evals(15, &["int n = 3;", "int (*vp)[n];"]);
    let vm_stderr = String::from_utf8_lossy(&vm_output.stderr);
    assert!(
        !vm_output.status.success(),
        "expected variably-modified pointer session variable to be rejected\nstderr: {vm_stderr}"
    );
    assert!(
        vm_stderr.contains("variably modified") || vm_stderr.contains("variable length array"),
        "{vm_stderr}"
    );
    assert!(
        !vm_stderr.contains("cs_p") && !vm_stderr.contains("cs_vla"),
        "generated names leaked into diagnostics: {vm_stderr}"
    );

    let output = resident_evals(
        15,
        &[
            "struct Q { int a; };",
            "struct Q q = {7};",
            "struct Q { int a; int b; };",
        ],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("`Q` is still used"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(any(unix, windows))]
#[test]
fn resident_restores_state_after_a_crash_or_timeout() {
    if !clang_repl_available() {
        return;
    }
    // Windows process startup and compiler invocations can take longer on CI.
    let timeout = if cfg!(windows) { 8 } else { 2 };
    let output = resident_evals(
        timeout,
        &[
            "int keep = 11;",
            "int *p = 0;",
            "*p = 1;",
            "keep",
            "for (;;) {}",
            "keep + 1",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let crash = if cfg!(windows) {
        "access violation"
    } else {
        "segmentation fault"
    };
    assert!(stderr.contains(crash), "{stderr}");
    assert!(
        stderr.contains(&format!("killed after {timeout}s")),
        "{stderr}"
    );
    assert_eq!(stdout, "11\n12\n");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_reports_compile_errors_in_input_coordinates() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(15, &["int ok = 1;", "ok + missing"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("<input>:1:"), "{stderr}");
    assert!(stderr.contains("missing"), "{stderr}");
    assert!(!stderr.contains("cs_step"), "{stderr}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_probes_read_the_live_state_instead_of_replaying() {
    if !clang_repl_available() {
        return;
    }
    // `a == getpid()` is only true when the probe runs in the process that
    // executed `long a = getpid();`; a replayed program would be a new process.
    let (header, first, query) = if cfg!(windows) {
        (
            "#include <process.h>",
            "long a = _getpid();",
            "%bits (int)(a == _getpid())",
        )
    } else {
        (
            "#include <unistd.h>",
            "long a = getpid();",
            "%bits (int)(a == getpid())",
        )
    };
    let out = resident_stdout(&[
        header,
        first,
        "int x = 7;",
        "%type x",
        query,
        "%utf8 \"hi\"",
    ]);
    assert!(out.starts_with("int\n"), "{out}");
    assert!(
        out.contains("value: 1\n"),
        "probe did not see live state: {out}"
    );
    assert!(out.contains("code units: {0x68, 0x69, 0x00}"), "{out}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_time_and_timeit_use_the_live_session() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &["int n = 0;", "%time n = 5;", "n", "%timeit n++", "n > 100"],
    );
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Timing notes are diagnostics, so `-e` sends them to stderr.
    assert!(stderr.contains("Wall time:"), "{stderr}");
    assert!(stdout.contains("per loop"), "{stdout}");
    // %time commits the assignment; %timeit's iterations also persist.
    assert!(stdout.lines().any(|line| line == "5"), "{stdout}");
    assert!(stdout.trim_end().ends_with('1'), "{stdout}");
}

#[cfg(any(unix, windows))]
#[test]
fn resident_probes_report_errors_and_survive_crashes() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "int keep = 3;",
            "%type missing",
            "%bits *(int *)0",
            "keep + 1",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("4"),
        "state lost after a probe crash: {stdout}"
    );
    assert!(
        stdout.contains("missing") || stderr.contains("missing"),
        "{stdout}\n{stderr}"
    );
    assert!(
        !stderr.contains("cs_step") && !stderr.contains("cs_p"),
        "{stderr}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn resident_declarations_without_initializers_are_zeroed_and_quiet() {
    if !clang_repl_available() {
        return;
    }
    let output = resident_evals(
        15,
        &[
            "int i;",
            "int arr[3];",
            "struct S { int a; int b; } s;",
            "i",
            "arr",
            "s",
        ],
    );
    assert!(output.status.success());
    // No stray notes from generated copying code (`'i' declared here`).
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "0\n{0, 0, 0}\n{ .a = 0, .b = 0 }\n"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn resident_mode_only_allows_output() {
    if !clang_repl_available() {
        return;
    }
    // Output is fine, including to stderr and through fflush.
    let ok = resident_evals(
        15,
        &[
            "int x = 1;",
            "fprintf(stderr, \"note\\n\");",
            "fflush(stdout);",
            "x",
        ],
    );
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok.stdout), "1\n");

    for (code, call) in [
        ("FILE *f = fopen(\"/tmp/cs-never\", \"w\");", "fopen()"),
        ("int v; scanf(\"%d\", &v);", "scanf()"),
        ("int get(void) { return getchar(); }", "getchar()"),
        ("system(\"true\");", "system()"),
        ("%bits getc(stdin)", "getc()"),
    ] {
        let output = resident_evals(15, &[code]);
        assert!(!output.status.success(), "{code} was accepted");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("only allows output") && stderr.contains(call),
            "{code}: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn default_compiler_prefers_ftlc_falls_back_on_failure_and_skips_ftlc_for_resident() {
    use std::os::unix::fs::PermissionsExt;

    let real_cc = test_non_ftlc_compiler();
    let dir = tempfile::tempdir().unwrap();
    let fake_ftlc = dir.path().join("ftlc");
    std::fs::write(
        &fake_ftlc,
        r#"#!/bin/sh
if [ "${1:-}" = "--version" ]; then
    printf 'ftlc 0.4.28 (x64-linux)\n'
    exit 0
fi
for arg do
    shift
    [ "$arg" = "--all-warnings" ] && continue
    set -- "$@" "$arg"
done
exec "$C_SHELL_REAL_CC" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake_ftlc, std::fs::Permissions::from_mode(0o700)).unwrap();

    let path_env = match std::env::var_os("PATH") {
        Some(existing) => {
            let mut paths = vec![dir.path().to_path_buf()];
            paths.extend(std::env::split_paths(&existing));
            std::env::join_paths(paths).unwrap()
        }
        None => std::ffi::OsString::from(dir.path()),
    };

    // 1. Default replay mode prefers `ftlc` over `clang` and `gcc`.
    let default_replay = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .env_remove("CC")
        .env("PATH", &path_env)
        .env("C_SHELL_REAL_CC", &real_cc)
        .args(["--no-color", "--lang", "en", "-e", "%cc", "-e", "1 + 1"])
        .output()
        .unwrap();
    assert!(
        default_replay.status.success(),
        "{}",
        String::from_utf8_lossy(&default_replay.stderr)
    );
    let stdout = String::from_utf8_lossy(&default_replay.stdout);
    assert!(stdout.contains("ftlc 0.4.28 (x64-linux)"), "{stdout}");
    assert!(stdout.trim_end().ends_with("2"), "{stdout}");

    // 2. `--resident` uses `clang-repl` directly (ignoring `ftlc`) when available.
    if clang_repl_available() {
        let default_resident = Command::new(env!("CARGO_BIN_EXE_c-shell"))
            .env_remove("CC")
            .env("PATH", &path_env)
            .env("C_SHELL_REAL_CC", &real_cc)
            .args([
                "--no-color",
                "--lang",
                "en",
                "--resident",
                "-e",
                "%cc",
                "-e",
                "int x = 5;",
                "-e",
                "x + 1",
            ])
            .output()
            .unwrap();
        assert!(
            default_resident.status.success(),
            "{}",
            String::from_utf8_lossy(&default_resident.stderr)
        );
        let stdout = String::from_utf8_lossy(&default_resident.stdout);
        assert!(stdout.contains("clang-repl"), "{stdout}");
        assert!(!stdout.contains("ftlc"), "{stdout}");
        assert!(stdout.trim_end().ends_with("6"), "{stdout}");
    }

    // 3. Explicit `--resident --cc ftlc` fails cleanly with localized guidance
    // and never falls back to another compiler.
    for (lang, expected) in [
        ("en", "--resident requires clang-repl"),
        ("zh", "--resident 需要 clang-repl"),
    ] {
        let rejected = Command::new(env!("CARGO_BIN_EXE_c-shell"))
            .env_remove("CC")
            .env("PATH", &path_env)
            .env("C_SHELL_REAL_CC", &real_cc)
            .args([
                "--no-color",
                "--lang",
                lang,
                "--resident",
                "--cc",
                "ftlc",
                "-e",
                "1 + 1",
            ])
            .output()
            .unwrap();
        assert!(!rejected.status.success());
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(stderr.contains(expected), "{lang}: {stderr}");
    }

    // 4. `%cc ftlc` inside `--resident` is rejected without clearing the session.
    if clang_repl_available() {
        let switch_rejected = Command::new(env!("CARGO_BIN_EXE_c-shell"))
            .env_remove("CC")
            .env("PATH", &path_env)
            .env("C_SHELL_REAL_CC", &real_cc)
            .args([
                "--no-color",
                "--lang",
                "en",
                "--resident",
                "-e",
                "int keep = 9;",
                "-e",
                "%cc ftlc",
                "-e",
                "keep",
            ])
            .output()
            .unwrap();
        assert!(!switch_rejected.status.success());
        let stdout = String::from_utf8_lossy(&switch_rejected.stdout);
        let stderr = String::from_utf8_lossy(&switch_rejected.stderr);
        assert!(
            stderr.contains("--resident requires clang-repl"),
            "{stderr}"
        );
        assert_eq!(stdout, "9\n");
    }

    // 5. A broken `ftlc` on PATH falls back cleanly to clang/gcc in replay mode.
    std::fs::write(&fake_ftlc, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&fake_ftlc, std::fs::Permissions::from_mode(0o700)).unwrap();
    let fallback = Command::new(env!("CARGO_BIN_EXE_c-shell"))
        .env_remove("CC")
        .env("PATH", &path_env)
        .args(["--no-color", "--lang", "en", "-e", "%cc", "-e", "2 + 2"])
        .output()
        .unwrap();
    assert!(
        fallback.status.success(),
        "{}",
        String::from_utf8_lossy(&fallback.stderr)
    );
    let stdout = String::from_utf8_lossy(&fallback.stdout);
    assert!(!stdout.contains("ftlc"), "{stdout}");
    assert!(stdout.trim_end().ends_with("4"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn interactive_terminal_auto_aligns_braces_switch_cases_and_else() {
    // Strip ANSI CSI control sequences (e.g. reedline synchronized-update /
    // clear-to-EOL escapes) and CR while preserving all spaces and newlines.
    let plain_terminal_text = |bytes: &[u8]| {
        let s = String::from_utf8_lossy(bytes);
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            } else if ch != '\r' {
                out.push(ch);
            }
        }
        out
    };

    let mut command = Command::new(env!("CARGO_BIN_EXE_c-shell"));
    command.env("CC", test_compiler());
    let mut terminal = WebTerminal::start(&mut command);
    terminal.prompt(0, 1);

    // 1. Burst multiline function with auto-paired `{}` and collapsing `}`.
    let start = terminal.transcript.len();
    terminal.send(b"int add(int a, int b) {\rreturn a + b;\r}\r");
    terminal.until(start, "(added at file scope)");
    terminal.prompt(start, 2);
    let rendered = plain_terminal_text(&terminal.transcript[start..]);
    assert!(
        rendered.contains("In [1]: int add(int a, int b) {\n          return a + b;\n        }"),
        "closing brace did not align under `int`:\n{rendered:?}"
    );
    let start = terminal.evaluate("add(20, 22)", "Out[2]: 42");
    terminal.prompt(start, 3);

    // 2. Switch/case/default indentation and dedent in a single burst.
    let start = terminal.transcript.len();
    terminal.send(
        b"int sw(int x) {\rswitch (x) {\rcase 1:\rreturn 10;\rcase 2:\rreturn 20;\rdefault:\rreturn 0;\r}\r}\r",
    );
    terminal.until(start, "(added at file scope)");
    terminal.prompt(start, 4);
    let rendered = plain_terminal_text(&terminal.transcript[start..]);
    assert!(
        rendered.contains(
            "In [3]: int sw(int x) {\n          switch (x) {\n            case 1:\n              return 10;\n            case 2:\n              return 20;\n            default:\n              return 0;\n          }\n        }"
        ),
        "switch/case alignment mismatch:\n{rendered:?}"
    );
    let start = terminal.evaluate("sw(2)", "Out[4]: 20");
    terminal.prompt(start, 5);

    // 3. Allman-style `{` and `else` alignment.
    let start = terminal.transcript.len();
    terminal.send(b"int sign(int x)\r{\rif (x > 0)\rreturn 1;\r  else\rreturn -1;\r}\r");
    terminal.until(start, "(added at file scope)");
    terminal.prompt(start, 6);
    let rendered = plain_terminal_text(&terminal.transcript[start..]);
    assert!(
        rendered.contains(
            "In [5]: int sign(int x)\n        {\n          if (x > 0)\n            return 1;\n          else\n            return -1;\n        }"
        ),
        "Allman brace or else alignment mismatch:\n{rendered:?}"
    );
    let start = terminal.evaluate("sign(-5)", "Out[6]: -1");
    terminal.prompt(start, 7);

    // 4. Bracketed paste preserves custom indentation and trailing `}` without
    //    auto-pairing extra braces or adding staircase indentation.
    let start = terminal.transcript.len();
    terminal.send(b"\x1b[200~int pasted(int x) {\r    return x + 1; }\x1b[201~\r");
    terminal.until(start, "(added at file scope)");
    terminal.prompt(start, 8);
    let rendered = plain_terminal_text(&terminal.transcript[start..]);
    assert!(
        rendered.contains("In [7]: int pasted(int x) {\n            return x + 1; }"),
        "bracketed paste altered indentation or braces:\n{rendered:?}"
    );
    let start = terminal.evaluate("pasted(41)", "Out[8]: 42");
    terminal.prompt(start, 9);

    // 5. Tab completion opens TrackingMenu<IdeMenu>, Enter accepts the first
    //    match (CEditMode yields Enter while the menu is active), and a second
    //    Enter evaluates the completed expression.
    let start = terminal.transcript.len();
    terminal.send(b"int my_alpha = 7;\r");
    terminal.prompt(start, 10);
    let start = terminal.transcript.len();
    terminal.send(b"int my_apricot = 3;\r");
    terminal.prompt(start, 11);
    let start = terminal.transcript.len();
    terminal.send(b"my_a\t");
    terminal.until(start, "my_apricot");
    terminal.send(b"\r");
    terminal.until(start, "my_alpha");
    terminal.send(b"\r");
    terminal.until(start, "Out[11]: 7");
    terminal.prompt(start, 12);
}
