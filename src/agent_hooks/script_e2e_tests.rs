//! E2E tests for embedded hook scripts — catch Claude/Copilot payload
//! schema drift. Skip when `bash`/`jq`/`nc` aren't on PATH.
//!
//! Unix-only: exercises the `.sh` hooks against a `UnixListener` fake
//! bridge. The Phase-2 `.ps1` hooks get their own e2e module running
//! against a `NamedPipeServer` fake.

#![cfg(all(test, unix))]

use std::io::Write as _;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::test_support::with_scratch_data_home;
use super::{AgentKind, materialize};

fn shell_tools_available() -> bool {
    ["bash", "jq", "nc"].iter().all(|tool| {
        Command::new("which")
            .arg(tool)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Blocking UDS listener — accept one connection, read one line.
struct FakeBridge {
    path: PathBuf,
    listener: UnixListener,
}

impl FakeBridge {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("tebis-e2e-{tag}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind fake bridge");
        listener.set_nonblocking(false).expect("blocking listener");
        Self { path, listener }
    }

    /// Accept one connection, read one line, 5s timeout.
    fn receive(&self) -> String {
        use std::io::{BufRead, BufReader};
        let listener = self.listener.try_clone().expect("clone listener");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream);
            let mut buf = String::new();
            let _ = reader.read_line(&mut buf);
            let _ = tx.send(buf);
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("FakeBridge: no payload arrived within 5s")
    }
}

impl Drop for FakeBridge {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Spawn `bash <script>` with socket + fixture. Asserts fail-open (exit 0).
fn run_hook(script: &std::path::Path, socket: &std::path::Path, stdin_fixture: &str) {
    let mut child = Command::new("bash")
        .arg(script)
        .env("NOTIFY_SOCKET_PATH", socket)
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn bash");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(stdin_fixture.as_bytes())
        .expect("write stdin");
    drop(child.stdin.take());
    let status = child.wait().expect("wait bash");
    assert!(
        status.success(),
        "hook script exited non-zero (fail-open violated): {status:?}"
    );
}

fn parse_forwarded(line: &str) -> (String, String) {
    let v: serde_json::Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|e| panic!("bridge received non-JSON line: {line:?} ({e})"));
    let kind = v["kind"].as_str().unwrap_or("").to_string();
    let text = v["text"].as_str().unwrap_or("").to_string();
    (kind, text)
}

#[test]
fn claude_notification_forwards_message_with_kind_tag() {
    if !shell_tools_available() {
        eprintln!("skipping: bash/jq/nc not on PATH");
        return;
    }
    with_scratch_data_home("claude_notification", || {
        let script = materialize(AgentKind::Claude).expect("materialize");
        let bridge = FakeBridge::new("claude-notification");
        let fixture = r#"{"hook_event_name":"Notification","message":"Claude needs permission to edit /tmp/x","notification_type":"permission_prompt","cwd":"/tmp","session_id":"s123"}"#;
        run_hook(&script, &bridge.path, fixture);
        let line = bridge.receive();
        let (kind, text) = parse_forwarded(&line);
        assert_eq!(kind, "permission_prompt");
        assert!(
            text.contains("needs permission"),
            "unexpected text: {text:?}"
        );
    });
}

#[test]
fn claude_session_events_are_not_dispatched() {
    // SessionStart/End fall through to `*)` no-op arm even if hand-installed.
    if !shell_tools_available() {
        eprintln!("skipping: bash/jq/nc not on PATH");
        return;
    }
    with_scratch_data_home("claude_session_events_skipped", || {
        let script = materialize(AgentKind::Claude).expect("materialize");
        let bridge = FakeBridge::new("claude-session-events-skipped");
        for evt in ["SessionStart", "SessionEnd"] {
            let fixture = format!(
                r#"{{"hook_event_name":"{evt}","source":"startup","reason":"logout","cwd":"/tmp","session_id":"s"}}"#
            );
            run_hook(&script, &bridge.path, &fixture);
        }
        let listener = bridge.listener.try_clone().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            listener.accept().is_err(),
            "expected no socket traffic — session_* events are not handled"
        );
    });
}

