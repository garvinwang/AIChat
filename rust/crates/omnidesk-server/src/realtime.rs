//! Realtime fan-out placeholders until P3 replaces Socket.IO with native
//! WebSocket + Redis Pub/Sub (task 4.3).

use serde_json::Value;

pub fn emit_conversation_updated(conversation_id: &str, payload: Value) {
    tracing::debug!(
        conversation_id,
        payload = %payload,
        "realtime conversation:updated (stub; WS wired in P3)"
    );
}

pub fn emit_lead_captured(payload: Value) {
    tracing::debug!(payload = %payload, "realtime lead:captured (stub; WS wired in P3)");
}
