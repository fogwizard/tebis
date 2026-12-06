//! Terminal rendering primitives for the wizard.

use std::path::Path;

use console::{Term, measure_text_width, style};

use super::{Autostart, HooksChoice};

fn text_width() -> usize {
    Term::stdout().size().1.clamp(48, 72) as usize
}

pub(super) fn print_welcome() {
    println!();
    println!(
        "{}  {}",
        style("tebis").bold().cyan(),
        style(format!("v{}", env!("CARGO_PKG_VERSION"))).dim(),
    );
    println!(
        "{}",
        style(format!(
            "Telegram → {} bridge · first-run setup",
            crate::platform::multiplexer::BINARY
        ))
        .dim(),
    );
    println!();
}

const WIZARD_STEP_COUNT: u8 = 8;

pub(super) fn step_header(n: u8, title: &str) {
    let width = text_width();
    let prefix = format!("───── Step {n} of {WIZARD_STEP_COUNT} · ");
    let suffix = " ";
    let prefix_w = measure_text_width(&prefix);
    let title_w = measure_text_width(title);
    let trail = width
        .saturating_sub(prefix_w + title_w + suffix.len())
        .max(3);

    println!();
    println!();
    println!(
        "{}{}{}{}",
        style(&prefix).cyan(),
        style(title).bold(),
        suffix,
        style("─".repeat(trail)).dim(),
    );
    println!();
}

pub(super) fn section_divider(label: &str) {
    divider_rule(label);
}

fn divider_rule(label: &str) {
    let width = text_width();
    let prefix = "───── ";
    let suffix = " ";
    let label_w = measure_text_width(label);
    let trail = width
        .saturating_sub(prefix.len() + label_w + suffix.len())
        .max(3);

    println!();
    println!();
    println!(
        "{}{}{}{}",
        style(prefix).cyan(),
        style(label).bold(),
        suffix,
        style("─".repeat(trail)).dim(),
    );
    println!();
}

pub(super) fn note_info(text: &str) {
    println!("{}  {text}", style("ℹ").blue().bold());
}

pub(super) fn note_warn(text: &str) {
    println!("{}  {text}", style("⚠").yellow().bold());
}

fn row(label: &str, value: &str) {
    println!("    {}  {value}", style(format!("{label:<10}")).dim());
}

pub(super) fn mask_secret(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() < 8 {
        return style("(set)").dim().to_string();
    }
    let prefix: String = chars.iter().take(3).collect();
    let mut suffix: Vec<char> = chars.iter().rev().take(3).copied().collect();
    suffix.reverse();
    format!(
        "{prefix}{}{}",
        style("…").dim(),
        suffix.into_iter().collect::<String>()
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "wizard-only helper; flat args map to flat output"
)]
pub(super) fn print_summary(
    client_id: &str,
    client_secret: &str,
    staff_id: Option<&str>,
    sessions: &[String],
    autostart: Option<&Autostart>,
    hooks_mode: HooksChoice,
    inspect_port: Option<u16>,
    voice: Option<&super::VoiceChoice>,
    tts: Option<&super::TtsChoice>,
) {
    divider_rule("Review");
    let masked_secret = mask_secret(client_secret);
    let staff_row = staff_id.unwrap_or("(unset — robot will reply with it)");
    let sessions_row = if sessions.is_empty() {
        style("(any — permissive)").dim().to_string()
    } else {
        sessions.join(", ")
    };
    let autostart_row = autostart.map_or_else(
        || style("(disabled)").dim().to_string(),
        |a| {
            format!(
                "{} · {} · {}",
                a.session,
                style(&a.dir).dim(),
                style(&a.command).italic(),
            )
        },
    );
    let hooks_row = match hooks_mode {
        HooksChoice::Auto => style("auto-install on first message").to_string(),
        HooksChoice::Off => style("(watch terminal output)").dim().to_string(),
    };
    let dashboard_row = inspect_port.map_or_else(
        || style("(disabled)").dim().to_string(),
        |p| {
            format!(
                "http://127.0.0.1:{p}   {}",
                style("edit from the dashboard later").dim(),
            )
        },
    );
    let voice_row = voice.map_or_else(
        || style("(not configured)").dim().to_string(),
        |v| {
            if v.enabled {
                format!("local whisper.cpp · model: {}", style(&v.model).bold())
            } else {
                style("(disabled)").dim().to_string()
            }
        },
    );
    let tts_row = tts.map_or_else(
        || style("(not configured)").dim().to_string(),
        |t| {
            use super::TtsChoice;
            let scope = if t.respond_to_all() {
                "all replies"
            } else {
                "voice replies only"
            };
            match t {
                TtsChoice::Off => style("(disabled)").dim().to_string(),
                TtsChoice::Say { voice, .. } => {
                    format!("macOS `say` · voice: {} · {scope}", style(voice).bold())
                }
                TtsChoice::WinRt { voice, .. } => {
                    let v = if voice.is_empty() {
                        "default"
                    } else {
                        voice.as_str()
                    };
                    format!("Windows WinRT · voice: {} · {scope}", style(v).bold())
                }
                TtsChoice::KokoroLocal { model, voice, .. } => {
                    format!(
                        "Kokoro local · model: {} · voice: {} · {scope}",
                        style(model).bold(),
                        style(voice).bold(),
                    )
                }
                TtsChoice::KokoroRemote { voice, model, .. } => {
                    format!(
                        "Kokoro remote · model: {} · voice: {} · {scope}",
                        style(model).bold(),
                        style(voice).bold(),
                    )
                }
            }
        },
    );
    row("Client ID", client_id);
    row("Secret", &masked_secret);
    row("Staff id", staff_row);
    row("Sessions", &sessions_row);
    row("Agent", &autostart_row);
    row("Hooks", &hooks_row);
    row("Dashboard", &dashboard_row);
    row("Voice in", &voice_row);
    row("Voice out", &tts_row);
    println!();
}

pub(super) fn print_wrote(env_path: &Path) {
    divider_rule("Saved");
    println!(
        "{}  Wrote {}.",
        style("✓").green().bold(),
        style(env_path.display()).bold(),
    );
    println!();
    print_security_tips();
}

pub(super) fn print_manual_start(env_path: &Path, inspect_port: Option<u16>) {
    println!();
    println!("{} Start tebis later with:", style("›").dim());
    println!("    {}", style("tebis").bold());
    println!(
        "  {} auto-loads {} on launch.",
        style("(").dim(),
        style(env_path.display()).dim(),
    );
    println!();
    println!(
        "{} Install as a background service (auto-starts at login):",
        style("›").dim(),
    );
    println!("    {}", style("tebis install").bold());
    println!();
    if let Some(port) = inspect_port {
        println!(
            "{} Dashboard (once running): {}",
            style("›").dim(),
            style(format!("http://127.0.0.1:{port}"))
                .cyan()
                .underlined(),
        );
        println!();
    }
}

fn print_security_tips() {
    println!(
        "{} disable {} in BotFather so your bot can't be added to groups:",
        style("Hardening:").bold().yellow(),
        style("Allow Groups").bold(),
    );
    println!(
        "    {} → your bot → {} → {} → {}",
        style("/mybots").bold(),
        style("Bot Settings").bold(),
        style("Allow Groups?").bold(),
        style("Turn off").bold(),
    );
    println!();
}
