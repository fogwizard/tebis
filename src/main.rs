//! Process entry point — argv dispatch + foreground run loop.

use anyhow::{Context, Result};
use std::env;
use std::process;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing_subscriber::EnvFilter;

use std::sync::atomic::{AtomicBool, Ordering};
use tebis::bridge::session;
use tebis::platform::multiplexer as mux;
use tebis::platform::signal::shutdown_signal;

use tebis::{audio, bridge, config, hooks_cli, inspect, lockfile, metrics, notify, service, setup};

const HELP: &str = "\
tebis - DingTalk to local terminal bridge

Usage:
  tebis                 Run in foreground (auto-loads the per-user env file).
  tebis setup           Interactive first-run config wizard.
  tebis install         Install as a background service (launchd / systemd user).
  tebis uninstall [--purge]
                        Remove the background service. `--purge` also
                        deletes the installed binary, per-user config +
                        data dirs (env, model cache, manifest), the
                        Unix lockfile/socket, and runs the per-project
                        hook uninstaller for every project recorded in
                        the manifest. System packages (espeak-ng, jq,
                        nc) are left alone.
  tebis start           Start the installed background service.
  tebis stop            Stop the installed background service.
  tebis restart         Stop + start the installed service (e.g. after config edit).
  tebis status          Show service + foreground state.
  tebis upgrade [--restart]
                        Self-upgrade by downloading the latest release
                        from GitHub, verifying its SHA-256, and atomic-
                        replacing the running binary. With `--restart`,
                        also restart the background service after.
  tebis doctor          Diagnose system, privileges, deps, and service state.
                        Pass `-v` / `--verbose` to include OK rows.
  tebis hooks <verb>    Manage agent hooks: install | uninstall | status.
  tebis --help / -h     This message.
  tebis --version / -V  Print version.

Required env (set by `tebis setup` or your own scripts):
  DINGTALK_CLIENT_ID            DingTalk app client id (AppKey)
  DINGTALK_CLIENT_SECRET        DingTalk app client secret