#[test]
fn claude_user_prompt_submit_writes_hookspecificoutput_stdout() {
    // This event's contract is stdout, not socket.
    if !shell_tools_available() {
        eprintln!("skipping: bash/jq/nc not on PATH");
        return;
    }
    with_scratch_data_home("claude_user_prompt", || {
        let script = materialize(AgentKind::Claude).expect("materialize");
        let fixture = r#"{"hook_event_name":"UserPromptSubmit","prompt":"hello","cwd":"/tmp","session_id":"s1"}"#;
        let mut child = Command::new("bash")
            .arg(&script)
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn bash");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(fixture.as_bytes())
            .expect("write stdin");
        drop(child.stdin.take());
        let out = child.wait_with_output().expect("wait bash");
        assert!(out.status.success());
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("UserPromptSubmit stdout not JSON: {e}"));
        assert_eq!(
            v["hookSpecificOutput"]["hookEventName"].as_str(),
            Some("UserPromptSubmit")
        );
        assert!(
            v["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap_or("")
                .contains("summary"),
            "additionalContext should mention summary: {v}"
        );
    });
}

#[test]
fn agent_stop_forwards_text_cached_by_after_agent_response() {
    if !shell_tools_available() {
        eprintln!("skipping: bash/jq/nc not on PATH");
        return;
    }
    with_scratch_data_home("agent_stop", || {
        let script = materialize(AgentKind::Agent).expect("materialize");
        let bridge = FakeBridge::new("agent-stop");
        let cache = std::env::temp_dir().join(format!(
            "tebis-agent-text-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&cache);
        std::fs::create_dir_all(&cache).unwrap();

        let response = r#"{"hook_event_name":"afterAgentResponse","conversation_id":"conv-1","generation_id":"gen-1","text":"shipped the parser","workspace_roots":["/tmp/proj"]}"#;
        run_hook_with_text_dir(&script, &bridge.path, &cache, response);

        let listener = bridge.listener.try_clone().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            listener.accept().is_err(),
            "afterAgentResponse only caches text; stop delivers it"
        );

        let stop = r#"{"hook_event_name":"stop","conversation_id":"conv-1","generation_id":"gen-1","status":"completed","session_id":"conv-1","workspace_roots":["/tmp/proj"]}"#;
        run_hook_with_text_dir(&script, &bridge.path, &cache, stop);
        let line = bridge.receive();
        let (kind, text) = parse_forwarded(&line);
        assert_eq!(kind, "stop");
        assert_eq!(text, "shipped the parser");
        let _ = std::fs::remove_dir_all(&cache);
    });
}

#[test]
fn agent_before_submit_forwards_thinking() {
    if !shell_tools_available() {
        eprintln!("skipping: bash/jq/nc not on PATH");
        return;
    }
    with_scratch_data_home("agent_start", || {
        let script = materialize(AgentKind::Agent).expect("materialize");
        let bridge = FakeBridge::new("agent-start");
        let cache = std::env::temp_dir().join(format!(
            "tebis-agent-start-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let fixture = r#"{"hook_event_name":"beforeSubmitPrompt","prompt":"你好","cwd":"/home/fog/frigate","conversation_id":"c"}"#;
        run_hook_with_text_dir(&script, &bridge.path, &cache, fixture);
        let line = bridge.receive();
        let (kind, text) = parse_forwarded(&line);
        assert_eq!(kind, "start");
        assert_eq!(text, "模型正在思考中");
    });
}

#[test]
fn agent_before_shell_forwards_the_command() {
    if !shell_tools_available() {
        eprintln!("skipping: bash/jq/nc not on PATH");
        return;
    }
    with_scratch_data_home("agent_shell", || {
        let script = materialize(AgentKind::Agent).expect("materialize");
        let bridge = FakeBridge::new("agent-shell");
        let cache = std::env::temp_dir().join(format!(
            "tebis-agent-shell-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let fixture = r#"{"hook_event_name":"beforeShellExecution","command":"sqlite3 data/vigil.db .tables","cwd":"/home/fog/frigate","conversation_id":"c"}"#;
        run_hook_with_text_dir(&script, &bridge.path, &cache, fixture);
        let line = bridge.receive();
        let (kind, text) = parse_forwarded(&line);
        assert_eq!(kind, "permission_prompt");
        assert!(text.contains("sqlite3 data/vigil.db .tables"), "{text}");
        assert!(text.contains("回复 y"), "{text}");
    });
}

fn run_hook_with_text_dir(
    script: &std::path::Path,
    socket: &std::path::Path,
    text_dir: &std::path::Path,
    stdin_fixture: &str,
) {
    let mut child = Command::new("bash")
        .arg(script)
        .env("NOTIFY_SOCKET_PATH", socket)
        .env("TEBIS_AGENT_TEXT_DIR", text_dir)
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn bash");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(stdin_fixture.as_bytes())
        .expect("write stdin");
    drop(child.stdin.take());
    let status = child.wait().expect("wait bash");
    assert!(status.success(), "hook script exited non-zero: {status:?}");
}
