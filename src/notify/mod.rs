//! Inbound-notify listener (via `platform::peer_listener` — UDS on Unix,
//! Named Pipe on Windows) + `Forwarder` sink to DingTalk. Both transports
//! share the byte cap, newline framing, drain plumbing, and tracker-spawn;
//! see `platform::peer_listener` for the per-OS peer defense.

mod format;
mod listener;
mod markdown;

pub use listener::spawn;

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;

use dingtalk_stream::DingTalkStream;

use crate::bridge::typing::TypingRegistry;

pub struct NotifyConfig {
    pub socket_path: PathBuf,
    /// DingTalk staff id that receives hook replies.
    pub chat_id: String,
}

/// Hook wire format. `kind` renders as a `[tag]` prefix; unknown → no tag.
#[derive(Deserialize, Debug, Clone)]
pub struct Payload {
    pub text: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ForwardError {
    #[error("delivery failed: {0}")]
    Delivery(String),
}

/// Test seam: production wires `DingForwarder`; tests inject a recorder.
pub trait Forwarder: Send + Sync + 'static {
    fn forward(
        &self,
        payload: Payload,
    ) -> impl std::future::Future<Output = Result<(), ForwardError>> + Send;
}

pub struct DingForwarder {
    stream: Arc<DingTalkStream>,
    staff_id: String,
    typing: Arc<TypingRegistry>,
}

impl DingForwarder {
    pub fn new(stream: Arc<DingTalkStream>, staff_id: String, typing: Arc<TypingRegistry>) -> Self {
        Self {
            stream,
            staff_id,
            typing,
        }
    }
}

impl Forwarder for DingForwarder {
    async fn forward(&self, payload: Payload) -> Result<(), ForwardError> {
        let body = crate::bridge::strip_html_for_tts(&format::body(&payload));
        self.typing.cancel(&self.staff_id);
        crate::dingtalk::Outbound::to_staff(self.stream.clone(), self.staff_id.clone())
            .send_plain(&body)
            .await
            .map_err(ForwardError::Delivery)
    }
}
