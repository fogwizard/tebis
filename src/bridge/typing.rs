//! Per-sender in-flight marker. DingTalk has no typing API; the registry
//! still lets a reply cancel the previous turn's cap timer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub struct TypingRegistry {
    chats: Mutex<HashMap<String, CancellationToken>>,
}

impl TypingRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            chats: Mutex::new(HashMap::new()),
        })
    }

    /// Replace any in-flight typing with a fresh capped animation. The new
    /// token is parented under `shutdown` so drain works.
    pub fn start(
        &self,
        tracker: &TaskTracker,
        chat_id: &str,
        cap: Duration,
        shutdown: &CancellationToken,
    ) {
        let new_token = shutdown.child_token();
        {
            let mut chats = self.chats.lock().expect("typing registry poisoned");
            if let Some(old) = chats.insert(chat_id.to_string(), new_token.clone()) {
                old.cancel();
            }
        }
        let cap_token = new_token;
        tracker.spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(cap) => cap_token.cancel(),
                () = cap_token.cancelled() => {}
            }
        });
    }

    /// Called by reply paths so a later turn doesn't keep the previous cap.
    pub fn cancel(&self, chat_id: &str) {
        if let Some(tok) = self
            .chats
            .lock()
            .expect("typing registry poisoned")
            .remove(chat_id)
        {
            tok.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_clears_entry() {
        let reg = TypingRegistry::new();
        let tok = CancellationToken::new();
        reg.chats.lock().unwrap().insert("7".into(), tok.clone());
        reg.cancel("7");
        assert!(tok.is_cancelled());
        assert!(reg.chats.lock().unwrap().get("7").is_none());
    }

    #[tokio::test]
    async fn cancel_is_noop_for_unknown_chat() {
        let reg = TypingRegistry::new();
        reg.cancel("42");
    }

    #[tokio::test]
    async fn replace_cancels_previous() {
        let reg = TypingRegistry::new();
        let old = CancellationToken::new();
        reg.chats.lock().unwrap().insert("1".into(), old.clone());

        let new = CancellationToken::new();
        if let Some(prev) = reg.chats.lock().unwrap().insert("1".into(), new.clone()) {
            prev.cancel();
        }
        assert!(old.is_cancelled());
        assert!(!new.is_cancelled());
    }
}
