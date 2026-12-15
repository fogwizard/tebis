//! Command parser + executor. Stale-target recovery: `NotFound` clears the
//! cached default; plain-text retries once via autostart.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use super::session::SessionState;
use crate::mlx_serve;
use crate::platform::multiplexer::Mux;
use crate::sanitize;

pub enum Command {
    List,
    Send {
        session: String,
        text: String,
    },
    Target {
        session: String,
    },
    New {
        session: String,
    },
    Kill {
        session: String,
    },
    Status,
    /// Public egress IP (tries several plain-text IP endpoints).
    Ip,
    /// Host memory (`free -h`) + disk (`df -h`).
    Free,
    /// Vigil boarding (寄养) at CARE_URL / default loopback.
    Care(CareVerb),
    /// Run cwd-relative `scripts/daily_check.sh`.
    Check,
    Restart,
    Help,
    /// Targeted usage hint when a command is missing a required argument.
    UsageHint(&'static str),
    /// TTS backend selection — routed through `bridge::handle_update` (not `execute`)
    /// because env-file writes + graceful restart need `HandlerContext`, not `Deps`.
    Tts(TtsVerb),
    PlainText(String),
}

/// What the user asked `/tts` to do. `Unknown` carries the raw argument
/// so the reply can point at the usage line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsVerb {
    Status,
    Off,
    Say,
    WinRt,
    KokoroLocal,
    KokoroRemote,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CareVerb {
    List,
    Del {
        phone: String,
    },
    Add {
        phone: String,
        camera: String,
        number: String,
        label: String,
    },
}

/// `Text`: reply body. `ReactSuccess`: 👍. `Sent`: text delivered to a session.
pub enum Response {
    Text(String),
    ReactSuccess,
    Sent { session: String },
}

pub struct Deps<'a> {
    pub tmux: &'a Mux,
    pub session: &'a SessionState,
    pub started_at: Instant,
    pub mlx: Option<&'a mlx_serve::Client>,
}

/// Returns `None` on `/cmdmore` so `/newt` isn't mistaken for `/new t`.
fn strip_cmd<'a>(text: &'a str, cmd: &str) -> Option<&'a str> {
    let after = text.strip_prefix(cmd)?;
    let rest = after
        .strip_prefix(' ')
        .or_else(|| after.strip_prefix('\t'))?;
    Some(rest)
}

/// Strip `=` so users can paste `=NAME` from tmux errors.
fn normalize_session_arg(raw: &str) -> String {
    raw.strip_prefix('=').unwrap_or(raw).to_string()
}

pub fn parse(text: &str) -> Command {
    let text = text.trim();

    if text.eq_ignore_ascii_case("/list") || text.eq_ignore_ascii_case("/l") {
        return Command::List;
    }
    if text.eq_ignore_ascii_case("/status") || text.eq_ignore_ascii_case("/stat") {
        return Command::Status;
    }
    if text.eq_ignore_ascii_case("/ip") {
        return Command::Ip;
    }
    if text.eq_ignore_ascii_case("/free") {
        return Command::Free;
    }
    if text.eq_ignore_ascii_case("/check") {
        return Command::Check;
    }
    if text.eq_ignore_ascii_case("/care") {
        return Command::Care(CareVerb::List);
    }
    if let Some(rest) = strip_cmd(text, "/care") {
        return parse_care(rest.trim());
    }
    if text.eq_ignore_ascii_case("/restart") {
        return Command::Restart;
    }
    if text.eq_ignore_ascii_case("/help")
        || text.eq_ignore_ascii_case("/h")
        || text.eq_ignore_ascii_case("/start")
    {
        return Command::Help;
    }

    if let Some(rest) = strip_cmd(text, "/send") {
        let rest = rest.trim();
        if let Some(space_pos) = rest.find(|c: char| c.is_whitespace()) {
            let session = normalize_session_arg(&rest[..space_pos]);
            let msg = rest[space_pos..].trim().to_string();
            return Command::Send { session, text: msg };
        }
        return Command::UsageHint("/send &lt;session&gt; &lt;text&gt; — missing message text.");
    }

    // `/t` is safe beside `/tts` / `/target`: strip_cmd requires a
    // whitespace separator, so `/tts …` and `/target …` do not match `/t`.
    if let Some(rest) = strip_cmd(text, "/target").or_else(|| strip_cmd(text, "/t")) {
        let session = normalize_session_arg(rest.trim());
        if !session.is_empty() {
            return Command::Target { session };
        }
        return Command::UsageHint("/target|/t &lt;session&gt; — missing session name.");
    }

    if let Some(rest) = strip_cmd(text, "/new").or_else(|| strip_cmd(text, "/n")) {
        let session = normalize_session_arg(rest.trim());
        if !session.is_empty() {
            return Command::New { session };
        }
        return Command::UsageHint("/new|/n &lt;session&gt; — missing session name.");
    }

    if let Some(rest) = strip_cmd(text, "/kill").or_else(|| strip_cmd(text, "/k")) {
        let session = normalize_session_arg(rest.trim());
        if !session.is_empty() {
            return Command::Kill { session };
        }
        return Command::UsageHint("/kill|/k &lt;session&gt; — missing session name.");
    }

    // `/tts` — backend picker. `/tts` alone (or `/tts status`) reports;
    // `/tts {off,say,winrt,kokoro-local,kokoro-remote}` switches (via env-file
    // write + graceful restart in `bridge::handle_update`).
    if text.eq_ignore_ascii_case("/tts") {
        return Command::Tts(TtsVerb::Status);
    }
    if let Some(rest) = strip_cmd(text, "/tts") {
        let verb = match rest.trim().to_ascii_lowercase().as_str() {
            "" | "status" => TtsVerb::Status,
            "off" | "none" | "disable" | "disabled" => TtsVerb::Off,
            "say" => TtsVerb::Say,
            "winrt" => TtsVerb::WinRt,
            "kokoro-local" | "kokoro_local" | "local" => TtsVerb::KokoroLocal,
            "kokoro-remote" | "kokoro_remote" | "remote" => TtsVerb::KokoroRemote,
            other => TtsVerb::Unknown(other.to_string()),
        };
        return Command::Tts(verb);
    }

    if text.starts_with('/') {
        return Command::Help;
    }

    Command::PlainText(text.to_string())
}

