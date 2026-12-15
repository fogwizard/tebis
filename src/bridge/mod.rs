//! Per-message behavior: parse → execute → reply.

mod dingtalk_in;
pub mod handler;
pub mod session;
mod tts_validation;
pub mod typing;
pub mod voice_pref;

pub use dingtalk_in::RobotHandler;

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use handler::Response;
use session::SessionState;
use typing::TypingRegistry;
use voice_pref::VoicePref;

use crate::audio::AudioSubsystem;
use crate::dingtalk::Outbound;
use crate::metrics::Metrics;
use crate::mlx_serve;
use crate::platform::multiplexer::Mux;
use crate::sanitize;

pub struct HandlerContext {
    pub reply: Outbound,
    pub tmux: Arc<Mux>,
    pub session: Arc<SessionState>,
    pub started_at: Instant,
    pub metrics: Arc<Metrics>,
    /// Every spawn uses this so shutdown drains them.
    pub tracker: TaskTracker,
    pub shutdown: CancellationToken,
    pub audio: Option<Arc<AudioSubsystem>>,
    /// Required for runtime config writes (`/tts`, inspect Settings).
    pub env_file_path: Option<std::path::PathBuf>,
    pub typing: Arc<TypingRegistry>,
    /// Drives TTS for both sync replies and async hook replies.
    pub voice_pref: Arc<VoicePref>,
    /// Plain text with no `/target` is answered by mlx-serve when set.
    pub mlx: Option<Arc<mlx_serve::Client>>,
}

