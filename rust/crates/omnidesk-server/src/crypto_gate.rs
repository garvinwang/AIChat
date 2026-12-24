//! Cross-language crypto interop gate (Node <-> Python <-> Rust).
//! Prints a JSON object consumed by `rust/scripts/crypto_interop_gate.sh`.

use crate::config::Config;
use crate::crypto::{AdminJwtPayload, Crypto};
use serde_json::json;

pub const PLAINTEXT: &str = "interop-sample-中文-123";
pub const GATE_SITE_KEY: &str = "sk_live_gate";
pub const GATE_CONV_ID: &str = "conv-1";
pub const GATE_UID: &str = "uid-1";

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = Config::from_env()?;
    let sync_secret = Crypto::resolve_sync_secret(&cfg.jwt_secret);
    let c = Crypto::new(cfg.master_key, &cfg.jwt_secret, &sync_secret);

    let node_enc = std::env::var("NODE_ENC").ok();
    let py_enc = std::env::var("PY_ENC").ok();
    let node_jwt = std::env::var("NODE_JWT").ok();
    let node_handoff = std::env::var("NODE_HANDOFF").ok();

    let now = chrono::Utc::now().timestamp();
    let payload = AdminJwtPayload {
        sub: "u1".into(),
        username: "admin".into(),
        name: "Gate Admin".into(),
        role: "super_admin".into(),
        tenant_id: "11111111-1111-4111-8111-111111111111".into(),
        iat: now,
        exp: now + 3600,
    };

    let out = json!({
        "plaintext": PLAINTEXT,
        "rust_enc": c.encrypt(PLAINTEXT),
        "rust_jwt": c.sign_jwt(&payload),
        "rust_hmac": c.sign_sync_token(GATE_SITE_KEY, GATE_CONV_ID, GATE_UID),
        "rust_decrypt_node": node_enc.map(|x| c.decrypt(&x).ok()),
        "rust_decrypt_py": py_enc.map(|x| c.decrypt(&x).ok()),
        "rust_verify_node_jwt": node_jwt.map(|t| c.verify_jwt(&t)),
        "rust_verify_node_handoff": node_handoff
            .map(|t| c.verify_handoff_auth_token(GATE_SITE_KEY, GATE_UID, &t)),
    });
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}