pub async fn execute(cmd: Command, deps: &Deps<'_>) -> Response {
    match handle(cmd, deps).await {
        Ok(r) => r,
        Err(e) => Response::Text(format!("Error: {}", sanitize::escape_html(&e))),
    }
}

type HandleResult = Result<Response, String>;

async fn handle(cmd: Command, deps: &Deps<'_>) -> HandleResult {
    match cmd {
        Command::List => list(deps).await,
        Command::Send { session, text } => send(deps, &session, &text).await,
        Command::Target { session } => target(deps, session),
        Command::New { session } => new(deps, &session).await,
        Command::Kill { session } => kill(deps, &session).await,
        Command::Status => Ok(Response::Text(status(deps))),
        Command::Ip => public_ip().await,
        Command::Free => host_memory_disk().await,
        Command::Check => daily_check().await,
        Command::Care(verb) => care(verb).await,
        Command::Restart => restart(deps).await,
        Command::Help => Ok(Response::Text(help_text(deps.session.autostart_session()))),
        Command::UsageHint(msg) => Ok(Response::Text(msg.to_string())),
        // `/tts` is intercepted in `bridge::handle_update` — needs env-file
        // path + shutdown token from `HandlerContext`, not `Deps`.
        Command::Tts(_) => Ok(Response::Text(
            "internal: /tts should be intercepted upstream".to_string(),
        )),
        Command::PlainText(text) => plain_text(deps, &text).await,
    }
}

async fn list(deps: &Deps<'_>) -> HandleResult {
    let live = deps.tmux.list_sessions().await.map_err(|e| e.to_string())?;
    if live.is_empty() {
        return Ok(Response::Text(
            "No active multiplexer sessions.".to_string(),
        ));
    }

    let permissive = deps.tmux.is_permissive();
    let allowed = deps.tmux.allowlisted_sessions();
    let allowed_set: HashSet<&str> = allowed.iter().map(String::as_str).collect();

    let lines: Vec<String> = live
        .iter()
        .map(|s| {
            let marker = if permissive || allowed_set.contains(s.as_str()) {
                "✓"
            } else {
                "✗"
            };
            format!("{marker} {s}")
        })
        .collect();

    let body = sanitize::escape_html(&lines.join("\n"));
    Ok(Response::Text(sanitize::wrap_and_truncate(
        &body, "<pre>", "</pre>",
    )))
}

async fn send(deps: &Deps<'_>, session: &str, text: &str) -> HandleResult {
    match deps.tmux.send_keys(session, text).await {
        Ok(()) => Ok(Response::Sent {
            session: session.to_string(),
        }),
        Err(e) => {
            if e.is_not_found() {
                deps.session.clear_target_if(session);
            }
            Err(e.to_string())
        }
    }
}

