#!/usr/bin/env python3
"""Billing ledger, service-status evaluation and chat gate E2E suite.

Uses a local mock OpenAI-compatible provider so a real model-success reply is recorded.
Verified:
  - first successful reply books exactly one immutable usage row into the admission period
  - continuing an already-billed conversation does not book again
  - exhausting the period flips the site projection to quota_exhausted; new conversations
    get 403 QUOTA_EXHAUSTED without any model call
  - already-billed conversations may continue under quota_exhausted until the turn cap
  - deleting a site does not delete usage ledger rows
  - platform suspension blocks both new and existing conversations (TENANT_SUSPENDED)
  - appending an annual period covering now restores new conversations and bills the new period
  - bootstrap exposes aiEnabled/serviceStatus/noticeText; /api/v1/billing/summary works for owner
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
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "smart-server")
DB = "smart_saas_billing"
PLATFORM = "11111111-1111-4111-8111-111111111111"
TENANT = "dddd4444-4444-4444-8444-444444444444"
SITE = "dddd4444-0000-4000-8000-000000000001"
OWNER = "dddd4444-0000-4000-8000-000000000011"
PERIOD_ID = "dddd4444-0000-4000-8000-000000000021"
PROVIDER_ID = "dddd4444-0000-4000-8000-000000000031"
MODEL_ID = "mock-chat"

llm_calls = []


class MockLlm(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        if self.path.endswith("/chat/completions"):
            llm_calls.append(1)
            if body.get("stream"):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.end_headers()
                chunk = {"choices": [{"delta": {"content": "好的，已收到。"}}]}
                self.wfile.write(f"data: {json.dumps(chunk, ensure_ascii=False)}\n\n".encode())
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            out = json.dumps({"choices": [{"message": {"content": "好的，已收到。"}}]}, ensure_ascii=False).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)
            return
        self.send_response(404)
        self.end_headers()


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
    payload = b64url(json.dumps({
        "sub": sub, "username": username, "name": name, "role": role,
        "tenantId": tenant_id, "iat": iat, "exp": exp,
    }, ensure_ascii=False, separators=(",", ":")).encode())
    sig = hmac.new(VALS["JWT_SECRET"].encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest()
    return f"{header}.{payload}.{b64url(sig)}"


def psql(sql, db=DB):
    p = subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", db,
         "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:500]}")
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
        r = urllib.request.urlopen(req, timeout=40)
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


def chat(base, message, conversation_id=None, visitor_uid="visitor-0001", site_key="sk_bill_t"):
    body = {"siteKey": site_key, "message": message, "visitorUid": visitor_uid, "currentUrl": "http://127.0.0.1/"}
    if conversation_id:
        body["conversationId"] = conversation_id
    data = json.dumps(body).encode()
    req = urllib.request.Request(f"{base}/api/v1/widget/chat/stream", data=data, method="POST",
                                 headers={"Content-Type": "application/json"})
    try:
        r = urllib.request.urlopen(req, timeout=40)
        raw = r.read().decode()
        conv = None
        done = None
        for line in raw.splitlines():
            if line.startswith("data: "):
                try:
                    obj = json.loads(line[6:])
                except Exception:
                    continue
                if obj.get("conversationId"):
                    conv = obj["conversationId"]
                if obj.get("reply") is not None:
                    done = obj
        return r.status, conv, done, raw
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        try:
            return e.code, None, json.loads(raw), raw
        except Exception:
            return e.code, None, None, raw


def wait_ready(port):
    for _ in range(160):
        try:
            if urllib.request.urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1).status == 200:
                return
        except Exception:
            time.sleep(0.25)
    raise RuntimeError("server not ready")


def seed(llm_port):
    subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB};"],
        check=True, capture_output=True,
    )
    env = dict(os.environ); env.update(VALS); env["DATABASE_URL"] = db_url(); env["SEED_DEMO_DATA"] = "false"
    subprocess.run([RUST_BIN, "--mode", "migrate"], cwd=ROOT, env=env, check=True, capture_output=True)
    pw_hash = psql("SELECT password_hash FROM admin_users WHERE username='admin' LIMIT 1")
    psql(f"""
