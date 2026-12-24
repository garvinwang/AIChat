#!/usr/bin/env bash
# Cross-language crypto interop gate (Node <-> Python <-> Rust).
# Verifies byte-compatible AES-256-GCM (v1:...), JWT HS256 and HMAC-SHA256 syncToken.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="${BIN:-$ROOT/rust/target/debug/omnidesk-server}"

export APP_MASTER_KEY="interop-gate-master-key-0123456789"
export JWT_SECRET="interop-gate-jwt-secret-0123456789"
export INTERNAL_API_TOKEN="interop-gate-internal-token-0123456789"
export NODE_ENV="development"

json_get() {
  python3 -c "import json,sys; d=json.loads(sys.stdin.read()); v=d.get('$1'); print(v if isinstance(v,str) else json.dumps(v,ensure_ascii=False))"
}

# 1) Rust produces its enc / jwt / hmac; Node produces its own vectors.
RUST1="$(cd "$ROOT" && "$BIN" --mode crypto-gate)"
RUST_ENC="$(printf '%s' "$RUST1" | json_get rust_enc)"
RUST_JWT="$(printf '%s' "$RUST1" | json_get rust_jwt)"
RUST_HMAC="$(printf '%s' "$RUST1" | json_get rust_hmac)"

NODE_OUT="$(cd "$ROOT" && RUST_ENC="$RUST_ENC" RUST_JWT="$RUST_JWT" npx tsx rust/scripts/crypto_interop_node.ts)"
NODE_ENC="$(printf '%s' "$NODE_OUT" | json_get node_enc)"
NODE_JWT="$(printf '%s' "$NODE_OUT" | json_get node_jwt)"
NODE_HANDOFF="$(printf '%s' "$NODE_OUT" | json_get node_handoff)"

# 2) Python decrypts both, and produces its own ciphertext.
PY_OUT="$(cd "$ROOT" && RUST_ENC="$RUST_ENC" NODE_ENC="$NODE_ENC" python3 rust/scripts/crypto_interop_py.py)"
PY_ENC="$(printf '%s' "$PY_OUT" | json_get py_enc)"

# 3) Rust decrypts Node & Python ciphertexts and verifies Node JWT/HMAC/handoff.
RUST2="$(cd "$ROOT" && NODE_ENC="$NODE_ENC" PY_ENC="$PY_ENC" NODE_JWT="$NODE_JWT" NODE_HANDOFF="$NODE_HANDOFF" "$BIN" --mode crypto-gate)"

python3 - "$NODE_OUT" "$PY_OUT" "$RUST2" "$RUST_HMAC" <<'PY'
import json, sys
node = json.loads(sys.argv[1]); py = json.loads(sys.argv[2]); rust = json.loads(sys.argv[3]); rust_hmac = sys.argv[4]
pt = "interop-sample-中文-123"
checks = {
    "node_decrypts_rust": node["node_decrypt_rust"] == pt,
    "node_verifies_rust_jwt": bool(node.get("node_verify_rust_jwt")) and node["node_verify_rust_jwt"].get("username") == "admin",
    "node_hmac_equals_rust_hmac": node["node_hmac"] == rust_hmac,
    "python_decrypts_rust": py["py_decrypt_rust"] == pt,
    "python_decrypts_node": py["py_decrypt_node"] == pt,
    "rust_decrypts_node": rust["rust_decrypt_node"] == pt,
    "rust_decrypts_python": rust["rust_decrypt_py"] == pt,
    "rust_verifies_node_jwt": bool(rust.get("rust_verify_node_jwt")) and rust["rust_verify_node_jwt"].get("username") == "admin",
    "rust_verifies_node_handoff": rust.get("rust_verify_node_handoff") is True,
}
for k, v in checks.items():
    print(("PASS " if v else "FAIL ") + k)
if not all(checks.values()):
    sys.exit(1)
print("CRYPTO INTEROP GATE: ALL PASS")
PY