fn target(deps: &Deps<'_>, session: String) -> HandleResult {
    if session == "-"
        || session.eq_ignore_ascii_case("clear")
        || session.eq_ignore_ascii_case("none")
    {
        deps.session.clear_target();
        return Ok(Response::ReactSuccess);
    }
    deps.tmux
        .validate_session(&session)
        .map_err(|e| e.to_string())?;
    deps.session.set_target(session);
    Ok(Response::ReactSuccess)
}

async fn new(deps: &Deps<'_>, session: &str) -> HandleResult {
    deps.tmux
        .new_session(session, None, None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Response::ReactSuccess)
}

async fn kill(deps: &Deps<'_>, session: &str) -> HandleResult {
    // Validate + execute first, mutate state only on success. `kill_session`
    // is idempotent (NotFound → Ok), so "already gone" still reaches the
    // clear below.
    deps.tmux
        .kill_session(session)
        .await
        .map_err(|e| e.to_string())?;
    deps.session.clear_target_if(session);
    Ok(Response::ReactSuccess)
}

fn status(deps: &Deps<'_>) -> String {
    let target = deps
        .session
        .target()
        .unwrap_or_else(|| "(none)".to_string());
    let autostart = deps
        .session
        .autostart_session()
        .unwrap_or("(not configured)");
    let mlx = deps.mlx.map_or_else(
        || "(off)".to_string(),
        |c| format!("{} · {}", c.base_url(), c.model()),
    );
    let allowlist = if deps.tmux.is_permissive() {
        "(any)".to_string()
    } else {
        deps.tmux.allowlisted_sessions().join(", ")
    };
    let uptime = format_uptime(deps.started_at.elapsed());

    let body = format!(
        "target:    {target}\nmlx:       {mlx}\nautostart: {autostart}\nallowlist: {allowlist}\nuptime:    {uptime}"
    );
    format!("<pre>{}</pre>", sanitize::escape_html(&body))
}

/// Plain-text IP endpoints. Some hosts (notably `api.ipify.org`) are
/// unreachable from parts of CN; try a few until one returns a parseable IP.
const PUBLIC_IP_URLS: &[&str] = &[
    "https://ifconfig.me/ip",
    "https://api64.ipify.org",
    "https://icanhazip.com",
    "https://ipinfo.io/ip",
];

async fn public_ip() -> HandleResult {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .https_only(true)
        .user_agent(concat!("tebis/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;

    let mut last_err = String::from("no public-IP endpoint succeeded");
    for url in PUBLIC_IP_URLS {
        match fetch_public_ip(&client, url).await {
            Ok(ip) => {
                return Ok(Response::Text(format!(
                    "http://{}",
                    sanitize::escape_html(&ip.to_string())
                )));
            }
            Err(e) => {
                tracing::debug!(url, err = %e, "public IP probe failed");
                last_err = e;
            }
        }
    }
    Err(last_err)
}

async fn fetch_public_ip(client: &reqwest::Client, url: &str) -> Result<IpAddr, String> {
    let body = client
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    body.trim()
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .parse()
        .map_err(|e| format!("{url} returned a non-IP body: {e}"))
}

fn parse_care(rest: &str) -> Command {
    const USAGE_DEL: &str = "/care del &lt;phone&gt;";
    const USAGE_ADD: &str = "/care add &lt;phone&gt; &lt;camN&gt; &lt;number&gt; &lt;name&gt;";
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    match tokens.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("list") | Some("ls") => Command::Care(CareVerb::List),
        Some("del") | Some("delete") | Some("rm") => {
            let phone = tokens.get(1).copied().unwrap_or("").to_string();
            if phone.is_empty() {
                Command::UsageHint(USAGE_DEL)
            } else {
                Command::Care(CareVerb::Del { phone })
            }
        }
        Some("add") => {
            if tokens.len() < 5 {
                return Command::UsageHint(USAGE_ADD);
            }
            Command::Care(CareVerb::Add {
                phone: tokens[1].to_string(),
                camera: tokens[2].to_string(),
                number: tokens[3].to_string(),
                label: tokens[4..].join(" "),
            })
        }
        _ => Command::UsageHint(
            "/care — list; /care del &lt;phone&gt;; /care add &lt;phone&gt; &lt;camN&gt; &lt;number&gt; &lt;name&gt;",
        ),
    }
}

const CARE_BASE_DEFAULT: &str = "http://127.0.0.1:8970";

fn care_base() -> String {
    std::env::var("CARE_URL").unwrap_or_else(|_| CARE_BASE_DEFAULT.to_string())
}

fn care_http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("tebis/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

async fn care(verb: CareVerb) -> HandleResult {
    match verb {
        CareVerb::List => care_list().await,
        CareVerb::Del { phone } => care_del(&phone).await,
        CareVerb::Add {
            phone,
            camera,
            number,
            label,
        } => care_add(&phone, &camera, &number, &label).await,
    }
}

#[derive(serde::Deserialize)]
struct CareListResponse {
    #[serde(default)]
    records: Vec<CareRecord>,
}

#[derive(serde::Deserialize, Clone)]
struct CareRecord {
    id: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    camera: String,
    #[serde(default)]
    number: String,
    #[serde(default)]
    label: String,
}

async fn care_list() -> HandleResult {
    let records = care_fetch_records().await?;
    if records.is_empty() {
        return Ok(Response::Text("寄养列表为空".to_string()));
    }
    let mut body = String::from("手机号\t镜头\t笼位\t名称\n");
    for r in &records {
        body.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            r.phone, r.camera, r.number, r.label
        ));
    }
    let escaped = sanitize::escape_html(body.trim_end());
    Ok(Response::Text(sanitize::wrap_and_truncate(
        &escaped, "<pre>", "</pre>",
    )))
}

