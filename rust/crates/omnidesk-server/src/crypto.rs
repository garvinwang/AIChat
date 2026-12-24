//! Byte-compatible crypto port of apps/api/src/common/crypto.service.ts and
//! apps/ai-engine/app/crypto_utils.py.
//!
//! - AES-256-GCM: key = sha256(APP_MASTER_KEY utf8), 12-byte IV,
//!   ciphertext `v1:{iv_b64}:{tag_b64}:{data_b64}`; only `v1:`-prefixed values are decrypted.
//! - JWT HS256: header `{"alg":"HS256","typ":"JWT"}`, HMAC-SHA256 with JWT_SECRET, base64url (no pad).
//! - HMAC-SHA256 syncToken: `sync:{siteKey}:{conversationId}:{visitorUid}` hex digest.
//! - HMAC-SHA256 handoff auth: `{exp}.{hex(hmac("hauth:{siteKey}:{externalUserId}:{exp}"))}`.
//! - Passwords: `scrypt:{salt_hex}:{derived_hex}` (scrypt N=16384,r=8,p=1,len=64, salt as utf8).

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

pub const SYNC_SECRET_FALLBACK: &str = "omnidesk-widget-sync-fallback-key";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminJwtPayload {
    pub sub: String,
    pub username: String,
    pub name: String,
    pub role: String,
    pub tenant_id: String,
    pub iat: i64,
    pub exp: i64,
}

/// Byte-compatible port of gateway.py `decrypt_secret` (aes-256-gcm, key =
/// sha256(APP_MASTER_KEY), payload `v1:{iv_b64}:{tag_b64}:{data_b64}`). Non-`v1:` values
/// are returned verbatim.
pub fn decrypt_secret_with_key(master_key: &[u8; 32], ciphertext: &str) -> Result<String, String> {
    if ciphertext.is_empty() {
        return Ok(String::new());
    }
    if !ciphertext.starts_with("v1:") {
        return Ok(ciphertext.to_string());
    }
    let parts: Vec<&str> = ciphertext.split(':').collect();
    if parts.len() != 4 {
        return Err("Invalid encrypted payload format".to_string());
    }
    let iv = STANDARD.decode(parts[1]).map_err(|e| e.to_string())?;
    let tag = STANDARD.decode(parts[2]).map_err(|e| e.to_string())?;
    let data = STANDARD.decode(parts[3]).map_err(|e| e.to_string())?;
    if iv.len() != 12 || tag.len() != 16 {
        return Err("Invalid encrypted payload format".to_string());
    }
    let mut combined = data;
    combined.extend_from_slice(&tag);
    let cipher = Aes256Gcm::new_from_slice(master_key).expect("key length");
    let plaintext = cipher
        .decrypt(Nonce::from_slice(&iv), combined.as_ref())
        .map_err(|_| "Decryption failed".to_string())?;
    String::from_utf8(plaintext).map_err(|e| e.to_string())
}

pub struct Crypto {
    master_key: [u8; 32],
    jwt_secret: String,
    sync_secret: String,
}

impl Crypto {
    pub fn new(master_key: [u8; 32], jwt_secret: &str, sync_secret: &str) -> Self {
        Self {
            master_key,
            jwt_secret: jwt_secret.to_string(),
            sync_secret: sync_secret.to_string(),
        }
    }

    /// syncSecret = JWT_SECRET || SESSION_SECRET || ENCRYPTION_KEY || fallback.
    pub fn resolve_sync_secret(jwt_secret: &str) -> String {
        if !jwt_secret.is_empty() {
            jwt_secret.to_string()
        } else {
            SYNC_SECRET_FALLBACK.to_string()
        }
    }

