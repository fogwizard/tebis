//! Env → `Config`. Each subsystem owns its own config struct; this module
//! just maps env vars onto them.

use anyhow::{Context, Result, bail};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::agent_hooks::HooksMode;
use crate::audio::AudioConfig;
use crate::audio::stt::SttConfig;
use crate::audio::tts::{BackendConfig as TtsBackendConfig, TtsConfig};
use crate::bridge::session::AutostartConfig;
use crate::env_file;
use crate::mlx_serve::MlxServeConfig;
use crate::notify::NotifyConfig;
use crate::platform::multiplexer::is_valid_session_name;

pub struct Config {
    pub client_id: Arc<str>,
    pub client_secret: Arc<str>,
    pub app_id: Arc<str>,
    pub robot_name: Arc<str>,
    /// Empty until the operator locks the bot to their DingTalk staff id.
    pub allowed_staff_id: Option<Arc<str>>,
    pub allowed_sessions: Vec<String>,
    pub poll_timeout: u32,
    pub submit_gap_ms: u32,
    pub notify: Option<NotifyConfig>,
    pub autostart: Option<AutostartConfig>,
    pub hooks_mode: HooksMode,
    pub audio: AudioConfig,
    /// When set, plain text with no `/target` goes to mlx-serve instead of tmux.
    pub mlx_serve: Option<MlxServeConfig>,
}

fn parse_toggle_env(key: &str, default: bool) -> Result<bool> {
    let raw = env::var(key).unwrap_or_default();
    env_file::parse_toggle(&raw)
        .map(|v| v.unwrap_or(default))
        .with_context(|| format!("parsing {key}"))
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let client_id =
            env::var("DINGTALK_CLIENT_ID").context("DINGTALK_CLIENT_ID env var not set")?;
        if client_id.is_empty() || client_id.chars().any(char::is_whitespace) {
            bail!("DINGTALK_CLIENT_ID must be a non-empty id with no whitespace");
        }
        let client_secret =
            env::var("DINGTALK_CLIENT_SECRET").context("DINGTALK_CLIENT_SECRET env var not set")?;
        if client_secret.len() < 8 || client_secret.chars().any(char::is_whitespace) {
            bail!("DINGTALK_CLIENT_SECRET is missing or malformed");
        }
        let app_id = env::var("DINGTALK_APP_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(unset)".to_string());
        let robot_name = env::var("DINGTALK_ROBOT_NAME")
            .unwrap_or_else(|_| crate::dingtalk::DEFAULT_ROBOT_NAME.to_string());
        if robot_name.is_empty() || robot_name.chars().any(char::is_whitespace) {
            bail!("DINGTALK_ROBOT_NAME must be a single token");
        }
        let allowed_staff_id = match env::var("DINGTALK_ALLOWED_STAFF_ID") {
            Ok(s) if !s.trim().is_empty() => {
                let s = s.trim().to_string();
                if s.chars().any(char::is_whitespace) || s.len() > 128 {
                    bail!("DINGTALK_ALLOWED_STAFF_ID must be one id, at most 128 chars");
                }
                Some(Arc::<str>::from(s))
            }
            _ => None,
        };

        // Empty → permissive mode.
        let allowed_sessions: Vec<String> = env::var("TELEGRAM_ALLOWED_SESSIONS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        for name in &allowed_sessions {
            if !is_valid_session_name(name) {
                bail!(
                    "TELEGRAM_ALLOWED_SESSIONS contains invalid name '{name}' — \
                     only [A-Za-z0-9._-], 1 to 64 chars allowed"
                );
            }
        }

        let poll_timeout: u32 = env::var("TELEGRAM_POLL_TIMEOUT")
            .unwrap_or_else(|_| "30".to_string())
            .parse()
            .context("TELEGRAM_POLL_TIMEOUT must be a valid integer")?;
        if !(1..=900).contains(&poll_timeout) {
            bail!("TELEGRAM_POLL_TIMEOUT must be between 1 and 900 (0 busy-loops)");
        }

        let submit_gap_ms: u32 = env::var("TELEGRAM_SUBMIT_GAP_MS")
            .unwrap_or_else(|_| "300".to_string())
            .parse()
            .context("TELEGRAM_SUBMIT_GAP_MS must be a valid integer")?;
        if !(50..=5000).contains(&submit_gap_ms) {
            bail!("TELEGRAM_SUBMIT_GAP_MS must be between 50 and 5000");
        }

        let notify = load_notify_config(allowed_staff_id.as_deref())?;
        let autostart = load_autostart_config(&allowed_sessions)?;
        let hooks_mode =
            HooksMode::from_env_str(&env::var("TELEGRAM_HOOKS_MODE").unwrap_or_default())
                .context("TELEGRAM_HOOKS_MODE")?;
        let audio = load_audio_config()?;
        let mlx_serve = load_mlx_serve_config()?;

        Ok(Self {
            client_id: Arc::from(client_id),
            client_secret: Arc::from(client_secret),
            app_id: Arc::from(app_id),
            robot_name: Arc::from(robot_name),
            allowed_staff_id,
            allowed_sessions,
            poll_timeout,
            submit_gap_ms,
            notify,
            autostart,
            hooks_mode,
            audio,
            mlx_serve,
        })
    }
}

