"""Python side of the crypto interop gate. Run from repo root."""
import base64
import json
import os
import sys

sys.path.insert(0, os.path.join(os.getcwd(), "apps", "ai-engine", "app"))
from crypto_utils import _get_master_key, decrypt_secret  # noqa: E402
from cryptography.hazmat.primitives.ciphers.aead import AESGCM  # noqa: E402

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