async fn care_fetch_records() -> Result<Vec<CareRecord>, String> {
    let client = care_http()?;
    let url = format!(
        "{}/api/boarding/assigned",
        care_base().trim_end_matches('/')
    );
    let res = client.get(&url).send().await.map_err(|e| e.to_string())?;
    let status = res.status();
    let text = res.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(care_http_err(status, &text));
    }
    let parsed: CareListResponse =
        serde_json::from_str(&text).map_err(|e| format!("list JSON: {e}; body={text}"))?;
    Ok(parsed.records)
}

async fn care_del(phone: &str) -> HandleResult {
    let phone_digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    let records = care_fetch_records().await?;
    let matches: Vec<_> = records
        .into_iter()
        .filter(|r| {
            let p: String = r.phone.chars().filter(|c| c.is_ascii_digit()).collect();
            p == phone_digits || r.phone == phone
        })
        .collect();
    if matches.is_empty() {
        return Err(format!("没有手机号为 {phone} 的寄养记录"));
    }
    // One record per phone is typical; if several share a phone, remove all.
    let client = care_http()?;
    let base = care_base();
    let mut lines = Vec::new();
    for r in &matches {
        let url = format!(
            "{}/api/boarding/assigned/{}",
            base.trim_end_matches('/'),
            urlencoding_path(&r.id)
        );
        let res = client
            .delete(&url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status();
        let text = res.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(care_http_err(status, &text));
        }
        let deleted = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("deleted").and_then(|d| d.as_bool()))
            .unwrap_or(false);
        if !deleted {
            return Err(format!("删除未确认: HTTP {status}; body={text}"));
        }
        lines.push(format!(
            "已删 {} · {} · {} · {}",
            r.phone, r.camera, r.number, r.label
        ));
    }
    Ok(Response::Text(sanitize::escape_html(&lines.join("\n"))))
}

async fn care_add(phone: &str, camera: &str, number: &str, label: &str) -> HandleResult {
    let client = care_http()?;
    let url = format!("{}/api/boarding/assign", care_base().trim_end_matches('/'));
    let body = serde_json::json!({
        "phone": phone,
        "camera": camera,
        "number": number,
        "label": label,
    });
    let res = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = res.status();
    let text = res.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(care_http_err(status, &text));
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("add JSON: {e}; body={text}"))?;
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?");
    if id == "?" || id.is_empty() {
        return Err(format!("POST 成功但缺少 id: {text}"));
    }
    let got_phone = v.get("phone").and_then(|x| x.as_str()).unwrap_or(phone);
    let got_cam = v.get("camera").and_then(|x| x.as_str()).unwrap_or(camera);
    let got_num = v.get("number").and_then(|x| x.as_str()).unwrap_or(number);
    let got_label = v.get("label").and_then(|x| x.as_str()).unwrap_or(label);
    Ok(Response::Text(format!(
        "已添加 {} · {} · {} · {} (id {})",
        sanitize::escape_html(got_phone),
        sanitize::escape_html(got_cam),
        sanitize::escape_html(got_num),
        sanitize::escape_html(got_label),
        sanitize::escape_html(id),
    )))
}

fn care_http_err(status: reqwest::StatusCode, body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
            return format!("HTTP {status}: {err}");
        }
    }
    let snippet: String = body.chars().take(200).collect();
    format!("HTTP {status}: {snippet}")
}