fn load_mlx_serve_config() -> Result<Option<MlxServeConfig>> {
    // Default on: plain DingTalk text hits the LAN mlx-serve node. Set
    // MLX_SERVE=off to restore the old "autostart / default tmux target" path.
    if !parse_toggle_env("MLX_SERVE", true)? {
        return Ok(None);
    }
    let base_url = env::var("MLX_SERVE_URL")
        .unwrap_or_else(|_| "http://192.168.124.16:11234".to_string())
        .trim()
        .to_string();
    if base_url.is_empty() {
        bail!("MLX_SERVE_URL must not be empty");
    }
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        bail!("MLX_SERVE_URL must start with http:// or https://");
    }
    let model = env::var("MLX_SERVE_MODEL")
        .unwrap_or_else(|_| "Qwen3-Coder-Next-8bit".to_string())
        .trim()
        .to_string();
    if model.is_empty() {
        bail!("MLX_SERVE_MODEL must not be empty");
    }
    let api_key = env::var("MLX_SERVE_API_KEY")
        .or_else(|_| env::var("ANTHROPIC_API_KEY"))
        .unwrap_or_else(|_| "mlx-local".to_string());
    // Keep the default modest — long budgets make short chats feel slow
    // even when the model would have stopped earlier on some servers.
    let max_tokens: u32 = env::var("MLX_SERVE_MAX_TOKENS")
        .unwrap_or_else(|_| "1024".to_string())
        .parse()
        .context("MLX_SERVE_MAX_TOKENS must be a valid integer")?;
    if !(16..=8192).contains(&max_tokens) {
        bail!("MLX_SERVE_MAX_TOKENS must be between 16 and 8192");
    }
    let timeout_sec: u64 = env::var("MLX_SERVE_TIMEOUT_SEC")
        .unwrap_or_else(|_| "180".to_string())
        .parse()
        .context("MLX_SERVE_TIMEOUT_SEC must be a valid integer")?;
    if !(5..=600).contains(&timeout_sec) {
        bail!("MLX_SERVE_TIMEOUT_SEC must be between 5 and 600");
    }
    Ok(Some(MlxServeConfig {
        base_url,
        model,
        api_key,
        max_tokens,
        timeout: std::time::Duration::from_secs(timeout_sec),
    }))
}

fn load_audio_config() -> Result<AudioConfig> {
    let stt = load_stt_config()?;
    let tts = load_tts_config()?;
    Ok(AudioConfig { stt, tts })
}

