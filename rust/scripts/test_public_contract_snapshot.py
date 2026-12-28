#!/usr/bin/env python3
"""Public + auth contract snapshot regression (Rust-only, no CLI).

Captures the externally observable contract that the SaaS change touches:
  - /api/v1/widget/bootstrap new fields (serviceStatus/aiEnabled/noticeText/leadCaptureEnabled)
  - /api/v1/widget/ping new field (serviceStatus)
  - /api/v1/widget/conversations/:id/messages new field (canContinue + serviceStatus)
  - stream / non-stream chat 403 codes (QUOTA_EXHAUSTED / SUBSCRIPTION_EXPIRED / TENANT_SUSPENDED)
  - /api/v1/auth/me new fields (tenant/mustChangePassword/billingStatus/billingWarning)
  - /api/v1/faq/themes (authenticated theme directory)
  - retired CLI/release routes -> 404
Run with `--write` to regenerate `fixtures/saas_public_contract_snapshot.json`.
"""
import base64
import hashlib
import hmac
import json
import os
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "smart-server")
FIXTURE = os.path.join(ROOT, "rust", "scripts", "fixtures", "saas_public_contract_snapshot.json")
DB = "smart_contract_rust"
PLATFORM = "11111111-1111-4111-8111-111111111111"
T_EXHAUSTED = "f1111111-1111-4111-8111-111111111111"
T_EXPIRED = "f2222222-2222-4222-8222-222222222222"
SITE_P = "f0000000-0000-4000-8000-000000000001"
SITE_EX = "f1111111-0000-4000-8000-000000000001"
SITE_ED = "f2222222-0000-4000-8000-000000000001"
OWNER_EX = "f1111111-0000-4000-8000-000000000011"
VISITOR = "f1111111-0000-4000-8000-000000000021"
CONV_UNBILLED = "f1111111-0000-4000-8000-000000000031"
CONV_BILLED = "f1111111-0000-4000-8000-000000000032"
VISITOR_UID = "contract-v1"


def load_env():
    vals = {}
    for line in open(os.path.join(ROOT, ".env")):
        line = line.strip()
        if line and not line.startswith("#") and "=" in line:
            k, v = line.split("=", 1)
            vals[k.strip()] = v.strip()
    return vals


VALS = load_env()


def b64url(raw: bytes) -> str:
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def sign_jwt(sub, tenant_id, role, username="u", name="u"):
    iat = int(time.time()); exp = iat + 3600
    header = b64url(json.dumps({"alg": "HS256", "typ": "JWT"}, separators=(",", ":")).encode())
    payload = b64url(json.dumps({"sub": sub, "username": username, "name": name, "role": role,
                                 "tenantId": tenant_id, "iat": iat, "exp": exp},
                                ensure_ascii=False, separators=(",", ":")).encode())
    sig = hmac.new(VALS["JWT_SECRET"].encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest()
    return f"{header}.{payload}.{b64url(sig)}"


def sync_token(site_key, conversation_id, visitor_uid):
    return hmac.new(VALS["JWT_SECRET"].encode(), f"sync:{site_key}:{conversation_id}:{visitor_uid}".encode(), hashlib.sha256).hexdigest()


def psql(sql, db=DB):
    p = subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", db,
         "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True)
    if p.returncode:
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:400]}")
    return p.stdout.strip()


def db_url():
    return VALS["DATABASE_URL"].rsplit("/", 1)[0] + "/" + DB


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def http(method, path, body=None, token=None, headers=None, base=None):
    h = {"Content-Type": "application/json"}
    if token:
        h["Authorization"] = "Bearer " + token
    h.update(headers or {})
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"{base}{path}", data=data, method=method, headers=h)
    try:
        r = urllib.request.urlopen(req, timeout=30)
        raw = r.read().decode()
        try:
            return r.status, json.loads(raw or "{}")
        except Exception:
            return r.status, raw
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, raw