INSERT INTO tenants (id, name, kind, status, company_name) VALUES ('{TENANT}', 'D公司', 'customer', 'active', 'D公司');
INSERT INTO subscriptions (id, tenant_id, status, renewal_price_cents, included_conversations_per_period)
  VALUES (gen_random_uuid(), '{TENANT}', 'trial', 980000, 100);
INSERT INTO billing_periods (id, tenant_id, kind, starts_at, quota_total) VALUES
  ('{PERIOD_ID}', '{TENANT}', 'trial', NOW() - INTERVAL '1 hour', 2);
INSERT INTO admin_users (id, tenant_id, username, email, name, password_hash, role, status)
  VALUES ('{OWNER}', '{TENANT}', 'downer', NULL, 'D管理员', '{pw_hash}', 'tenant_owner', 'active');
INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status) VALUES
  ('{SITE}', '{TENANT}', 'sk_bill_t', 'D站点', ARRAY['127.0.0.1','localhost']::text[], 'active', 'ok');
INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, models_json, enabled)
  VALUES ('{PROVIDER_ID}', '{PLATFORM}', 'mock', 'openai_compatible', 'http://127.0.0.1:{llm_port}/v1', 'sk-mock', 'sk-***', '[{{"id":"{MODEL_ID}","capabilities":["chat","embedding"]}}]'::jsonb, TRUE);
UPDATE ai_scene_routes SET primary_provider_id = '{PROVIDER_ID}', primary_model = '{MODEL_ID}'
  WHERE tenant_id = '{PLATFORM}' AND site_id IS NULL AND scene = 'chat_reply';
