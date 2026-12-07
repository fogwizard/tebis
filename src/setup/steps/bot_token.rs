//! Step 1 — DingTalk client id and client secret.

use anyhow::{Context, Result};
use console::style;
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Input};

use super::super::ui;

pub(in crate::setup) struct DingCreds {
    pub(in crate::setup) client_id: String,
    pub(in crate::setup) client_secret: String,
    pub(in crate::setup) app_id: Option<String>,
}

pub(in crate::setup) fn step_bot_token(
    theme: &ColorfulTheme,
    existing_id: Option<&str>,
    existing_secret: Option<&str>,
    existing_app_id: Option<&str>,
) -> Result<DingCreds> {
    ui::step_header(1, "DingTalk Stream credentials");

    if let (Some(id), Some(secret)) = (existing_id, existing_secret)
        && validate_client_id(id).is_ok()
        && validate_secret(secret).is_ok()
    {
        println!(
            "Current client id: {}    secret: {}",
            style(id).bold(),
            style(ui::mask_secret(secret)).bold(),
        );
        println!();
        if Confirm::with_theme(theme)
            .with_prompt("Keep the current client id and secret?")
            .default(true)
            .interact()
            .context("prompt: keep credentials")?
        {
            return Ok(DingCreds {
                client_id: id.to_string(),
                client_secret: secret.to_string(),
                app_id: existing_app_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            });
        }
        println!();
    }

    println!(
        "From the DingTalk developer console, copy the app {} and {}.",
        style("Client ID").bold(),
        style("Client Secret").bold(),
    );
    println!("Stream mode uses those two values. The console app id is optional.");
    println!();

    let mut id_prompt = Input::<String>::with_theme(theme)
        .with_prompt("Client ID")
        .validate_with(|s: &String| validate_client_id(s));
    if let Some(id) = existing_id.filter(|s| validate_client_id(s).is_ok()) {
        id_prompt = id_prompt.default(id.to_string());
    }
    let client_id = id_prompt.interact_text().context("prompt: client id")?;
    let client_secret = Input::<String>::with_theme(theme)
        .with_prompt("Client Secret")
        .validate_with(|s: &String| validate_secret(s))
        .interact_text()
        .context("prompt: client secret")?;
    let mut app_prompt = Input::<String>::with_theme(theme)
        .with_prompt("App ID (empty to skip)")
        .allow_empty(true)
        .validate_with(|s: &String| validate_app_id(s));
    if let Some(id) = existing_app_id.map(str::trim).filter(|s| !s.is_empty()) {
        app_prompt = app_prompt.default(id.to_string());
    }
    let app_id = app_prompt.interact_text().context("prompt: app id")?;
    let app_id = app_id.trim().to_string();
    let app_id = if app_id.is_empty() {
        None
    } else {
        Some(app_id)
    };
    Ok(DingCreds {
        client_id,
        client_secret,
        app_id,
    })
}

pub(in crate::setup) fn validate_app_id(s: &str) -> std::result::Result<(), &'static str> {
    let s = s.trim();
    if s.is_empty() || (s.len() <= 64 && !s.chars().any(char::is_whitespace)) {
        Ok(())
    } else {
        Err("app id must be one token, at most 64 characters")
    }
}

pub(in crate::setup) fn validate_client_id(s: &str) -> std::result::Result<(), &'static str> {
    if (8..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err("client id must be 8–64 letters or digits")
    }
}

pub(in crate::setup) fn validate_secret(s: &str) -> std::result::Result<(), &'static str> {
    if s.len() >= 8
        && !s.chars().any(char::is_whitespace)
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(())
    } else {
        Err("client secret looks truncated or contains whitespace")
    }
}

#[cfg(test)]
mod tests {
    use super::{validate_app_id, validate_client_id, validate_secret};

    #[test]
    fn accepts_client_id_and_secret() {
        assert!(validate_client_id("dingexampleid01").is_ok());
        assert!(validate_secret("abcdefgh-SECRET_value1").is_ok());
        assert!(validate_app_id("").is_ok());
        assert!(validate_app_id("00000000-0000-0000-0000-000000000000").is_ok());
    }

    #[test]
    fn rejects_bad_shapes() {
        assert!(validate_client_id("").is_err());
        assert!(validate_client_id("has space").is_err());
        assert!(validate_client_id("short").is_err());
        assert!(validate_secret("").is_err());
        assert!(validate_secret("short").is_err());
        assert!(validate_secret("has space here").is_err());
    }
}
