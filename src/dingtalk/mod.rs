//! DingTalk Stream transport. The socket, ACK, and token refresh live in
//! `dingtalk-stream-sdk`. This module turns one callback into a reply target.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use dingtalk_stream::DingTalkStream;
use dingtalk_stream::frames::down_message::callback_message::{
    CallbackMessage, Conversation, MessagePayload, RichTextItem,
};
use dingtalk_stream::frames::up_message::MessageContent;
use dingtalk_stream::frames::up_message::callback_message::{WebhookMessage, WebhookMessageAt};
use dingtalk_stream::frames::up_message::robot_message::{RobotGroupMessage, RobotPrivateMessage};
use dingtalk_stream::frames::{DingTalkGroupConversationId, DingTalkUserId};
use dingtalk_stream::handlers::{LifecycleEvent, LifecycleListener};
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

/// Used only when `DINGTALK_ROBOT_NAME` is unset. Not an account credential.
pub const DEFAULT_ROBOT_NAME: &str = "telegram";

/// Where a reply should land. Webhook is preferred while it is still open;
/// the OpenAPI send is the fallback for hook notifications and expired sessions.
pub struct Outbound {
    stream: Arc<DingTalkStream>,
    webhook: Option<Sender<WebhookMessage>>,
    route: Route,
}

enum Route {
    Private { staff_id: String },
    Group { id: String },
}

impl Outbound {
    pub fn to_staff(stream: Arc<DingTalkStream>, staff_id: impl Into<String>) -> Self {
        Self {
            stream,
            webhook: None,
            route: Route::Private {
                staff_id: staff_id.into(),
            },
        }
    }

    /// Plain text. Callers strip HTML first; this does not log the body.
    pub async fn send_plain(&self, text: &str) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(());
        }
        if let Some(tx) = &self.webhook {
            let message = WebhookMessage {
                content: MessageContent::from(text.to_string()),
                at: WebhookMessageAt::default(),
                send_result_cb: None,
            };
            if tx.send(message).await.is_ok() {
                return Ok(());
            }
        }
        self.send_api(text).await
    }

    async fn send_api(&self, text: &str) -> Result<(), String> {
        let content = MessageContent::from(text.to_string());
        let result = match &self.route {
            Route::Private { staff_id } => {
                self.stream
                    .send_message(RobotPrivateMessage {
                        user_ids: vec![DingTalkUserId(staff_id.clone())],
                        content,
                    })
                    .await
            }
            Route::Group { id } => {
                self.stream
                    .send_message(RobotGroupMessage {
                        group_id: DingTalkGroupConversationId(id.clone()),
                        content,
                    })
                    .await
            }
        };
        result.map_err(|e| e.to_string())
    }
}

pub struct Turn {
    pub staff_id: String,
    pub body: TurnBody,
    pub reply: Outbound,
}

pub enum TurnBody {
    Text(String),
    Unsupported,
}

/// `None` when the callback is not a user message we should answer
/// (missing staff id, group message that did not @ the robot, empty text).
pub fn turn_from(
    message: &CallbackMessage,
    robot_name: &str,
    stream: Arc<DingTalkStream>,
    webhook: Option<Sender<WebhookMessage>>,
) -> Option<Turn> {
    let data = message.data.as_ref()?;
    let staff_id = data.sender.sender_staff_id.as_ref()?.0.clone();
    if staff_id.is_empty() {
        return None;
    }
    let route = match &data.conversation {
        Conversation::Private { .. } => Route::Private {
            staff_id: staff_id.clone(),
        },
        Conversation::Group { id, .. } => {
            if data.is_in_at_list == Some(false) {
                return None;
            }
            Route::Group { id: id.0.clone() }
        }
    };
    let body = match data.payload.as_ref() {
        Some(MessagePayload::Text { text }) => {
            let text = normalize_command(&text.content, robot_name);
            if text.is_empty() {
                return None;
            }
            TurnBody::Text(text)
        }
        Some(MessagePayload::Audio { content }) if !content.recognition.trim().is_empty() => {
            let text = normalize_command(&content.recognition, robot_name);
            if text.is_empty() {
                return None;
            }
            TurnBody::Text(text)
        }
        Some(MessagePayload::RichText { content }) => {
            let mut joined = String::new();
            for item in &content.content {
                if let RichTextItem::Text(text) = item {
                    if !joined.is_empty() {
                        joined.push('\n');
                    }
                    joined.push_str(&text.content);
                }
            }
            let text = normalize_command(&joined, robot_name);
            if text.is_empty() {
                return None;
            }
            TurnBody::Text(text)
        }
        _ => TurnBody::Unsupported,
    };
    Some(Turn {
        staff_id,
        body,
        reply: Outbound {
            stream,
            webhook,
            route,
        },
    })
}

/// Drop a leading `@robot` mention. Group text sometimes includes it.
pub fn normalize_command(raw: &str, robot_name: &str) -> String {
    let mut text = raw.trim().to_string();
    let mention = format!("@{robot_name}");
    if let Some(rest) = text.strip_prefix(&mention) {
        text = rest.trim().to_string();
    }
    text
}

/// Surfaces connect/auth failures. The SDK logs through the `log` crate,
/// which this process does not subscribe to.
pub struct TraceLife {
    pub shutdown: CancellationToken,
    pub auth_failed: Arc<AtomicBool>,
}

#[async_trait]
impl LifecycleListener for TraceLife {
    async fn on_event<'a>(&self, _client: Arc<DingTalkStream>, event: LifecycleEvent<'a>) {
        match event {
            LifecycleEvent::Connected { .. } => {
                tracing::info!("DingTalk stream connected");
            }
            LifecycleEvent::Disconnected { result } => match result {
                Err(err) => {
                    let msg = err.to_string();
                    tracing::error!(err = %msg, "DingTalk stream disconnected");
                    // Bad client id/secret will never succeed on retry.
                    if msg.contains("InvalidAuthentication")
                        || msg.contains("invalidClient")
                        || msg.contains("clientSecret")
                    {
                        self.auth_failed.store(true, Ordering::Relaxed);
                        self.shutdown.cancel();
                    }
                }
                Ok(()) => tracing::info!("DingTalk stream closed"),
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_command;

    #[test]
    fn strips_robot_mention() {
        assert_eq!(
            normalize_command("  @telegram /help  ", "telegram"),
            "/help"
        );
        assert_eq!(normalize_command("hello", "telegram"), "hello");
    }
}