/// Path-segment encode for boarding record ids (UUID-safe, but keep general).
fn urlencoding_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Fixed relative path only — never resolve/canonicalize to an absolute path.
const DAILY_CHECK_SCRIPT: &str = "scripts/daily_check.sh";
const DAILY_CHECK_TIMEOUT: Duration = Duration::from_secs(120);

async fn daily_check() -> HandleResult {
    // Relative to the process cwd (e.g. frigate when tebis is started there).
    if !Path::new(DAILY_CHECK_SCRIPT).is_file() {
        return Ok(Response::Text(format!("{DAILY_CHECK_SCRIPT} 不存在")));
    }
    let run = tokio::process::Command::new("bash")
        .arg(DAILY_CHECK_SCRIPT)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(DAILY_CHECK_TIMEOUT, run).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("failed to run `{DAILY_CHECK_SCRIPT}`: {e}")),
        Err(_) => {
            return Err(format!(
                "`{DAILY_CHECK_SCRIPT}` timed out after {}s",
                DAILY_CHECK_TIMEOUT.as_secs()
            ));
        }
    };
    let mut body = String::from_utf8_lossy(&output.stdout).into_owned();
    let err = String::from_utf8_lossy(&output.stderr);
    if !err.trim().is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(err.trim_end());
        body.push('\n');
    }
    if body.trim().is_empty() {
        body = if output.status.success() {
            "(no output)".to_string()
        } else {
            format!("(no output; exit {})", output.status)
        };
    }
    let escaped = sanitize::escape_html(body.trim_end());
    Ok(Response::Text(sanitize::wrap_and_truncate(
        &escaped, "<pre>", "</pre>",
    )))
}

/// `free -h` then `df -h`, merged into one preformatted reply.
async fn host_memory_disk() -> HandleResult {
    let free_out = run_host_cmd("free", &["-h"]).await?;
    // Skip stale gvfs FUSE mounts (`Transport endpoint is not connected`).
    let df_out = run_host_cmd("df", &["-h", "-x", "fuse.gvfsd-fuse"]).await?;
    let body = format!("{}\n\n{}", free_out.trim_end(), df_out.trim_end());
    let escaped = sanitize::escape_html(&body);
    Ok(Response::Text(sanitize::wrap_and_truncate(
        &escaped, "<pre>", "</pre>",
    )))
}

async fn run_host_cmd(bin: &str, args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("failed to run `{bin}`: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    // `df` exits 1 when a FUSE/gvfs mount is dead but still prints the rest.
    if !output.status.success() && stdout.trim().is_empty() {
        return Err(format!(
            "`{bin} {}` exited {}: {}",
            args.join(" "),
            output.status,
            stderr.trim()
        ));
    }
    if !output.status.success() {
        tracing::debug!(
            bin,
            status = %output.status,
            err = %stderr.trim(),
            "host cmd non-zero; keeping stdout"
        );
        let mut out = stdout;
        if !stderr.trim().is_empty() {
            out.push_str("\n\n");
            out.push_str(stderr.trim());
        }
        return Ok(out);
    }
    Ok(stdout)
}

async fn restart(deps: &Deps<'_>) -> HandleResult {
    let Some(name) = deps.session.autostart_session() else {
        return Err("No autostart session configured; nothing to restart.".to_string());
    };
    let name = name.to_string();
    deps.tmux
        .kill_session(&name)
        .await
        .map_err(|e| e.to_string())?;
    deps.session.clear_target_if(&name);
    Ok(Response::Text(format!(
        "Killed <code>{}</code>. Next plain-text message will re-provision.",
        sanitize::escape_html(&name)
    )))
}

/// With a `/target` session: type into tmux. Without one: ask mlx-serve
/// when configured, otherwise fall back to autostart provisioning.
async fn plain_text(deps: &Deps<'_>, text: &str) -> HandleResult {
    if deps.session.target().is_none()
        && let Some(mlx) = deps.mlx
    {
        let reply = mlx.chat(text).await?;
        let body = sanitize::escape_html(&reply);
        return Ok(Response::Text(sanitize::wrap_and_truncate(&body, "", "")));
    }

    let session = resolve_or_autostart_str(deps).await?;
    match deps.tmux.send_keys(&session, text).await {
        Ok(()) => Ok(Response::Sent { session }),
        Err(e) if e.is_not_found() => {
            deps.session.clear_target_if(&session);
            if let Err(kill_err) = deps.tmux.kill_session(&session).await {
                tracing::debug!(
                    err = %kill_err, session,
                    "plain_text retry: kill_session drain failed (usually harmless — session was already gone)"
                );
            }
            let fresh = resolve_or_autostart_str(deps).await?;
            deps.tmux
                .send_keys(&fresh, text)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Response::Sent { session: fresh })
        }
        Err(e) => Err(e.to_string()),
    }
}