""")


def usage_count(period_id=PERIOD_ID):
    return int(psql(f"SELECT COUNT(*) FROM billing_usage WHERE period_id='{period_id}'"))


def run():
    llm_port = free_port()
    server = HTTPServer(("127.0.0.1", llm_port), MockLlm)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    seed(llm_port)
    port = free_port()
    env = dict(os.environ); env.update(VALS)
    env["DATABASE_URL"] = db_url()
    env["API_PORT"] = str(port)
    env["RELEASES_DIR"] = f"/tmp/smart-saas-bill-releases-{port}"
    env["STORAGE_DIR"] = f"/tmp/smart-saas-bill-storage-{port}"
    os.makedirs(env["RELEASES_DIR"], exist_ok=True); os.makedirs(env["STORAGE_DIR"], exist_ok=True)
    env["SEED_DEMO_DATA"] = "false"; env["AUTH_DEV_BYPASS"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env["REDIS_URL"] = env["REDIS_URL"].rsplit("/", 1)[0] + "/11"
    base = f"http://127.0.0.1:{port}"
    log = open(f"/tmp/smart-saas-bill-{port}.log", "w")
    proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
    failures = []

    def check(name, cond, detail=""):
        if cond:
            print(f"  ok   {name}")
        else:
            print(f"  FAIL {name} {detail}")
            failures.append(name)

    try:
        wait_ready(port)
        owner_tok = sign_jwt(OWNER, TENANT, "tenant_owner", "downer", "D管理员")

        print("=== billing: first successful reply books once ===")
        st, conv1, done, raw = chat(base, "你好")
        check("chat 1 succeeds", st == 200 and conv1 is not None, f"{st} {raw[:300]}")
        time.sleep(0.3)
        check("mock llm was called", len(llm_calls) >= 1, f"calls={len(llm_calls)}")
        check("usage row for period = 1", usage_count() == 1, f"usage={usage_count()}")
        billed = psql(f"SELECT billed_at IS NOT NULL FROM conversations WHERE id='{conv1}'")
        check("conversation marked billed", billed == "t", billed)
        usage_tenant = psql(f"SELECT tenant_id FROM ai_usage_logs WHERE scene='chat_reply' ORDER BY created_at DESC LIMIT 1")
        check("provider inherited from platform, usage logged under customer tenant", usage_tenant == TENANT, usage_tenant)

        st, _, done, raw = chat(base, "继续", conversation_id=conv1)
        time.sleep(0.2)
        check("same conversation continues", st == 200, f"{st}")
        check("same conversation does not bill twice", usage_count() == 1, f"usage={usage_count()}")

        print("=== quota exhausted: new conversation blocked, old conversation allowed ===")
        st, conv2, done, raw = chat(base, "第二条", visitor_uid="visitor-0002")
        time.sleep(0.3)
        check("chat 2 succeeds", st == 200 and conv2 is not None, f"{st} {raw[:200]}")
        check("usage row = 2", usage_count() == 2, f"usage={usage_count()}")
        status = psql(f"SELECT service_status FROM sites WHERE id='{SITE}'")
        check("site projection quota_exhausted", status == "quota_exhausted", status)

        calls_before = len(llm_calls)
        st, _, err, raw = chat(base, "第三条", visitor_uid="visitor-0003")
        code = err.get("code") if isinstance(err, dict) else None
        check("new conversation blocked 403 QUOTA_EXHAUSTED", st == 403 and code == "QUOTA_EXHAUSTED", f"{st} {raw[:200]}")
        check("blocked request made no model call", len(llm_calls) == calls_before, f"calls={len(llm_calls)}")

        st, _, done, raw = chat(base, "续聊旧会话", conversation_id=conv1)
        check("already-billed conversation still allowed", st == 200, f"{st} {raw[:200]}")
        check("continuation does not bill", usage_count() == 2, f"usage={usage_count()}")

        # Evolution AI entry points obey the backend AI gate while quota_exhausted.
        st, evo_sum = http("GET", "/api/v1/evolution/summary", token=owner_tok, base=base)
        check("evolution summary (non-AI) works while quota_exhausted", st == 200, f"{st}")
        calls_before = len(llm_calls)
        st, body = http("POST", "/api/v1/evolution/sweep", {"siteId": SITE, "limit": 1, "autoPropose": False}, token=owner_tok, base=base)
        check("evolution sweep blocked 403 SUBSCRIPTION_REQUIRED", st == 403 and isinstance(body, dict) and body.get("code") == "SUBSCRIPTION_REQUIRED", f"{st} {body}")
        st, body = http("POST", "/api/v1/evolution/proposals/generate", {"siteId": SITE}, token=owner_tok, base=base)
        check("evolution proposal generation blocked 403 SUBSCRIPTION_REQUIRED", st == 403 and isinstance(body, dict) and body.get("code") == "SUBSCRIPTION_REQUIRED", f"{st} {body}")
        check("blocked evolution calls made no model call", len(llm_calls) == calls_before, f"calls={len(llm_calls)}")

        # Suspended-period lead capture still works (visitor can leave contact info).
        st, body = http("POST", "/api/v1/widget/lead",
                        {"siteKey": "sk_bill_t", "phone": "13800009999", "name": "暂停期访客"},
                        headers={"Origin": "http://127.0.0.1"}, base=base)
        lead_cnt = psql(f"SELECT COUNT(*) FROM leads WHERE phone='13800009999'")
        check("lead capture allowed while quota_exhausted", st in (200, 201) and lead_cnt == "1", f"{st} cnt={lead_cnt}")

        print("=== turn cap while suspended ===")
        psql(f"INSERT INTO platform_settings (tenant_id, settings_json) VALUES ('{PLATFORM}', '{{\"maxAiTurnsWhenSuspended\": 0}}'::jsonb)")
        calls_before = len(llm_calls)
        st, _, err, raw = chat(base, "超过上限", conversation_id=conv1)
        code = err.get("code") if isinstance(err, dict) else None
        check("turn cap blocks continuation 403 QUOTA_EXHAUSTED", st == 403 and code == "QUOTA_EXHAUSTED", f"{st} {raw[:200]}")
        check("turn cap made no model call", len(llm_calls) == calls_before)
        psql(f"UPDATE platform_settings SET settings_json='{{}}'::jsonb WHERE tenant_id='{PLATFORM}'")

        print("=== bootstrap reflects suspension ===")
        st, body = http("GET", "/api/v1/widget/bootstrap?siteKey=sk_bill_t", headers={"Origin": "http://127.0.0.1"}, base=base)
        check("bootstrap aiEnabled=false + notice", st == 200 and body.get("aiEnabled") is False and body.get("serviceStatus") == "quota_exhausted" and bool(body.get("noticeText")), f"{st} {json.dumps(body)[:200]}")
        check("leadCaptureEnabled present", body.get("leadCaptureEnabled") is True, str(body.get("leadCaptureEnabled")))

        print("=== summary endpoint ===")
        st, summary = http("GET", "/api/v1/billing/summary", token=owner_tok, base=base)
        check("summary 200 owner", st == 200 and summary.get("serviceStatus") == "quota_exhausted", f"{st} {str(summary)[:200]}")
        check("summary usage 2/2", summary.get("period", {}).get("used") == 2 and summary.get("period", {}).get("quotaTotal") == 2, str(summary.get("period")))
        check("summary warning critical", summary.get("warningLevel") == "critical", str(summary.get("warningLevel")))

        print("=== delete site does not delete usage ledger ===")
        st, _ = http("DELETE", f"/api/v1/sites/{SITE}", token=owner_tok, base=base)
        check("delete site ok", st in (200, 201), f"{st}")
        check("ledger rows survive site deletion", usage_count() == 2, f"usage={usage_count()}")

        print("=== platform suspension blocks new and existing ===")
        psql(f"""INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status)
                 VALUES ('{SITE}', '{TENANT}', 'sk_bill_t', 'D站点', ARRAY['127.0.0.1','localhost']::text[], 'active', 'ok');
                 UPDATE tenants SET status='suspended' WHERE id='{TENANT}';""")
        calls_before = len(llm_calls)
        st, _, err, raw = chat(base, "暂停期新会话", visitor_uid="visitor-0009")
        code = err.get("code") if isinstance(err, dict) else None
        check("new conversation 403 TENANT_SUSPENDED", st == 403 and code == "TENANT_SUSPENDED", f"{st} {raw[:200]}")
        st, _, err, raw = chat(base, "暂停期旧会话", conversation_id=conv1)
        code = err.get("code") if isinstance(err, dict) else None
        check("existing conversation 403 TENANT_SUSPENDED", st == 403 and code == "TENANT_SUSPENDED", f"{st} {raw[:200]}")
        check("no model call while suspended", len(llm_calls) == calls_before)

        print("=== appending an annual period restores and bills the new period ===")
        psql(f"""UPDATE tenants SET status='active' WHERE id='{TENANT}';