pub async fn handle_update(ctx: HandlerContext, staff_id: String, text: String) {
    let handler_start = Instant::now();
    ctx.metrics.record_update_received();

    // DingTalk has no typing API. The registry still caps in-flight work
    // so a late hook reply can cancel the previous turn's marker.
    ctx.typing
        .start(&ctx.tracker, &staff_id, SEND_TYPING_CAP, &ctx.shutdown);
    ctx.voice_pref.set(&staff_id, false);

    let cmd = handler::parse(&text);

    // Brief ack before a potentially slow mlx round-trip; final reply is one message.
    if let handler::Command::PlainText(_) = &cmd
        && ctx.session.target().is_none()
        && ctx.mlx.is_some()
        && let Err(e) = ctx.reply.send_plain("模型正在思考中").await
    {
        tracing::warn!(err = %e, "Failed to send mlx thinking status");
    }

    let response = if let handler::Command::Tts(verb) = cmd {
        handle_tts_command(&ctx, &verb)
    } else {
        let deps = handler::Deps {
            tmux: &ctx.tmux,
            session: &ctx.session,
            started_at: ctx.started_at,
            mlx: ctx.mlx.as_deref(),
        };
        handler::execute(cmd, &deps).await
    };

    match response {
        Response::Text(body) => {
            ctx.typing.cancel(&staff_id);
            let plain = strip_html_for_tts(&body);
            if let Err(e) = ctx.reply.send_plain(&plain).await {
                ctx.metrics.record_handler_error();
                tracing::error!(err = %e, "Failed to send response");
            }
        }
        Response::ReactSuccess => {
            ctx.typing.cancel(&staff_id);
            if let Err(e) = ctx.reply.send_plain("ok").await {
                ctx.metrics.record_handler_error();
                tracing::warn!(err = %e, "Failed to send acknowledgement");
            }
        }
        Response::Sent { session } => {
            // Agent sessions: the hook forwarder sends the reply. A shell
            // has nothing to push, so snapshot the pane instead. Ink TUIs
            // (Claude / Cursor Agent) are not that snapshot — a 600 ms
            // capture mid-turn looks truncated, and box-drawing chrome is
            // not a reply.
            if !ctx.session.replies_via_hooks(&session)
                && !foreground_is_agent_tui(&ctx, &session).await
            {
                reply_with_pane(&ctx, &staff_id, &session).await;
            }
        }
    }

    let duration_ms = u64::try_from(handler_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.metrics.record_handler_completed(duration_ms);
}

/// `/tts` verb dispatcher. Mutative verbs write env + trigger graceful restart.
/// Native backends are rejected on the wrong OS so users can't brick the config.
fn handle_tts_command(ctx: &HandlerContext, v: &handler::TtsVerb) -> Response {
    use handler::TtsVerb;
    use sanitize::escape_html;

    // `"none"` from the subsystem maps to `"off"` in user-facing copy.
    let current_label = match ctx.audio.as_ref().map(|a| a.tts_backend_kind()) {
        None | Some("none") => "off",
        Some(other) => other,
    };

    match v {
        TtsVerb::Status => {
            let mut options = String::from("  /tts off\n");
            #[cfg(target_os = "macos")]
            options.push_str("  /tts say\n");
            #[cfg(target_os = "windows")]
            options.push_str("  /tts winrt\n");
            options.push_str("  /tts kokoro-local\n  /tts kokoro-remote");
            let msg = format!(
                "TTS: <code>{}</code>\n\nPick one with:\n{options}",
                escape_html(current_label),
            );
            Response::Text(msg)
        }
        TtsVerb::Unknown(got) => {
            let msg = format!(
                "Unknown /tts argument: <code>{}</code>\n\nValid: off, say, winrt, kokoro-local, kokoro-remote, status.",
                escape_html(got),
            );
            Response::Text(msg)
        }
        #[cfg(not(target_os = "macos"))]
        TtsVerb::Say => Response::Text(
            "/tts say is macOS-only — try winrt on Windows, or kokoro-local/kokoro-remote."
                .to_string(),
        ),
        #[cfg(target_os = "macos")]
        TtsVerb::Say => switch_tts_backend(ctx, "say"),
        #[cfg(not(target_os = "windows"))]
        TtsVerb::WinRt => Response::Text(
            "/tts winrt is Windows-only — try say on macOS, or kokoro-local/kokoro-remote."
                .to_string(),
        ),
        #[cfg(target_os = "windows")]
        TtsVerb::WinRt => switch_tts_backend(ctx, "winrt"),
        TtsVerb::Off => switch_tts_backend(ctx, "none"),
        TtsVerb::KokoroLocal => switch_tts_backend(ctx, "kokoro-local"),
        TtsVerb::KokoroRemote => switch_tts_backend(ctx, "kokoro-remote"),
    }
}

/// Persist `TELEGRAM_TTS_BACKEND=<value>` and trigger a graceful restart. `kokoro-local`
/// also probes + writes `ORT_DYLIB_PATH` (ort's dyld search misses /opt/homebrew/lib).
fn switch_tts_backend(ctx: &HandlerContext, value: &str) -> Response {
    let Some(env_path) = ctx.env_file_path.as_ref() else {
        return Response::Text(format!(
            "Can't switch TTS at runtime: no env file path. \
             Start tebis from the directory that contains `env`, or set BRIDGE_ENV_FILE ({}).",
            platform_service_name(),
        ));
    };

    if value == "kokoro-remote"
        && let Err(msg) = tts_validation::validate_remote_tts_env(env_path)
    {
        return Response::Text(msg);
    }

    let mut updates: Vec<(&str, String)> = vec![("TELEGRAM_TTS_BACKEND", value.to_string())];
    if value == "kokoro-local" {
        match tts_validation::validate_kokoro_local_tts_env() {
            Ok(ort_path) => {
                updates.push(("ORT_DYLIB_PATH", ort_path.to_string_lossy().into_owned()))
            }
            Err(msg) => return Response::Text(msg),
        }
    }

    if let Err(e) = crate::env_file::upsert_keys(env_path, &updates) {
        ctx.metrics.record_handler_error();
        tracing::error!(err = %e, "/tts: env-file write failed");
        return Response::Text(
            "Failed to write env file — see server logs. TTS unchanged.".to_string(),
        );
    }

    // Best-effort stale cleanup; non-Kokoro paths ignore this key.
    if value != "kokoro-local"
        && let Err(e) = crate::env_file::remove_keys(env_path, &["ORT_DYLIB_PATH"])
    {
        tracing::warn!(err = %e, "/tts: failed to clear stale ORT_DYLIB_PATH");
    }

    tracing::warn!(
        new_backend = %value,
        path = %env_path.display(),
        "/tts: env updated, scheduling graceful restart"
    );
    crate::shutdown::schedule_graceful_restart(&ctx.shutdown);
    let msg = format!(
        "TTS → <code>{}</code>. Restarting in ~300 ms to apply.",
        sanitize::escape_html(value),
    );
    Response::Text(msg)
}

/// Strip `<pre>`/`<code>` wrappers and decode entities from `escape_html`. Sentinel-swap
/// `&amp;` to avoid double-decoding inputs like `&amp;lt;` (must stay `&lt;`, not `<`).
pub(crate) fn strip_html_for_tts(body: &str) -> String {
    let no_tags = body
        .replace("<pre>", "")
        .replace("</pre>", "")
        .replace("<code>", "")
        .replace("</code>", "")
        .replace("<b>", "")
        .replace("</b>", "")
        .replace("<i>", "")
        .replace("</i>", "");
    let step1 = no_tags.replace("&amp;", &AMP_SENTINEL.to_string());
    let step2 = step1
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    step2.replace(AMP_SENTINEL, "&")
}

const AMP_SENTINEL: char = '\u{0001}';

fn platform_service_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "launchd"
    }
    #[cfg(target_os = "linux")]
    {
        "systemd"
    }
    #[cfg(target_os = "windows")]
    {
        "Task Scheduler"
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        "your OS service manager"
    }
}

const SEND_TYPING_CAP: Duration = Duration::from_secs(45);