async fn resolve_or_autostart_str(deps: &Deps<'_>) -> Result<String, String> {
    deps.session
        .resolve_or_autostart(deps.tmux)
        .await
        .map_err(|e| e.to_string())
}

fn format_uptime(d: std::time::Duration) -> String {
    use std::fmt::Write as _;
    let mut s = d.as_secs();
    let days = s / 86_400;
    s %= 86_400;
    let hours = s / 3_600;
    s %= 3_600;
    let mins = s / 60;
    let secs = s % 60;
    let mut out = String::new();
    if days > 0 {
        let _ = write!(out, "{days}d ");
    }
    if hours > 0 || days > 0 {
        let _ = write!(out, "{hours}h ");
    }
    if mins > 0 || hours > 0 || days > 0 {
        let _ = write!(out, "{mins}m ");
    }
    let _ = write!(out, "{secs}s");
    out
}

const HELP_BASE: &str = concat!(
    "<b>Commands:</b>\n",
    "/list|/l — list multiplexer sessions (✓ = allowlisted)\n",
    "/status|/stat — show bridge state\n",
    "/ip — show this host's public IP\n",
    "/free — show memory (`free -h`) and disk (`df -h`)\n",
    "/check — run scripts/daily_check.sh (cwd-relative) and return output\n",
    "/care — list boarding; /care del &lt;phone&gt;; /care add &lt;phone&gt; &lt;camN&gt; &lt;number&gt; &lt;name&gt;\n",
    "/send &lt;session&gt; &lt;text&gt; — send text to session\n",
    "/target|/t &lt;session&gt; — set default session (/t - clears it)\n",
    "/new|/n &lt;session&gt; — create an empty detached multiplexer session\n",
    "/kill|/k &lt;session&gt; — kill a multiplexer session\n",
    "/restart — kill autostart session, re-provision on next message\n",
    "/tts [off|say|winrt|kokoro-local|kokoro-remote|status] — pick or disable voice replies\n",
    "/help|/h — show this help\n\n",
    "Plain text with no /target goes to mlx-serve and the reply is sent ",
    "back here. After /target &lt;session&gt;, plain text is typed into that ",
    "multiplexer session instead. /send always targets a named session.",
);

// Keep HELP_BASE well under Telegram's 4096-char ceiling.
const _: () = assert!(HELP_BASE.len() < 3800, "HELP_BASE too long");