def seed():
    subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB};"],
        check=True, capture_output=True)
    env = dict(os.environ); env.update(VALS); env["DATABASE_URL"] = db_url(); env["SEED_DEMO_DATA"] = "false"
    subprocess.run([RUST_BIN, "--mode", "migrate"], cwd=ROOT, env=env, check=True, capture_output=True)
    pw_hash = psql("SELECT password_hash FROM admin_users WHERE username='admin' LIMIT 1")
    psql(f"""
INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status) VALUES
  ('{SITE_P}', '{PLATFORM}', 'sk_contract', '契约平台站点', ARRAY['127.0.0.1','localhost']::text[], 'active', 'ok');
INSERT INTO tenants (id, name, kind, status, company_name) VALUES
  ('{T_EXHAUSTED}', '限额客户', 'customer', 'active', '限额客户'),
  ('{T_EXPIRED}', '到期客户', 'customer', 'active', '到期客户');
INSERT INTO subscriptions (tenant_id, status, renewal_price_cents, included_conversations_per_period) VALUES
  ('{T_EXHAUSTED}', 'trial', 980000, 100),
  ('{T_EXPIRED}', 'trial', 980000, 100);
INSERT INTO billing_periods (tenant_id, kind, starts_at, ends_at, quota_total) VALUES
  ('{T_EXHAUSTED}', 'trial', NOW() - INTERVAL '1 hour', NULL, 0),
  ('{T_EXPIRED}', 'trial', NOW() - INTERVAL '2 days', NOW() - INTERVAL '1 day', 100);
INSERT INTO admin_users (id, tenant_id, username, email, name, password_hash, role, status) VALUES
  ('{OWNER_EX}', '{T_EXHAUSTED}', 'owner_ex', NULL, '限额客户管理员', '{pw_hash}', 'tenant_owner', 'active');
INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status) VALUES
  ('{SITE_EX}', '{T_EXHAUSTED}', 'sk_contract_exhausted', '限额站点', ARRAY['127.0.0.1','localhost']::text[], 'active', 'quota_exhausted'),
  ('{SITE_ED}', '{T_EXPIRED}', 'sk_contract_expired', '到期站点', ARRAY['127.0.0.1','localhost']::text[], 'active', 'expired');
INSERT INTO visitors (id, tenant_id, site_id, visitor_uid) VALUES
  ('{VISITOR}', '{T_EXHAUSTED}', '{SITE_EX}', '{VISITOR_UID}');
INSERT INTO conversations (id, tenant_id, site_id, visitor_id, status, billed_at, ai_turn_count) VALUES
  ('{CONV_UNBILLED}', '{T_EXHAUSTED}', '{SITE_EX}', '{VISITOR}', 'ai_active', NULL, 0),
  ('{CONV_BILLED}', '{T_EXHAUSTED}', '{SITE_EX}', '{VISITOR}', 'ai_active', NOW(), 0);
""")


def wait_ready(port):
    for _ in range(160):
        try:
            if urllib.request.urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1).status == 200:
                return
        except Exception:
            time.sleep(0.25)
    raise RuntimeError("server not ready")


def capture(port):
    base = f"http://127.0.0.1:{port}"
    origin = {"Origin": "http://127.0.0.1"}
    admin_id = psql("SELECT id FROM admin_users WHERE username='admin' LIMIT 1")
    super_tok = sign_jwt(admin_id, PLATFORM, "super_admin", "admin", "超管")
    owner_tok = sign_jwt(OWNER_EX, T_EXHAUSTED, "tenant_owner", "owner_ex", "限额客户管理员")
    snap = {}

    st, body = http("GET", "/api/v1/widget/bootstrap?siteKey=sk_contract", headers=origin, base=base)
    snap["bootstrap_ok"] = {
        "status": st,
        "body": {k: body.get(k) for k in ["siteId", "siteKey", "name", "status", "serviceStatus", "aiEnabled", "noticeText", "leadCaptureEnabled"]},
    }
    st, body = http("GET", "/api/v1/widget/bootstrap?siteKey=sk_contract_exhausted", headers=origin, base=base)
    snap["bootstrap_quota_exhausted"] = {
        "status": st,
        "body": {k: body.get(k) for k in ["status", "serviceStatus", "aiEnabled", "noticeText", "leadCaptureEnabled"]},
    }
    st, body = http("POST", "/api/v1/widget/ping", {"siteKey": "sk_contract_exhausted"}, headers=origin, base=base)
    snap["ping_quota_exhausted"] = {"status": st, "status_field": body.get("status"), "serviceStatus": body.get("serviceStatus")}

    st, body = http("GET", "/api/v1/auth/me", token=super_tok, base=base)
    a = body.get("actor", {})
    snap["auth_me_platform"] = {
        "status": st,
        "role": a.get("role"),
        "mustChangePassword": a.get("mustChangePassword"),
        "tenantKind": (a.get("tenant") or {}).get("kind"),
        "hasBillingStatus": "billingStatus" in a,
    }
    st, body = http("GET", "/api/v1/auth/me", token=owner_tok, base=base)
    a = body.get("actor", {})
    snap["auth_me_customer_owner"] = {
        "status": st,
        "role": a.get("role"),
        "mustChangePassword": a.get("mustChangePassword"),
        "tenantKind": (a.get("tenant") or {}).get("kind"),
        "billingStatus": a.get("billingStatus"),
        "billingWarning": a.get("billingWarning"),
    }

    def sync(conv):
        tok = sync_token("sk_contract_exhausted", conv, VISITOR_UID)
        return http(
            "GET",
            f"/api/v1/widget/conversations/{conv}/messages?siteKey=sk_contract_exhausted&visitorUid={VISITOR_UID}&syncToken={tok}",
            headers=origin,
            base=base,
        )

    st, body = sync(CONV_UNBILLED)
    snap["sync_unbilled"] = {"status": st, "canContinue": body.get("canContinue"), "serviceStatus": body.get("serviceStatus")}
    st, body = sync(CONV_BILLED)
    snap["sync_billed"] = {"status": st, "canContinue": body.get("canContinue"), "serviceStatus": body.get("serviceStatus")}

    st, body = http("POST", "/api/v1/widget/chat/stream",
                    {"siteKey": "sk_contract_exhausted", "message": "hi", "visitorUid": "contract-new-1"}, headers=origin, base=base)
    snap["stream_quota_exhausted"] = {"status": st, "code": body.get("code") if isinstance(body, dict) else None}
    st, body = http("POST", "/api/v1/widget/chat",
                    {"siteKey": "sk_contract_exhausted", "message": "hi", "visitorUid": "contract-new-2"}, headers=origin, base=base)
    snap["chat_quota_exhausted"] = {"status": st, "code": body.get("code") if isinstance(body, dict) else None}
    st, body = http("POST", "/api/v1/widget/chat/stream",
                    {"siteKey": "sk_contract_expired", "message": "hi", "visitorUid": "contract-new-3"}, headers=origin, base=base)
    snap["stream_subscription_expired"] = {"status": st, "code": body.get("code") if isinstance(body, dict) else None}

    psql(f"UPDATE tenants SET status='suspended' WHERE id='{T_EXHAUSTED}'")
    st, body = http("POST", "/api/v1/widget/chat/stream",
                    {"siteKey": "sk_contract_exhausted", "message": "hi", "visitorUid": "contract-new-4"}, headers=origin, base=base)
    snap["stream_tenant_suspended"] = {"status": st, "code": body.get("code") if isinstance(body, dict) else None}
    st, body = sync(CONV_BILLED)
    snap["sync_billed_suspended"] = {"status": st, "canContinue": body.get("canContinue"), "serviceStatus": body.get("serviceStatus")}
    psql(f"UPDATE tenants SET status='active' WHERE id='{T_EXHAUSTED}'")

    st, body = http("GET", "/api/v1/faq/themes", token=owner_tok, base=base)
    first = (body.get("items") or [{}])[0] if isinstance(body, dict) else {}
    snap["faq_themes"] = {"status": st, "hasItems": isinstance(body.get("items") if isinstance(body, dict) else None, list), "firstKeys": sorted(first.keys())}

    retired = {}
    for path in ["/api/v1/cli/pair/pending", "/api/v1/releases", "/api/v1/system/status"]:
        st, _ = http("GET", path, token=super_tok, base=base)
        retired[path] = st
    snap["retired_routes"] = retired
    return snap