/// Shell needs a moment after Enter before `capture-pane` sees the output.
const PANE_SETTLE: Duration = Duration::from_millis(600);

async fn foreground_is_agent_tui(ctx: &HandlerContext, session: &str) -> bool {
    match ctx.tmux.foreground_command(session).await {
        Ok(cmd) => matches!(
            cmd.as_str(),
            "agent" | "cursor-agent" | "claude" | "claude-code"
        ),
        Err(e) => {
            tracing::debug!(err = %e, session, "foreground command probe failed");
            false
        }
    }
}

async fn reply_with_pane(ctx: &HandlerContext, staff_id: &str, session: &str) {
    tokio::time::sleep(PANE_SETTLE).await;
    let body = match ctx.tmux.capture_pane(session).await {
        Ok(text) => tail_plain(&text),
        Err(e) => format!("capture failed: {e}"),
    };
    ctx.typing.cancel(staff_id);
    if let Err(e) = ctx.reply.send_plain(&body).await {
        ctx.metrics.record_handler_error();
        tracing::error!(err = %e, session, "Failed to send pane");
    }
}

/// Keep the end of the pane. The latest prompt and command output sit there.
fn tail_plain(text: &str) -> String {
    const MAX: usize = 3500;
    let text = text.trim_end().replace('\r', "");
    if text.is_empty() {
        return "(pane is empty)".to_string();
    }
    if text.len() <= MAX {
        return text;
    }
    let start = text.floor_char_boundary(text.len() - MAX);
    let cut = text[start..].trim_start_matches(|c| c != '\n');
    let cut = cut.trim_start_matches('\n');
    format!("…\n{cut}")
}

#[cfg(test)]
mod strip_html_tests {
    use super::{strip_html_for_tts, tail_plain};

    #[test]
    fn tail_plain_keeps_short_panes_and_the_end_of_long_ones() {
        assert_eq!(tail_plain("  \n"), "(pane is empty)");
        assert_eq!(tail_plain("dir\r\nPS>"), "dir\nPS>");
        let long = format!("{}\nPROMPT", "x".repeat(4000));
        let tailed = tail_plain(&long);
        assert!(tailed.starts_with("…\n"));
        assert!(tailed.ends_with("PROMPT"));
        assert!(tailed.len() < 4000);
    }

    #[test]
    fn strips_pre_and_code_tags() {
        assert_eq!(strip_html_for_tts("<pre>hello</pre>"), "hello");
        assert_eq!(
            strip_html_for_tts("before <code>mid</code> after"),
            "before mid after"
        );
        assert_eq!(
            strip_html_for_tts("<i>[ask]</i>\nRun <b>this</b>"),
            "[ask]\nRun this"
        );
    }

    #[test]
    fn decodes_basic_entities() {
        assert_eq!(strip_html_for_tts("&lt;tag&gt;"), "<tag>");
        assert_eq!(strip_html_for_tts("&quot;quoted&quot;"), "\"quoted\"");
        assert_eq!(strip_html_for_tts("it&#39;s"), "it's");
        assert_eq!(strip_html_for_tts("a &amp; b"), "a & b");
    }

    #[test]
    fn amp_decoded_last_avoids_double_decode() {
        assert_eq!(strip_html_for_tts("&amp;lt;"), "&lt;");
        assert_eq!(strip_html_for_tts("&amp;amp;"), "&amp;");
    }

    #[test]
    fn handles_empty_and_unescaped() {
        assert_eq!(strip_html_for_tts(""), "");
        assert_eq!(
            strip_html_for_tts("plain text with & and < intact"),
            "plain text with & and < intact"
        );
    }

    #[test]
    fn escape_then_strip_is_identity() {
        for input in [
            "plain",
            "a & b",
            "1 < 2 > 0",
            "\"quote\" and 'apos'",
            "mixed & < > \" ' all",
            "",
            "long-ish text with multiple & characters & repeats",
        ] {
            let escaped = crate::sanitize::escape_html(input);
            let round = strip_html_for_tts(&escaped);
            assert_eq!(round, input, "round-trip failed for {input:?}");
        }
    }

    #[test]
    fn wrapped_body_roundtrips_to_original() {
        for raw in [
            "a & b",
            "error: 1 < 2",
            "multi\nline\npayload",
            "\"quoted\" & 'apos'",
        ] {
            let escaped = crate::sanitize::escape_html(raw);
            let wrapped = format!("<pre>{escaped}</pre>");
            let spoken = strip_html_for_tts(&wrapped);
            assert_eq!(spoken, raw, "pre-wrapper roundtrip failed for {raw:?}");

            let code_wrapped = format!("prefix <code>{escaped}</code> suffix");
            let spoken = strip_html_for_tts(&code_wrapped);
            assert_eq!(
                spoken,
                format!("prefix {raw} suffix"),
                "code-wrapper roundtrip failed for {raw:?}"
            );
        }
    }
}