fn help_text(autostart_session: Option<&str>) -> String {
    let mut out = HELP_BASE.to_string();
    if let Some(name) = autostart_session {
        out.push_str("\n\nAutostart session: <code>");
        out.push_str(&sanitize::escape_html(name));
        out.push_str("</code>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(cmd: &Command) -> &'static str {
        match cmd {
            Command::List => "list",
            Command::Send { .. } => "send",
            Command::Target { .. } => "target",
            Command::New { .. } => "new",
            Command::Kill { .. } => "kill",
            Command::Status => "status",
            Command::Ip => "ip",
            Command::Free => "free",
            Command::Check => "check",
            Command::Care(CareVerb::List) => "care_list",
            Command::Care(CareVerb::Del { .. }) => "care_del",
            Command::Care(CareVerb::Add { .. }) => "care_add",
            Command::Restart => "restart",
            Command::Help => "help",
            Command::UsageHint(_) => "usage_hint",
            Command::Tts(_) => "tts",
            Command::PlainText(_) => "plain",
        }
    }

    #[test]
    fn ip_parses() {
        assert_eq!(kind(&parse("/ip")), "ip");
        assert_eq!(kind(&parse("/IP")), "ip");
        assert_eq!(kind(&parse("  /ip  ")), "ip");
    }

    #[test]
    fn free_parses() {
        assert_eq!(kind(&parse("/free")), "free");
        assert_eq!(kind(&parse("/FREE")), "free");
        assert_eq!(kind(&parse("  /free  ")), "free");
    }

    #[test]
    fn check_parses() {
        assert_eq!(kind(&parse("/check")), "check");
        assert_eq!(kind(&parse("/CHECK")), "check");
        assert_eq!(kind(&parse("  /check  ")), "check");
    }

    #[test]
    fn care_parses() {
        assert_eq!(kind(&parse("/care")), "care_list");
        assert_eq!(kind(&parse("/care list")), "care_list");
        match parse("/care del 13800138000") {
            Command::Care(CareVerb::Del { phone }) => assert_eq!(phone, "13800138000"),
            c => panic!("expected care_del, got {}", kind(&c)),
        }
        match parse("/care add 13800138000 cam5 05 寄养05") {
            Command::Care(CareVerb::Add {
                phone,
                camera,
                number,
                label,
            }) => {
                assert_eq!(phone, "13800138000");
                assert_eq!(camera, "cam5");
                assert_eq!(number, "05");
                assert_eq!(label, "寄养05");
            }
            c => panic!("expected care_add, got {}", kind(&c)),
        }
        match parse("/care add 13800138000 cam5 05 寄养 房 05") {
            Command::Care(CareVerb::Add { label, .. }) => assert_eq!(label, "寄养 房 05"),
            c => panic!("expected care_add, got {}", kind(&c)),
        }
        assert_eq!(kind(&parse("/care del")), "usage_hint");
        assert_eq!(kind(&parse("/care add 1 cam1")), "usage_hint");
    }

    #[test]
    fn list_is_case_insensitive() {
        assert_eq!(kind(&parse("/list")), "list");
        assert_eq!(kind(&parse("/LIST")), "list");
        assert_eq!(kind(&parse("  /list  ")), "list");
        assert_eq!(kind(&parse("/l")), "list");
        assert_eq!(kind(&parse("/L")), "list");
    }

    #[test]
    fn start_is_aliased_to_help() {
        assert_eq!(kind(&parse("/start")), "help");
        assert_eq!(kind(&parse("/help")), "help");
        assert_eq!(kind(&parse("/h")), "help");
        assert_eq!(kind(&parse("/H")), "help");
    }

    #[test]
    fn status_and_restart_parse() {
        assert_eq!(kind(&parse("/status")), "status");
        assert_eq!(kind(&parse("/STATUS")), "status");
        assert_eq!(kind(&parse("/stat")), "status");
        assert_eq!(kind(&parse("/STAT")), "status");
        assert_eq!(kind(&parse("/restart")), "restart");
        assert_eq!(kind(&parse("/RESTART")), "restart");
    }

    #[test]
    fn send_splits_session_and_text() {
        match parse("/send mysession hello world") {
            Command::Send { session, text } => {
                assert_eq!(session, "mysession");
                assert_eq!(text, "hello world");
            }
            c => panic!("expected Send, got {}", kind(&c)),
        }
    }

    #[test]
    fn send_without_text_gives_usage_hint() {
        assert_eq!(kind(&parse("/send mysession")), "usage_hint");
    }

    #[test]
    fn tts_verbs_parse() {
        fn verb(cmd: &Command) -> &TtsVerb {
            match cmd {
                Command::Tts(v) => v,
                c => panic!("expected Tts, got {}", kind(c)),
            }
        }
        assert_eq!(verb(&parse("/tts")), &TtsVerb::Status);
        assert_eq!(verb(&parse("/TTS")), &TtsVerb::Status);
        assert_eq!(verb(&parse("/tts status")), &TtsVerb::Status);
        assert_eq!(verb(&parse("/tts off")), &TtsVerb::Off);
        assert_eq!(verb(&parse("/tts OFF")), &TtsVerb::Off);
        assert_eq!(verb(&parse("/tts none")), &TtsVerb::Off);
        assert_eq!(verb(&parse("/tts disable")), &TtsVerb::Off);
        assert_eq!(verb(&parse("/tts say")), &TtsVerb::Say);
        assert_eq!(verb(&parse("/tts winrt")), &TtsVerb::WinRt);
        assert_eq!(verb(&parse("/tts kokoro-local")), &TtsVerb::KokoroLocal);
        assert_eq!(verb(&parse("/tts kokoro_local")), &TtsVerb::KokoroLocal);
        assert_eq!(verb(&parse("/tts local")), &TtsVerb::KokoroLocal);
        assert_eq!(verb(&parse("/tts kokoro-remote")), &TtsVerb::KokoroRemote);
        assert_eq!(verb(&parse("/tts remote")), &TtsVerb::KokoroRemote);
        // Unknown verbs round-trip their arg so the reply can cite it.
        match verb(&parse("/tts banana")) {
            TtsVerb::Unknown(arg) => assert_eq!(arg, "banana"),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn ttsextra_suffix_is_not_tts() {
        // `/ttsextra` must not be mistaken for `/tts` with arg `extra`.
        // strip_cmd requires a whitespace separator; without one we hit
        // the generic `/` fallback → Help.
        assert_eq!(kind(&parse("/ttsextra")), "help");
    }

    #[test]
    fn target_requires_arg() {
        match parse("/target sess") {
            Command::Target { session } => assert_eq!(session, "sess"),
            c => panic!("{}", kind(&c)),
        }
        // Both bare `/target` and `/target ` trim to `/target`; strip_cmd
        // requires whitespace-then-arg, so both fall through to generic help.
        assert_eq!(kind(&parse("/target")), "help");
        assert_eq!(kind(&parse("/target ")), "help");
    }

    #[test]
    fn short_aliases_for_target_new_kill() {
        match parse("/t shell") {
            Command::Target { session } => assert_eq!(session, "shell"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/n shell") {
            Command::New { session } => assert_eq!(session, "shell"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/k shell") {
            Command::Kill { session } => assert_eq!(session, "shell"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/t -") {
            Command::Target { session } => assert_eq!(session, "-"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/t clear") {
            Command::Target { session } => assert_eq!(session, "clear"),
            c => panic!("{}", kind(&c)),
        }
        assert_eq!(kind(&parse("/t")), "help");
        assert_eq!(kind(&parse("/n")), "help");
        assert_eq!(kind(&parse("/k")), "help");
    }

    #[test]
    fn short_aliases_do_not_steal_longer_commands() {
        assert_eq!(kind(&parse("/tts")), "tts");
        assert_eq!(kind(&parse("/tts off")), "tts");
        assert_eq!(kind(&parse("/ttsextra")), "help");
        match parse("/target shell") {
            Command::Target { session } => assert_eq!(session, "shell"),
            c => panic!("{}", kind(&c)),
        }
    }

    #[test]
    fn new_and_kill_require_arg() {
        match parse("/new foo") {
            Command::New { session } => assert_eq!(session, "foo"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/kill foo") {
            Command::Kill { session } => assert_eq!(session, "foo"),
            c => panic!("{}", kind(&c)),
        }
        assert_eq!(kind(&parse("/new")), "help");
        assert_eq!(kind(&parse("/kill")), "help");
    }

    #[test]
    fn newt_is_not_new() {
        assert_eq!(kind(&parse("/newt")), "help");
        assert_eq!(kind(&parse("/killr anything")), "help");
    }

    #[test]
    fn unknown_slash_falls_through_to_help() {
        assert_eq!(kind(&parse("/bogus")), "help");
        assert_eq!(kind(&parse("/ ")), "help");
    }

    #[test]
    fn plain_text_passes_through_trimmed() {
        match parse("  hello there  ") {
            Command::PlainText(s) => assert_eq!(s, "hello there"),
            c => panic!("{}", kind(&c)),
        }
    }

    #[test]
    fn tab_separator_accepted() {
        match parse("/send\tsess\thello") {
            Command::Send { session, text } => {
                assert_eq!(session, "sess");
                assert_eq!(text, "hello");
            }
            c => panic!("{}", kind(&c)),
        }
    }

    #[test]
    fn equals_prefix_stripped_from_user_args() {
        match parse("/kill =demo") {
            Command::Kill { session } => assert_eq!(session, "demo"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/target =foo") {
            Command::Target { session } => assert_eq!(session, "foo"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/new =bar") {
            Command::New { session } => assert_eq!(session, "bar"),
            c => panic!("{}", kind(&c)),
        }
        match parse("/send =foo hi") {
            Command::Send { session, text } => {
                assert_eq!(session, "foo");
                assert_eq!(text, "hi");
            }
            c => panic!("{}", kind(&c)),
        }
    }

    #[test]
    fn format_uptime_shapes() {
        use std::time::Duration;
        assert_eq!(format_uptime(Duration::from_secs(0)), "0s");
        assert_eq!(format_uptime(Duration::from_secs(5)), "5s");
        assert_eq!(format_uptime(Duration::from_secs(65)), "1m 5s");
        assert_eq!(format_uptime(Duration::from_secs(3_661)), "1h 1m 1s");
        assert_eq!(format_uptime(Duration::from_secs(86_461)), "1d 0h 1m 1s");
    }

    #[test]
    fn help_text_appends_autostart_when_configured() {
        let without = help_text(None);
        let with = help_text(Some("demo"));
        assert!(!without.contains("Autostart session:"));
        assert!(with.contains("Autostart session:"));
        assert!(with.contains("demo"));
    }

    #[test]
    fn help_text_escapes_autostart_name() {
        let out = help_text(Some("a&b"));
        assert!(out.contains("a&amp;b"));
    }
}