fn load_tts_config() -> Result<Option<TtsConfig>> {
    let backend_raw = env::var("TELEGRAM_TTS_BACKEND").ok();
    let legacy_on = parse_toggle_env("TELEGRAM_TTS", false)?;

    let backend_kind = match backend_raw.as_deref().map(str::trim) {
        Some("") | None => {
            if !legacy_on {
                return Ok(None);
            }
            // Legacy `TELEGRAM_TTS=on` with no explicit backend → pick the
            // OS-native default. macOS → say, Windows → winrt, Linux →
            // error (user must pick kokoro-local/remote explicitly).
            match crate::platform::tts_support::native_tts_kind() {
                Some(k) => {
                    tracing::warn!(
                        backend = k.kind_str(),
                        "TELEGRAM_TTS=on without TELEGRAM_TTS_BACKEND is legacy config; \
                         defaulting to the OS-native TTS backend. Set TELEGRAM_TTS_BACKEND \
                         explicitly to silence this."
                    );
                    k.kind_str().to_string()
                }
                None => bail!(
                    "TELEGRAM_TTS=on with no TELEGRAM_TTS_BACKEND — \
                     set TELEGRAM_TTS_BACKEND to one of \
                     say (macOS), winrt (Windows), kokoro-local, kokoro-remote, or none"
                ),
            }
        }
        Some(s) => s.to_ascii_lowercase(),
    };

    if matches!(backend_kind.as_str(), "none" | "off" | "false" | "0") {
        return Ok(None);
    }

    let respond_to_all = parse_toggle_env("TELEGRAM_TTS_RESPOND_TO_ALL", false)?;

    let backend = match backend_kind.as_str() {
        "say" => {
            #[cfg(not(target_os = "macos"))]
            {
                bail!(
                    "TELEGRAM_TTS_BACKEND=say is macOS-only — \
                     use winrt (Windows), kokoro-local, or kokoro-remote on this platform"
                );
            }
            #[cfg(target_os = "macos")]
            {
                let voice =
                    env::var("TELEGRAM_TTS_VOICE").unwrap_or_else(|_| "Samantha".to_string());
                TtsBackendConfig::Say { voice }
            }
        }
        "sapi" | "windows" => {
            bail!(
                "TELEGRAM_TTS_BACKEND={backend_kind} is not supported — \
                 use TELEGRAM_TTS_BACKEND=winrt for Windows built-in TTS"
            );
        }
        "winrt" => {
            #[cfg(not(target_os = "windows"))]
            {
                bail!(
                    "TELEGRAM_TTS_BACKEND=winrt is Windows-only — \
                     use say (macOS), kokoro-local, or kokoro-remote on this platform"
                );
            }
            #[cfg(target_os = "windows")]
            {
                // Empty voice = "system default". Users set a substring
                // like "Zira" or "David" for a specific voice.
                let voice = env::var("TELEGRAM_TTS_VOICE").unwrap_or_default();
                TtsBackendConfig::WinRt { voice }
            }
        }
        "kokoro-local" | "kokoro_local" | "local" => {
            let voice = env::var("TELEGRAM_TTS_VOICE").unwrap_or_else(|_| "af_sarah".to_string());
            ensure_safe_voice_name(&voice)?;
            let model = env::var("TELEGRAM_TTS_MODEL").ok().unwrap_or_else(|| {
                crate::audio::manifest::get()
                    .default_tts_model()
                    .unwrap_or("kokoro-v1.0")
                    .to_string()
            });
            TtsBackendConfig::KokoroLocal { model, voice }
        }
        "kokoro-remote" | "kokoro_remote" | "remote" => {
            let url = env::var("TELEGRAM_TTS_REMOTE_URL")
                .context("TELEGRAM_TTS_BACKEND=remote requires TELEGRAM_TTS_REMOTE_URL")?;
            if url.trim().is_empty() {
                bail!("TELEGRAM_TTS_REMOTE_URL must not be empty");
            }
            let allow_http = parse_toggle_env("TELEGRAM_TTS_REMOTE_ALLOW_HTTP", false)?;
            let lower = url.trim().to_ascii_lowercase();
            let is_https = lower.starts_with("https://");
            let is_allowed_http = allow_http && lower.starts_with("http://");
            if !is_https && !is_allowed_http {
                bail!(
                    "TELEGRAM_TTS_REMOTE_URL must start with https:// \
                     (set TELEGRAM_TTS_REMOTE_ALLOW_HTTP=true to allow http:// for LAN)"
                );
            }
            let api_key = env::var("TELEGRAM_TTS_REMOTE_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .map(Arc::<str>::from);
            let model =
                env::var("TELEGRAM_TTS_REMOTE_MODEL").unwrap_or_else(|_| "kokoro".to_string());
            let voice = env::var("TELEGRAM_TTS_VOICE").unwrap_or_else(|_| "af_sarah".to_string());
            let timeout_sec: u32 = env::var("TELEGRAM_TTS_REMOTE_TIMEOUT_SEC")
                .unwrap_or_else(|_| "10".to_string())
                .parse()
                .context("TELEGRAM_TTS_REMOTE_TIMEOUT_SEC must be a positive integer")?;
            if !(1..=300).contains(&timeout_sec) {
                bail!("TELEGRAM_TTS_REMOTE_TIMEOUT_SEC must be between 1 and 300");
            }
            TtsBackendConfig::Remote {
                url: url.trim().to_string(),
                api_key,
                model,
                voice,
                timeout_sec,
            }
        }
        other => bail!(
            "TELEGRAM_TTS_BACKEND must be one of: \
             say, winrt, kokoro-local, kokoro-remote, none (got '{other}')"
        ),
    };

    Ok(Some(TtsConfig {
        backend,
        respond_to_all,
    }))
}

fn load_stt_config() -> Result<Option<SttConfig>> {
    if !parse_toggle_env("TELEGRAM_STT", false)? {
        return Ok(None);
    }

    let default_model = crate::audio::manifest::get()
        .default_stt_model()
        .context("resolving default STT model from manifest")?
        .to_string();
    let model = env::var("TELEGRAM_STT_MODEL").unwrap_or(default_model);

    let language = env::var("TELEGRAM_STT_LANGUAGE").unwrap_or_else(|_| "en".to_string());

    let max_duration_sec: u32 = env::var("TELEGRAM_STT_MAX_DURATION_SEC")
        .unwrap_or_else(|_| "120".to_string())
        .parse()
        .context("TELEGRAM_STT_MAX_DURATION_SEC must be a positive integer")?;
    if !(1..=900).contains(&max_duration_sec) {
        bail!("TELEGRAM_STT_MAX_DURATION_SEC must be between 1 and 900");
    }

    let max_bytes: u32 = env::var("TELEGRAM_STT_MAX_BYTES")
        .unwrap_or_else(|_| "20971520".to_string()) // 20 MB
        .parse()
        .context("TELEGRAM_STT_MAX_BYTES must be a non-negative integer")?;
    if !(65_536..=52_428_800).contains(&max_bytes) {
        bail!("TELEGRAM_STT_MAX_BYTES must be between 65536 and 52428800 (64 KiB to 50 MiB)");
    }

    let threads: u32 = match env::var("TELEGRAM_STT_THREADS")
        .unwrap_or_else(|_| "auto".to_string())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "auto" | "" => default_threads(),
        s => s
            .parse()
            .context("TELEGRAM_STT_THREADS must be 'auto' or a positive integer")?,
    };
    if !(1..=32).contains(&threads) {
        bail!("TELEGRAM_STT_THREADS must be between 1 and 32");
    }

    Ok(Some(SttConfig {
        model,
        language,
        max_duration_sec,
        max_bytes,
        threads,
    }))
}

