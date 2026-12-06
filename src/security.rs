//! Auth gate. Drops messages from anyone other than the configured staff id.
//! Nicks are mutable, so they are never an identity.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Per-sender unauthorized-log cooldown so a stranger can't fill the journal.
const UNAUTHORIZED_LOG_COOLDOWN: Duration = Duration::from_secs(300);

/// Authorize by DingTalk `senderStaffId` only.
pub fn is_authorized(staff_id: &str, allowed_staff_id: &str) -> bool {
    if staff_id.is_empty() || staff_id != allowed_staff_id {
        if should_log_unauthorized(staff_id) {
            tracing::warn!(
                unauthorized_staff_id = staff_id,
                "Unauthorized message — silently dropping (further rejections from this id suppressed for 5 min)"
            );
        }
        return false;
    }
    true
}

/// Soft cap so an id-rotating attacker can't grow the map unbounded.
const SEEN_SOFT_CAP: usize = 1024;

fn should_log_unauthorized(staff_id: &str) -> bool {
    static SEEN: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut guard) = seen.lock() else {
        return true;
    };
    let now = Instant::now();
    if guard.len() >= SEEN_SOFT_CAP {
        guard.retain(|_, last| now.duration_since(*last) < UNAUTHORIZED_LOG_COOLDOWN);
    }
    match guard.get(staff_id) {
        Some(last) if now.duration_since(*last) < UNAUTHORIZED_LOG_COOLDOWN => false,
        _ => {
            guard.insert(staff_id.to_string(), now);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_log_cooldown_suppresses_repeats() {
        let attacker = "staff-999-001";
        let other = "staff-999-002";
        assert!(should_log_unauthorized(attacker), "first must log");
        assert!(
            !should_log_unauthorized(attacker),
            "second within cooldown must suppress"
        );
        assert!(
            should_log_unauthorized(other),
            "different sender is independent"
        );
    }

    #[test]
    fn only_exact_staff_id_passes() {
        assert!(is_authorized("16650", "16650"));
        assert!(!is_authorized("16651", "16650"));
        assert!(!is_authorized("", "16650"));
    }
}