    pub fn encrypt(&self, plaintext: &str) -> String {
        let cipher = Aes256Gcm::new_from_slice(&self.master_key).expect("key length");
        let mut iv = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut iv);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&iv), plaintext.as_bytes())
            .expect("encrypt");
        // aes-gcm appends the 16-byte tag to the ciphertext.
        let split = ciphertext.len() - 16;
        let data = &ciphertext[..split];
        let tag = &ciphertext[split..];
        format!(
            "v1:{}:{}:{}",
            STANDARD.encode(iv),
            STANDARD.encode(tag),
            STANDARD.encode(data)
        )
    }

    pub fn decrypt(&self, ciphertext: &str) -> Result<String, String> {
        decrypt_secret_with_key(&self.master_key, ciphertext)
    }

    pub fn sign_jwt(&self, payload: &AdminJwtPayload) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let body_json = serde_json::to_string(payload).expect("serialize jwt payload");
        let body = URL_SAFE_NO_PAD.encode(body_json.as_bytes());
        let signing_input = format!("{header}.{body}");
        let sig = hmac_sha256_hex(self.jwt_secret.as_bytes(), signing_input.as_bytes());
        // Node uses base64url for the signature (hex above is converted below).
        let sig_bytes = hex::decode(sig).expect("hex");
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig_bytes);
        format!("{signing_input}.{sig_b64}")
    }

    pub fn sign_admin_jwt(
        &self,
        sub: &str,
        username: &str,
        name: &str,
        role: &str,
        tenant_id: &str,
        ttl_sec: i64,
    ) -> String {
        let now = chrono::Utc::now().timestamp();
        let payload = AdminJwtPayload {
            sub: sub.to_string(),
            username: username.to_string(),
            name: name.to_string(),
            role: role.to_string(),
            tenant_id: tenant_id.to_string(),
            iat: now,
            exp: now + ttl_sec,
        };
        self.sign_jwt(&payload)
    }

    pub fn verify_jwt(&self, token: &str) -> Option<AdminJwtPayload> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return None;
        }
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let expected = hmac_sha256_raw(self.jwt_secret.as_bytes(), signing_input.as_bytes());
        let Ok(provided) = URL_SAFE_NO_PAD.decode(parts[2]) else {
            return None;
        };
        if !constant_time_eq(&expected, &provided) {
            return None;
        }
        let Ok(body_bytes) = URL_SAFE_NO_PAD.decode(parts[1]) else {
            return None;
        };
        let Ok(payload) = serde_json::from_slice::<AdminJwtPayload>(&body_bytes) else {
            return None;
        };
        let now = chrono::Utc::now().timestamp();
        if payload.exp == 0 || payload.exp < now {
            return None;
        }
        Some(payload)
    }

    pub fn sign_sync_token(&self, site_key: &str, conversation_id: &str, visitor_uid: &str) -> String {
        let input = format!("sync:{site_key}:{conversation_id}:{visitor_uid}");
        hmac_sha256_hex(self.sync_secret.as_bytes(), input.as_bytes())
    }

    pub fn verify_sync_token(
        &self,
        site_key: &str,
        conversation_id: &str,
        visitor_uid: &str,
        token: &str,
    ) -> bool {
        if site_key.is_empty() || conversation_id.is_empty() || visitor_uid.is_empty() || token.is_empty() {
            return false;
        }
        let expected = self.sign_sync_token(site_key, conversation_id, visitor_uid);
        constant_time_eq(expected.as_bytes(), token.as_bytes())
    }

    pub fn sign_handoff_auth_token(&self, site_key: &str, external_user_id: &str, ttl_sec: i64) -> String {
        let exp = chrono::Utc::now().timestamp() + ttl_sec;
        let input = format!("hauth:{site_key}:{external_user_id}:{exp}");
        let sig = hmac_sha256_hex(self.sync_secret.as_bytes(), input.as_bytes());
        format!("{exp}.{sig}")
    }

    pub fn verify_handoff_auth_token(&self, site_key: &str, external_user_id: &str, token: &str) -> bool {
        if site_key.is_empty() || external_user_id.is_empty() || token.is_empty() {
            return false;
        }
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 2 {
            return false;
        }
        let Ok(exp) = parts[0].parse::<i64>() else {
            return false;
        };
        if chrono::Utc::now().timestamp() > exp {
            return false;
        }
        let input = format!("hauth:{site_key}:{external_user_id}:{exp}");
        let expected = hmac_sha256_hex(self.sync_secret.as_bytes(), input.as_bytes());
        constant_time_eq(expected.as_bytes(), parts[1].as_bytes())
    }
}

