//! Step 2 — optional DingTalk staff id. Empty leaves the bot unlocked-but-inert.

use anyhow::{Context, Result};
use console::style;
use dialoguer::Input;
use dialoguer::theme::ColorfulTheme;

use super::super::ui;

pub(in crate::setup) fn step_user_id(
    theme: &ColorfulTheme,
    existing: Option<&str>,
) -> Result<Option<String>> {
    ui::step_header(2, "Lock the robot to your staff id");
    println!(
        "DingTalk nicks can change, so tebis trusts only {}.",
        style("senderStaffId").bold(),
    );
    println!("Leave this blank for now. The robot replies with your staff id");
    println!("the first time you message it, and ignores the command.");
    println!();

    let mut prompt = Input::<String>::with_theme(theme)
        .with_prompt("Staff id (empty to skip)")
        .allow_empty(true)
        .validate_with(|s: &String| -> std::result::Result<(), &'static str> {
            let s = s.trim();
            if s.is_empty() {
                return Ok(());
            }
            if s.chars().any(char::is_whitespace) || s.len() > 128 {
                Err("one id, at most 128 characters, no spaces")
            } else {
                Ok(())
            }
        });
    if let Some(id) = existing.filter(|s| !s.is_empty()) {
        prompt = prompt.default(id.to_string());
    }
    let value = prompt.interact_text().context("prompt: staff id")?;
    let value = value.trim().to_string();
    if value.is_empty() {
        Ok(None)
    } else {
        Ok(Some(value))
    }
}