UPDATE billing_periods SET ends_at = NOW() - INTERVAL '1 second' WHERE id='{PERIOD_ID}';
INSERT INTO billing_periods (id, tenant_id, kind, starts_at, ends_at, quota_total, source_order_id)
  SELECT '{uuid.uuid4()}'::uuid, '{TENANT}', 'annual', NOW() - INTERVAL '1 second', NOW() + INTERVAL '1 year', 10, NULL
  WHERE FALSE;""")
        # annual period requires source_order_id -> create a paid order first
        order_id = str(uuid.uuid4())
        psql(f"""INSERT INTO payment_orders (id, tenant_id, order_no, kind, amount_cents, period_months, included_conversations, status, confirmed_at)
                 VALUES ('{order_id}', '{TENANT}', 'SO-TEST-0001', 'renewal', 980000, 12, 10, 'paid', NOW());
                 INSERT INTO billing_periods (tenant_id, kind, starts_at, ends_at, quota_total, source_order_id)
                 VALUES ('{TENANT}', 'annual', NOW() - INTERVAL '1 second', NOW() + INTERVAL '1 year', 10, '{order_id}');""")
        st, conv3, done, raw = chat(base, "续费后新会话", visitor_uid="visitor-0004")
        time.sleep(0.3)
        annual_period = psql(f"SELECT id FROM billing_periods WHERE tenant_id='{TENANT}' AND kind='annual' ORDER BY starts_at DESC LIMIT 1")
        annual_used = int(psql(f"SELECT COUNT(*) FROM billing_usage WHERE period_id='{annual_period}'"))
        check("chat after renewal succeeds", st == 200 and conv3 is not None, f"{st} {raw[:300]}")
        check("usage booked to annual period", annual_used == 1, f"annual_used={annual_used}")
        st, summary = http("GET", "/api/v1/billing/summary", token=owner_tok, base=base)
        check("summary after renewal ok", st == 200 and summary.get("serviceStatus") == "ok" and summary.get("period", {}).get("quotaTotal") == 10, f"{st} {str(summary)[:200]}")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except Exception:
            proc.kill()
        log.close()
        server.shutdown()
        shutil.rmtree(env["RELEASES_DIR"], ignore_errors=True)
        shutil.rmtree(env["STORAGE_DIR"], ignore_errors=True)

    if failures:
        print(f"FAILED {len(failures)} checks: {failures}")
        sys.exit(1)
    print("ALL BILLING GATE CHECKS PASSED")


if __name__ == "__main__":
    run()
