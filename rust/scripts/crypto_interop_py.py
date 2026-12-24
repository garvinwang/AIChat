"""Python side of the crypto interop gate. Standalone (no legacy apps/ai-engine import)."""
import base64
import hashlib
import json
import os

from cryptography.hazmat.primitives.ciphers.aead import AESGCM


def _get_master_key() -> bytes:
    raw = os.getenv("APP_MASTER_KEY", "omnidesk_dev_master_key_replace_in_prod_32bytes")
    return hashlib.sha256(raw.encode("utf-8")).digest()


def decrypt_secret(ciphertext: str | None) -> str:
    if not ciphertext:
        return ""
    if not ciphertext.startswith("v1:"):
        return ciphertext
    parts = ciphertext.split(":")
    if len(parts) != 4:
        raise ValueError("Invalid encrypted payload format")
    iv = base64.b64decode(parts[1])
    tag = base64.b64decode(parts[2])
    data = base64.b64decode(parts[3])
    aesgcm = AESGCM(_get_master_key())
    return aesgcm.decrypt(iv, data + tag, None).decode("utf-8")


plaintext = "interop-sample-中文-123"
iv = os.urandom(12)
ct = AESGCM(_get_master_key()).encrypt(iv, plaintext.encode("utf-8"), None)
data, tag = ct[:-16], ct[-16:]
py_enc = "v1:{}:{}:{}".format(
    base64.b64encode(iv).decode(),
    base64.b64encode(tag).decode(),
    base64.b64encode(data).decode(),
)

rust_enc = os.environ["RUST_ENC"]
node_enc = os.environ["NODE_ENC"]
out = {
    "py_enc": py_enc,
    "py_decrypt_rust": decrypt_secret(rust_enc),
    "py_decrypt_node": decrypt_secret(node_enc),
}
print(json.dumps(out))