/// Half of logical CPUs clamped to `[2, 8]`. Whisper scales to ~8 threads
/// on small models; past that it's contention.
fn default_threads() -> u32 {
    let total = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    let half = (total / 2).clamp(2, 8);
    u32::try_from(half).unwrap_or(4)
}

/// All three env vars must be set together — a partial triple is an error,
/// not a silent fallback.
fn load_autostart_config(allowed_sessions: &[String]) -> Result<Option<AutostartConfig>> {
    let session = env::var("TELEGRAM_AUTOSTART_SESSION").ok();
    let dir = env::var("TELEGRAM_AUTOSTART_DIR").ok();
    let command = env::var("TELEGRAM_AUTOSTART_COMMAND").ok();

    match (session, dir, command) {
        (None, None, None) => Ok(None),
        (Some(session), Some(dir), Some(command))
            if !session.is_empty() && !dir.is_empty() && !command.is_empty() =>
        {
            if !is_valid_session_name(&session) {
                bail!(
                    "TELEGRAM_AUTOSTART_SESSION '{session}' is invalid — \
                     only [A-Za-z0-9._-], 1 to 64 chars allowed"
                );
            }
            if !allowed_sessions.is_empty() && !allowed_sessions.iter().any(|s| s == &session) {
                bail!(
                    "TELEGRAM_AUTOSTART_SESSION '{session}' must be in TELEGRAM_ALLOWED_SESSIONS"
                );
            }
            reject_control_chars(&dir, "TELEGRAM_AUTOSTART_DIR")?;
            reject_control_chars(&command, "TELEGRAM_AUTOSTART_COMMAND")?;
            // Fail-fast so the first plain-text message doesn't hit an
            // opaque "can't cd" error deep inside multiplexer spawn.
            if !std::path::Path::new(&dir).is_dir() {
                bail!("TELEGRAM_AUTOSTART_DIR '{dir}' does not exist or is not a directory");
            }
            let tui_boot_delay_ms: u64 = env::var("TELEGRAM_TUI_BOOT_DELAY_MS")
                .unwrap_or_else(|_| "3000".to_string())
                .parse()
                .context("TELEGRAM_TUI_BOOT_DELAY_MS must be a valid integer")?;
            if !(0..=30_000).contains(&tui_boot_delay_ms) {
                bail!("TELEGRAM_TUI_BOOT_DELAY_MS must be between 0 and 30000");
            }
            Ok(Some(AutostartConfig {
                session,
                dir,
                command,
                tui_boot_delay: std::time::Duration::from_millis(tui_boot_delay_ms),
            }))
        }
        _ => bail!(
            "TELEGRAM_AUTOSTART_{{SESSION,DIR,COMMAND}} must all be set together, or all unset"
        ),
    }
}

