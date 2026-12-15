//! OpenAI-compatible chat client for a local mlx-serve node.
//!
//! Used when DingTalk plain text has no `/target` session: the bridge
//! POSTs `/v1/chat/completions` and replies with one message.

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

#[derive(Clone)]
pub struct MlxServeConfig {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub max_tokens: u32,
    pub timeout: Duration,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    cfg: MlxServeConfig,
}

impl Client {
    pub fn new(cfg: MlxServeConfig) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(cfg.timeout)
            .user_agent(concat!("tebis/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { http, cfg })
    }

    /// One-shot chat completion (non-streaming — one DingTalk message).
    pub async fn chat(&self, user_text: &str) -> Result<String, String> {
        let url = format!(
            "{}/v1/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        );
        let body = json!({
            "model": self.cfg.model,
            "messages": [{"role": "user", "content": user_text}],
            "max_tokens": self.cfg.max_tokens,
            "stream": false,
            "enable_thinking": false,
        });
        let res = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.cfg.api_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
        let parsed: ChatResponse = res.json().await.map_err(|e| e.to_string())?;
        let text = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .unwrap_or_default();
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("mlx-serve returned an empty completion".to_string());
        }
        Ok(text)
    }

    pub fn base_url(&self) -> &str {
        &self.cfg.base_url
    }

    pub fn model(&self) -> &str {
        &self.cfg.model
    }
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Deserialize)]
struct ChatMessage {
    content: Option<String>,
}