Optional env:
  DINGTALK_APP_ID               Console app id
  DINGTALK_ROBOT_NAME           Robot name used to strip @mentions (default telegram)
  DINGTALK_ALLOWED_STAFF_ID     Your DingTalk staff id. Unset: the bot replies with the id and ignores commands
  TELEGRAM_ALLOWED_SESSIONS     Comma-separated terminal session allowlist
  TELEGRAM_POLL_TIMEOUT         Retained setting (default 30, 1..=900)
  TELEGRAM_SUBMIT_GAP_MS        Text→Enter sleep in ms (default 300, 50..=5000)
  TELEGRAM_AUTOSTART_SESSION    Autostart session name
  TELEGRAM_AUTOSTART_DIR        Autostart working directory
  TELEGRAM_AUTOSTART_COMMAND    Autostart command (e.g. `claude`)
  NOTIFY_CHAT_ID                Chat id for agent hook replies
  NOTIFY_SOCKET_PATH            Local notification socket path on Unix
  INSPECT_PORT                  Local control dashboard on 127.0.0.1:<port>
  BRIDGE_ENV_FILE               Override the env file path (default: ./env)
  TELEGRAM_AUTOREPLY            `off` to disable terminal-output auto-reply
  TELEGRAM_HOOKS_MODE           `auto` to auto-install agent hooks at autostart
  TELEGRAM_NOTIFY               `off` to disable local hook notifications
  MLX_SERVE                     `off` to disable default plain-text→mlx-serve (default on)
  MLX_SERVE_URL                 mlx-serve base URL (default http://192.168.124.16:11234)
  MLX_SERVE_MODEL               Model id (default Qwen3-Coder-Next-8bit)
  MLX_SERVE_API_KEY             Bearer token (default mlx-local, or ANTHROPIC_API_KEY)

Docs: README.md · SECURITY.md.
";

fn main() -> Result<()> {
    match env::args().nth(1).as_deref() {
        Some("--help" | "-h") => {
            print!("{HELP}");
            Ok(())
        }
        Some("--version" | "-V") => {
            println!("tebis {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("setup" | "init") => handle_setup(),
        Some("install") => service::install(),
        Some("uninstall") => {
            let purge = env::args().any(|a| a == "--purge");
            service::uninstall(purge)
        }
        Some("start") => service::start(),
        Some("stop") => service::stop(),
        Some("restart") => service::restart(),
        Some("status") => service::status(),
        Some("upgrade") => {
            let restart = env::args().any(|a| a == "--restart");
            // Spin up a minimal Tokio runtime — the upgrade flow is
            // async (reqwest), but we don't need the full multi-thread
            // bridge runtime for a one-shot download.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("building upgrade runtime")?;
            rt.block_on(tebis::upgrade::run(restart))
        }
        Some("doctor") => {
            let verbose = env::args().any(|a| a == "-v" || a == "--verbose");
            let report = tebis::preflight::run_doctor();
            println!();
            tebis::preflight::render(&report, verbose);
            println!();
            if report.has_blockers() {
                std::process::exit(1);
            }
            Ok(())
        }
        Some("hooks") => hooks_cli::run(&env::args().skip(2).collect::<Vec<_>>()),
        Some(other) => {
            eprintln!("tebis: unknown argument: {other}\n\n{HELP}");
            process::exit(2);
        }
        None => {
            ensure_env_loaded()?;
            run_bridge()
        }
    }
}

fn handle_setup() -> Result<()> {
    let next = setup::run()?;
    // Eager-download audio models so the first daemon boot doesn't hit
    // a 346 MB wait. No-op when STT + TTS are both off; also no-op when
    // the wizard ended with Next::Exit (user bailed before finalizing).
    if !matches!(next, setup::Next::Exit) {
        let env_path = setup::env_file_path()?;
        if env_path.exists() {
            // SAFETY: still in `main` before any runtime/thread spawn.
            unsafe { config::load_env_file(&env_path) }
                .with_context(|| format!("loading env file {}", env_path.display()))?;
            prepare_audio_downloads()?;
        }
    }
    match next {
        setup::Next::Exit => Ok(()),
        setup::Next::Install => service::install(),
        setup::Next::RunForeground => run_bridge(),
    }
}

/// Pre-download STT + TTS model files during setup (not on first daemon start). Discards
/// the loaded subsystem; log-and-continue on failure so HF outages don't block the wizard.
fn prepare_audio_downloads() -> Result<()> {
    let config = match config::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(err = %e, "prepare_audio_downloads: config load failed, skipping");
            return Ok(());
        }
    };
    if config.audio.stt.is_none() && config.audio.tts.is_none() {
        return Ok(());
    }
    println!();
    println!(
        "{}  Preparing audio models (one-time download)…",
        console::style("▶").cyan().bold()
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("prepare_audio_downloads: tokio runtime")?;
    rt.block_on(async {
        let shutdown = CancellationToken::new();
        let tracker = TaskTracker::new();
        match audio::AudioSubsystem::new(&config.audio, &tracker, shutdown).await {
            Ok(_sub) => {
                println!(
                    "{}  Audio models ready.",
                    console::style("✓").green().bold()
                );
            }
            Err(e) => {
                println!(
                    "{}  Audio prep failed — the daemon will retry on first run. ({e})",
                    console::style("⚠").yellow().bold(),
                );
            }
        }
    });
    Ok(())
}

fn ensure_env_loaded() -> Result<()> {
    if env::var("DINGTALK_CLIENT_SECRET").is_ok_and(|v| !v.is_empty()) {
        return Ok(());
    }
    let Ok(path) = setup::env_file_path() else {
        nudge_to_setup();
    };
    if !path.exists() {
        nudge_to_setup();
    }
    // SAFETY: called from `main` before any runtime/thread spawn.
    unsafe { config::load_env_file(&path) }
        .with_context(|| format!("loading env file {}", path.display()))?;
    Ok(())
}

const fn hooks_mode_label(mode: tebis::agent_hooks::HooksMode) -> &'static str {
    match mode {
        tebis::agent_hooks::HooksMode::Auto => "auto",
        tebis::agent_hooks::HooksMode::Off => "off",
    }
}

fn nudge_to_setup() -> ! {
    eprintln!(
        "tebis: no config found — run `tebis setup` first.\n\
         (Expected env vars like DINGTALK_CLIENT_ID; see `tebis --help`.)"
    );
    process::exit(2);
}

fn unauthorized_dead_end() -> anyhow::Error {
    let env_path = setup::env_file_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "the tebis env file".to_string());
    eprintln!();
    eprintln!(
        "  {}  DingTalk rejected the client id or secret.",
        console::style("✗").red().bold()
    );
    eprintln!();
    eprintln!("  Check DINGTALK_CLIENT_ID and DINGTALK_CLIENT_SECRET in {env_path}.");
    eprintln!("  Re-run `tebis setup` to paste them again.");
    eprintln!();
    anyhow::anyhow!("DingTalk rejected the client credentials")
}