/// Reject control chars in multiplexer argv — tmux/psmux would reject them too, but
/// catching it at config load gives a clearer error.
fn reject_control_chars(value: &str, name: &str) -> Result<()> {
    if let Some(bad) = value.chars().find(|c| c.is_control()) {
        bail!(
            "{name} contains a control character (U+{:04X}); multiplexer argv values must be printable",
            bad as u32
        );
    }
    Ok(())
}

/// Defensive `[A-Za-z0-9._-]{1,64}` check — Kokoro builds the voice path as
/// `voices_dir.join(format!("{voice}.bin"))`, so `/` or `..` would be path-traversal.
fn ensure_safe_voice_name(voice: &str) -> Result<()> {
    if voice.is_empty() || voice.len() > 64 {
        bail!(
            "TELEGRAM_TTS_VOICE must be 1 to 64 chars (got {})",
            voice.len()
        );
    }
    if !voice
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!(
            "TELEGRAM_TTS_VOICE '{voice}' contains disallowed characters — \
             use [A-Za-z0-9._-] only"
        );
    }
    Ok(())
}

/// Outbound-notify listener; `NOTIFY_CHAT_ID` defaults to the authorized user so
/// hooks forward to the sender. Opt out with `TELEGRAM_NOTIFY=off`.
fn load_notify_config(allowed_staff_id: Option<&str>) -> Result<Option<NotifyConfig>> {
    if !parse_toggle_env("TELEGRAM_NOTIFY", true)? {
        return Ok(None);
    }

    let chat_id = match env::var("NOTIFY_CHAT_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        Some(s) => s.trim().to_string(),
        None => match allowed_staff_id {
            Some(s) if !s.is_empty() => s.to_string(),
            // No staff id yet — hook listener stays off until the bot is locked.
            _ => return Ok(None),
        },
    };

    let socket_path = env::var("NOTIFY_SOCKET_PATH")
        .map(PathBuf::from)
        .ok()
        .or_else(default_socket_path)
        .context(
            "Unable to determine notify socket path: set NOTIFY_SOCKET_PATH \
             or ensure XDG_RUNTIME_DIR is set",
        )?;

    Ok(Some(NotifyConfig {
        socket_path,
        chat_id,
    }))
}

/// Load `KEY=VALUE` env file without overriding already-set vars (`systemd`
/// `EnvironmentFile=` / launchd `source` keep precedence).
///
/// # Safety
///
/// Must be called **before** any tokio runtime or extra thread starts —
/// `std::env::set_var` is sound under edition 2024 only when no other
/// thread can observe the write.
pub unsafe fn load_env_file(path: &Path) -> Result<()> {
    let content =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    for line in content.lines() {
        let Some((key, value)) = env_file::parse_kv_line(line) else {
            continue;
        };
        if env::var_os(key).is_some() {
            continue;
        }
        // SAFETY: precondition forwarded from our `unsafe` signature — caller
        // guarantees no threads are running.
        unsafe {
            env::set_var(key, value);
        }
    }
    Ok(())
}

/// Default listener address — see
/// [`crate::platform::paths::notify_address`] for per-OS shape.
/// Unix: UDS path; Windows: `\\.\pipe\…` name (carried as `PathBuf`
/// for shape compatibility with the Unix branch — the listener
/// interprets it per-OS).
fn default_socket_path() -> Option<PathBuf> {
    crate::platform::paths::notify_address().ok()
}