def main():
    write_mode = "--write" in sys.argv
    seed()
    port = free_port()
    env = dict(os.environ); env.update(VALS)
    env["DATABASE_URL"] = db_url()
    env["API_PORT"] = str(port)
    env["RELEASES_DIR"] = f"/tmp/smart-contract-releases-{port}"
    env["STORAGE_DIR"] = f"/tmp/smart-contract-storage-{port}"
    os.makedirs(env["RELEASES_DIR"], exist_ok=True); os.makedirs(env["STORAGE_DIR"], exist_ok=True)
    env["SEED_DEMO_DATA"] = "false"; env["AUTH_DEV_BYPASS"] = "false"
    env["REDIS_URL"] = env["REDIS_URL"].rsplit("/", 1)[0] + "/13"
    log = open(f"/tmp/smart-contract-{port}.log", "w")
    proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
    try:
        wait_ready(port)
        current = {"meta": {"source": "rust-only saas contract snapshot (no CLI)"}, **capture(port)}
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except Exception:
            proc.kill()
        log.close()
        shutil.rmtree(env["RELEASES_DIR"], ignore_errors=True)
        shutil.rmtree(env["STORAGE_DIR"], ignore_errors=True)

    if write_mode:
        with open(FIXTURE, "w") as f:
            json.dump(current, f, ensure_ascii=False, indent=2, sort_keys=True)
            f.write("\n")
        print(f"WROTE CONTRACT SNAPSHOT -> {FIXTURE}")
        return
    old = json.load(open(FIXTURE))
    errors = []

    def diff(path, a, b):
        if type(a) != type(b):
            errors.append(f"{path}: type {type(a).__name__} != {type(b).__name__} ({a!r} vs {b!r})")
            return
        if isinstance(a, dict):
            for k in sorted(set(a) | set(b)):
                if k not in a:
                    errors.append(f"{path}.{k}: unexpected in current")
                elif k not in b:
                    errors.append(f"{path}.{k}: missing in current")
                else:
                    diff(f"{path}.{k}", a[k], b[k])
        elif a != b:
            errors.append(f"{path}: {a!r} != {b!r}")

    diff("snapshot", old, current)
    if errors:
        for e in errors:
            print("  DIFF", e)
        print(f"PUBLIC CONTRACT SNAPSHOT: FAILED ({len(errors)} diffs)")
        sys.exit(1)
    print(f"PUBLIC CONTRACT SNAPSHOT: ALL PASS ({len(current) - 1} contract groups)")


if __name__ == "__main__":
    main()
