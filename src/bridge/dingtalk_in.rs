//! DingTalk callback → `handle_update`. Returns immediately so the SDK can ACK.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use dingtalk_stream::frames::down_message::MessageTopic;
use dingtalk_stream::frames::up_message::callback_message::WebhookMessage;
use dingtalk_stream::handlers::{CallbackHandler, Resp};
use dingtalk_stream::{DingTalkStream, TOPIC_ROBOT};
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::HandlerContext;
use crate::audio::AudioSubsystem;
use crate::bridge::session::SessionState;
use crate::bridge::typing::TypingRegistry;
use crate::bridge::voice_pref::VoicePref;
use crate::dingtalk::{self, TurnBody};
use crate::metrics::Metrics;
use crate::mlx_serve;
use crate::platform::multiplexer::Mux;
use crate::security;

pub struct RobotHandler {
    pub topic: MessageTopic,
    pub allowed_staff_id: Option<Arc<str>>,
    pub robot_name: Arc<str>,
    pub tmux: Arc<Mux>,
    pub session: Arc<SessionState>,
    pub started_at: Instant,
    pub metrics: Arc<Metrics>,
    pub tracker: TaskTracker,
    pub shutdown: CancellationToken,
    pub audio: Option<Arc<AudioSubsystem>>,
    pub env_file_path: Option<PathBuf>,
    pub typing: Arc<TypingRegistry>,
    pub voice_pref: Arc<VoicePref>,
    pub mlx: Option<Arc<mlx_serve::Client>>,
}

impl RobotHandler {
    pub fn topic() -> MessageTopic {
        MessageTopic::Callback(TOPIC_ROBOT.to_string())
    }
}

#[async_trait]
impl CallbackHandler for RobotHandler {
    async fn process(
        &self,
        client: Arc<DingTalkStream>,
        message: &dingtalk_stream::frames::down_message::callback_message::CallbackMessage,
        webhook: Option<Sender<WebhookMessage>>,
    ) -> Result<Resp, dingtalk_stream::handlers::Error> {
        let Some(turn) = dingtalk::turn_from(message, &self.robot_name, client, webhook) else {
            return Ok(Resp::Text(String::new()));
        };
        let allowed = self.allowed_staff_id.as_deref().unwrap_or("");
        if allowed.is_empty() {
            let id = turn.staff_id.clone();
            tracing::warn!(
                staff_id = %id,
                "DINGTALK_ALLOWED_STAFF_ID is unset — command dropped"
            );
            self.tracker.spawn(async move {
                let body = format!(
                    "Set DINGTALK_ALLOWED_STAFF_ID={id} in the tebis env file, then restart."
                );
                if let Err(e) = turn.reply.send_plain(&body).await {
                    tracing::error!(err = %e, "Failed to send staff-id hint");
                }
            });
            return Ok(Resp::Text(String::new()));
        }
        if !security::is_authorized(&turn.staff_id, allowed) {
            return Ok(Resp::Text(String::new()));
        }
        let staff_id = turn.staff_id;
        let ctx = HandlerContext {
            reply: turn.reply,
            tmux: self.tmux.clone(),
            session: self.session.clone(),
            started_at: self.started_at,
            metrics: self.metrics.clone(),
            tracker: self.tracker.clone(),
            shutdown: self.shutdown.clone(),
            audio: self.audio.clone(),
            env_file_path: self.env_file_path.clone(),
            typing: self.typing.clone(),
            voice_pref: self.voice_pref.clone(),
            mlx: self.mlx.clone(),
        };
        match turn.body {
            TurnBody::Text(text) => {
                tracing::debug!(staff_id = %staff_id, bytes = text.len(), "Received text message");
                self.tracker
                    .spawn(super::handle_update(ctx, staff_id, text));
            }
            TurnBody::Unsupported => {
                self.tracker.spawn(async move {
                    ctx.reply
                        .send_plain("Send a text message. Voice files are not accepted.")
                        .await
                        .ok();
                });
            }
        }
        Ok(Resp::Text(String::new()))
    }

    fn topic(&self) -> &MessageTopic {
        &self.topic
    }
}