pub fn hmac_sha256_raw(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    hex::encode(hmac_sha256_raw(key, data))
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn sha256_hex(input: &[u8]) -> String {
    hex::encode(Sha256::digest(input))
}

/// scrypt password hash in Node's format: `scrypt:{salt_hex}:{derived_hex}`.
pub fn hash_password(password: &str) -> String {
    let mut salt_bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt_bytes);
    let salt = hex::encode(salt_bytes);
    let derived = scrypt_derive(password, &salt);
    format!("scrypt:{salt}:{derived}")
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split(':').collect();
    if parts.len() != 3 || parts[0] != "scrypt" {
        return false;
    }
    let derived = scrypt_derive(password, parts[1]);
    constant_time_eq(derived.as_bytes(), parts[2].as_bytes())
}

fn scrypt_derive(password: &str, salt: &str) -> String {
    use scrypt::{scrypt, Params};
    // Node scryptSync defaults: N=16384 (log_n=14), r=8, p=1, keylen=64.
    let params = Params::new(14, 8, 1, 64).expect("scrypt params");
    let mut out = [0u8; 64];
    scrypt(password.as_bytes(), salt.as_bytes(), &params, &mut out).expect("scrypt");
    hex::encode(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crypto() -> Crypto {
        let key: [u8; 32] = Sha256::digest(b"test-master-key").into();
        Crypto::new(key, "test-jwt-secret", "test-jwt-secret")
    }

    #[test]
    fn aes_roundtrip_and_plaintext_passthrough() {
        let c = crypto();
        let enc = c.encrypt("sk-secret-123");
        assert!(enc.starts_with("v1:"));
        assert_eq!(c.decrypt(&enc).unwrap(), "sk-secret-123");
        // Non-v1 values are returned as-is (hmac_secret_enc is plaintext).
        assert_eq!(c.decrypt("whsec_plain").unwrap(), "whsec_plain");
        assert_eq!(c.decrypt("").unwrap(), "");
    }

    #[test]
    fn jwt_roundtrip() {
        let c = crypto();
        let now = chrono::Utc::now().timestamp();
        let p = AdminJwtPayload {
            sub: "u1".into(),
            username: "admin".into(),
            name: "Admin".into(),
            role: "super_admin".into(),
            tenant_id: "11111111-1111-4111-8111-111111111111".into(),
            iat: now,
            exp: now + 3600,
        };
        let token = c.sign_jwt(&p);
        let parsed = c.verify_jwt(&token).expect("valid jwt");
        assert_eq!(parsed.username, "admin");
        assert!(c.verify_jwt("not.a.token").is_none());
    }

    #[test]
    fn sync_token_deterministic() {
        let c = crypto();
        let t = c.sign_sync_token("sk_live_x", "conv-1", "visitor-1");
        assert_eq!(t.len(), 64); // hex sha256
        assert!(c.verify_sync_token("sk_live_x", "conv-1", "visitor-1", &t));
        assert!(!c.verify_sync_token("sk_live_x", "conv-1", "visitor-2", &t));
    }

    #[test]
    fn handoff_auth_roundtrip() {
        let c = crypto();
        let t = c.sign_handoff_auth_token("sk_live_x", "user-1", 3600);
        assert!(c.verify_handoff_auth_token("sk_live_x", "user-1", &t));
        assert!(!c.verify_handoff_auth_token("sk_live_x", "user-2", &t));
    }

    #[test]
    fn password_hash_roundtrip() {
        let stored = hash_password("admin123");
        assert!(stored.starts_with("scrypt:"));
        assert!(verify_password("admin123", &stored));
        assert!(!verify_password("wrong", &stored));
    }
}