fn acquire_instance_lock() -> Result<lockfile::LockFile> {
    let path = lockfile::default_path();
    match lockfile::acquire(&path) {
        Ok(lock) => Ok(lock),
        Err(lockfile::AcquireError::Locked { pid, .. }) => {
            eprintln!();
            eprintln!("tebis: another instance is already running.");
            if let Some(pid) = pid {
                eprintln!("  holder pid:   {pid}");
            }
            if service::is_running() {
                eprintln!(
                    "  source:       the background service (stop it with `tebis stop`, \
                     or remove it with `tebis uninstall`)."
                );
                eprintln!(
                    "  note:         if you're running a dev build from source and the \
                     service is installed too, run `tebis stop` before testing."
                );
            } else if let Some(pid) = pid {
                eprintln!(
                    "  source:       another foreground run — stop it with `kill {pid}` \
                     if you're sure."
                );
            } else {
                eprintln!(
                    "  source:       unknown (lock file is empty). Try \
                     `ps aux | grep tebis` to find the holder."
                );
            }
            eprintln!();
            process::exit(1);
        }
        Err(e) => Err(anyhow::Error::new(e)),
    }
}

#[tokio::main]
#[expect(
    clippy::too_many_lines,
    reason = "top-level wiring; factoring just shuffles it"
)]
async fn run_bridge() -> Result<()> {
    // rustls 0.23 sees both ring and the SDK's aws-lc and refuses to guess.
    let _ = rustls::crypto::ring::default_provider().install_default();
    print_startup_banner();

    let _lock = acquire_instance_lock()?;

    // Pin HTTP/TLS crates at warn — bot tokens live in request URLs.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            EnvFilter::new("info,hyper=warn,hyper_util=warn,rustls=warn,dingtalk_stream=warn")
        }))
        .with_target(false)
        .init();

    std::panic::set_hook(Box::new(|info| {
        let msg = info
            .payload()
            .downcast_ref::<&'static str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string payload>");
        tracing::error!(
            "PANIC at {}: {msg}",
            info.location()
                .map_or_else(|| "unknown".to_string(), ToString::to_string)
        );
    }));

    let mut config = config::Config::from_env()?;
    tracing::info!(
        client_id = %config.client_id,
        app_id = %config.app_id,
        robot = %config.robot_name,
        staff_id = config.allowed_staff_id.as_deref().unwrap_or("(unset)"),
        sessions = ?config.allowed_sessions,
        "Config loaded"
    );

    // Shutdown token exists before the stream connects so SIGTERM during
    // the first handshake still unwinds cleanly.
    let shutdown = CancellationToken::new();
    let tracker = TaskTracker::new();
    {
        let shutdown = shutdown.clone();
        tracker.spawn(async move {
            shutdown_signal().await;
            tracing::info!("Shutdown signal received");
            shutdown.cancel();
        });
    }

    let inspect_port: Option<u16> = match env::var("INSPECT_PORT") {
        Ok(s) => Some(
            s.parse()
                .context("INSPECT_PORT must be a valid port number (1..=65535)")?,
        ),
        Err(_) => None,
    };

    // Fail-open: STT/TTS init problems log and continue text-only.
    let audio = if config.audio.any_enabled() {
        match audio::AudioSubsystem::new(&config.audio, &tracker, shutdown.clone()).await {
            Ok(a) => {
                if let Some(m) = a.stt_model_name() {
                    tracing::info!(model = %m, "Audio: local STT ready");
                }
                Some(a)
            }
            Err(e) => {
                tracing::warn!(
                    err = %e,
                    "Audio subsystem failed to initialize; continuing text-only. \
                     Set TELEGRAM_STT=off or fix the cause above to silence this."
                );
                None
            }
        }
    } else {
        None
    };

    // Built after the audio subsystem so the Voice section reflects
    // real init state (model loaded vs download failed).
    let inspect_snapshot = if inspect_port.is_some() {
        let tmux_ver = inspect::tmux_version().await;
        let voice_info = if config.audio.any_enabled() {
            Some(inspect::VoiceInfo {
                stt_model: config.audio.stt.as_ref().map(|s| s.model.clone()),
                stt_ready: audio.as_ref().is_some_and(|a| a.stt_model_name().is_some()),
                tts_backend: audio.as_ref().map_or("none", |a| a.tts_backend_kind()),
                tts_voice: audio.as_ref().and_then(|a| a.tts_voice().map(String::from)),
                tts_detail: audio
                    .as_ref()
                    .and_then(|a| a.tts_detail().map(String::from)),
                tts_scope: audio.as_ref().map_or("", |a| {
                    if a.tts_respond_to_all() {
                        "all"
                    } else {
                        "voice-only"
                    }
                }),
            })
        } else {
            None
        };
        Some(Arc::new(inspect::Snapshot {
            bridge: inspect::BridgeInfo {
                version: env!("CARGO_PKG_VERSION"),
                pid: std::process::id(),
                hostname: inspect::hostname(),
                tmux_version: tmux_ver,
            },
            bot: Some(inspect::BotInfo {
                id: config.client_id.to_string(),
                first_name: config.robot_name.to_string(),
                username: Some(config.robot_name.to_string()),
            }),
            allowed_staff_id: config
                .allowed_staff_id
                .as_deref()
                .unwrap_or("(unset)")
                .to_string(),
            allowed_sessions: config.allowed_sessions.clone(),
            poll_timeout: config.poll_timeout,
            autostart: config.autostart.as_ref().map(|a| inspect::AutostartInfo {
                session: a.session.clone(),
                dir: a.dir.clone(),
                command: a.command.clone(),
            }),
            notify: config.notify.as_ref().map(|n| inspect::NotifyInfo {
                socket_path: n.socket_path.to_string_lossy().into_owned(),
                chat_id: n.chat_id.clone(),
            }),
            hooks: inspect::HooksInfo {
                mode: hooks_mode_label(config.hooks_mode),
                entries: tebis::agent_hooks::manifest::load_entries()
                    .into_iter()
                    .map(|e| inspect::HooksEntryInfo {
                        agent: e.agent,
                        dir: e.dir.display().to_string(),
                        installed_at: e.installed_at,
                    })
                    .collect(),
            },
            voice: voice_info,
            env_file: setup::env_file_path().ok().map(|p| p.display().to_string()),
        }))
    } else {
        None
    };

    // Push tebis's resolved NOTIFY_SOCKET_PATH into every tmux session so
    // hook scripts inside the session reach our listener regardless of
    // whatever stale env the tmux server inherited.
    let mux_extra_env: Vec<(String, String)> = config
        .notify
        .as_ref()
        .map(|n| {
            vec![(
                "NOTIFY_SOCKET_PATH".into(),
                n.socket_path.to_string_lossy().into_owned(),
            )]
        })
        .unwrap_or_default();

    let tmux = Arc::new(mux::Mux::with_env(
        config.allowed_sessions.clone(),
        Duration::from_millis(u64::from(config.submit_gap_ms)),
        mux_extra_env,
    ));
    if let Some(a) = config.autostart.as_ref() {
        tracing::info!(
            session = %a.session,
            dir = %a.dir,
            command = %a.command,
            "Autostart configured — first plain-text message will provision this session"
        );
    }

    // Snapshot before `config.autostart` is moved into `SessionState`.
    let ready_allowlist = config.allowed_sessions.clone();
    let ready_autostart = config
        .autostart
        .as_ref()
        .map(|a| format!("{} · {} · {}", a.session, a.dir, a.command));

    let session_state = Arc::new(session::SessionState::new(
        config.autostart.take(),
        config.hooks_mode,
    ));
    let metrics = Arc::new(metrics::Metrics::new());
    let started_at = Instant::now();
    let typing = bridge::typing::TypingRegistry::new();
    let voice_pref = bridge::voice_pref::VoicePref::new();
    let mlx = match config.mlx_serve.take() {
        Some(cfg) => {
            tracing::info!(url = %cfg.base_url, model = %cfg.model, "mlx-serve default for plain text");
            Some(Arc::new(tebis::mlx_serve::Client::new(cfg).map_err(
                |e| anyhow::anyhow!("building mlx-serve client: {e}"),
            )?))
        }
        None => None,
    };

    let auth_failed = Arc::new(AtomicBool::new(false));
    let handler = Arc::new(bridge::RobotHandler {
        topic: bridge::RobotHandler::topic(),
        allowed_staff_id: config.allowed_staff_id.clone(),
        robot_name: config.robot_name.clone(),
        tmux: tmux.clone(),
        session: session_state.clone(),
        started_at,
        metrics: metrics.clone(),
        tracker: tracker.clone(),
        shutdown: shutdown.clone(),
        audio: audio.clone(),
        env_file_path: setup::env_file_path().ok(),
        typing: typing.clone(),
        voice_pref: voice_pref.clone(),
        mlx: mlx.clone(),
    });
    let stream = dingtalk_stream::DingTalkStream::with_config(
        dingtalk_stream::Credential::new(
            config.client_id.to_string(),
            config.client_secret.to_string(),
        ),
        dingtalk_stream::ClientConfig {
            ua: format!("tebis/{}", env!("CARGO_PKG_VERSION")),
            ..dingtalk_stream::ClientConfig::default()
        },
    )
    .register_callback_handler(handler)
    .await
    .register_lifecycle_listener(Arc::new(tebis::dingtalk::TraceLife {
        shutdown: shutdown.clone(),
        auth_failed: auth_failed.clone(),
    }))
    .await;
    let stream = Arc::new(stream);
    let (stream, stream_task) = stream.start().await.context("starting DingTalk stream")?;

    if let Some(n) = config.notify {
        let forwarder = Arc::new(notify::DingForwarder::new(
            stream.clone(),
            n.chat_id,
            typing.clone(),
        ));
        notify::spawn(&tracker, shutdown.clone(), n.socket_path, forwarder)?;
    }

    if let (Some(port), Some(snapshot)) = (inspect_port, inspect_snapshot) {
        let live = inspect::LiveContext::new(
            tmux.clone(),
            session_state.clone(),
            metrics.clone(),
            started_at,
            shutdown.clone(),
        );
        inspect::spawn(&tracker, shutdown.clone(), port, snapshot, live)?;
    }

    tracing::info!("DingTalk stream starting");

    print_ready_status(
        &config.robot_name,
        &config.client_id,
        &config.app_id,
        config.allowed_staff_id.as_deref().unwrap_or("(unset)"),
        &ready_allowlist,
        ready_autostart.as_deref(),
        inspect_port,
    );

    shutdown.cancelled().await;
    stream_task.abort();

    tracing::info!("Draining in-flight handlers (15s budget)…");
    tracker.close();
    if tokio::time::timeout(Duration::from_secs(15), tracker.wait())
        .await
        .is_ok()
    {
        tracing::info!("Shutdown complete");
    } else {
        tracing::warn!("Shutdown drain timed out; exiting anyway");
    }
    if auth_failed.load(Ordering::Relaxed) {
        return Err(unauthorized_dead_end());
    }
    Ok(())
}

fn print_startup_banner() {
    let term = console::Term::stdout();
    if !term.is_term() {
        return;
    }
    let version = env!("CARGO_PKG_VERSION");
    println!(
        "  {}  {}  {}",
        console::style("tebis").bold().cyan(),
        console::style(format!("v{version}")).dim(),
        console::style(format!("· DingTalk → {} bridge", mux::BINARY)).dim(),
    );
}

fn print_ready_status(
    robot_name: &str,
    client_id: &str,
    app_id: &str,
    allowed: &str,
    allowlist: &[String],
    autostart: Option<&str>,
    inspect_port: Option<u16>,
) {
    use console::style;
    let term = console::Term::stdout();
    if !term.is_term() {
        return;
    }

    println!();
    println!(
        "  {}  {}",
        style("online").green().bold(),
        style("— DingTalk stream connecting").dim(),
    );
    println!();
    kv("Robot", &format!("@{robot_name}"));
    kv("Client ID", client_id);
    kv("App ID", app_id);
    kv("Allowed user", allowed);
    if allowlist.is_empty() {
        kv("Sessions", "(any — permissive)");
    } else {
        kv("Sessions", &allowlist.join(", "));
    }
    if let Some(a) = autostart {
        kv("Autostart", a);
    }
    if let Some(port) = inspect_port {
        let url = format!("http://127.0.0.1:{port}");
        kv_url("Dashboard", &url);
    }
    println!();
    println!(
        "  {} to stop · logs above are also captured by tracing",
        style("Ctrl-C").bold(),
    );
    println!();
}

fn kv(label: &str, value: &str) {
    use console::style;
    println!("  {}  {value}", style(format!("{label:<13}")).dim());
}

fn kv_url(label: &str, url: &str) {
    use console::style;
    println!(
        "  {}  {}",
        style(format!("{label:<13}")).dim(),
        style(url).cyan().underlined(),
    );
}
