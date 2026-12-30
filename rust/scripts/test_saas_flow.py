#!/usr/bin/env python3
"""SaaS end-to-end backend flow: official-site application -> activation -> first login
(forced password change) -> renewal order -> report paid -> confirm -> new annual period,
plus platform customer ops (quota adjust, reconcile, suspend/resume, reset password, terms).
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
import uuid

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "smart-server")
DB = "smart_saas_flow"
PLATFORM = "11111111-1111-4111-8111-111111111111"
OPS_USER = "eeee5555-0000-4000-8000-000000000001"
OFFICIAL_SITE = "eeee5555-0000-4000-8000-000000000011"
OTHER_SITE = "eeee5555-0000-4000-8000-000000000012"
PHONE = "13900001111"
COMPANY = "智云科技"
USERNAME = "智云科技13900001111"
INITIAL_PW = None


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


def wait_ready(port):
    for _ in range(160):
        try:
            if urllib.request.urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1).status == 200:
                return
        except Exception:
            time.sleep(0.25)
    raise RuntimeError("server not ready")


def seed():
    subprocess.run(["docker", "exec", "-e", f"REDISCLI_AUTH={VALS['REDIS_PASSWORD']}", "smart-redis",
                    "redis-cli", "-n", "12", "FLUSHDB"], capture_output=True)
    subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB};"],
        check=True, capture_output=True)
    env = dict(os.environ); env.update(VALS); env["DATABASE_URL"] = db_url(); env["SEED_DEMO_DATA"] = "false"
    subprocess.run([RUST_BIN, "--mode", "migrate"], cwd=ROOT, env=env, check=True, capture_output=True)
    pw_hash = psql("SELECT password_hash FROM admin_users WHERE username='admin' LIMIT 1")
    psql(f"""
INSERT INTO admin_users (id, tenant_id, username, email, name, password_hash, role, status)
  VALUES ('{OPS_USER}', '{PLATFORM}', 'ops_flow', NULL, '平台运营', '{pw_hash}', 'ops', 'active');
INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status) VALUES
  ('{OFFICIAL_SITE}', '{PLATFORM}', 'sk_official', '平台官网', ARRAY['127.0.0.1','localhost']::text[], 'active', 'ok'),
  ('{OTHER_SITE}', '{PLATFORM}', 'sk_other', '其他平台站点', ARRAY['127.0.0.1','localhost']::text[], 'active', 'ok');
""")


def run():
    seed()
    port = free_port()
    env = dict(os.environ); env.update(VALS)
    env["DATABASE_URL"] = db_url()
    env["API_PORT"] = str(port)
    env["RELEASES_DIR"] = f"/tmp/smart-saas-flow-releases-{port}"
    env["STORAGE_DIR"] = f"/tmp/smart-saas-flow-storage-{port}"
    os.makedirs(env["RELEASES_DIR"], exist_ok=True); os.makedirs(env["STORAGE_DIR"], exist_ok=True)
    env["SEED_DEMO_DATA"] = "false"; env["AUTH_DEV_BYPASS"] = "false"
    env["SAAS_ACTIVATION_ENABLED"] = "true"
    env["OFFICIAL_SITE_HOST"] = "ics.mychat.online"
    env["PUBLIC_WEB_URL"] = "http://127.0.0.1:8788"
    env["REDIS_URL"] = env["REDIS_URL"].rsplit("/", 1)[0] + "/12"
    base = f"http://127.0.0.1:{port}"
    log = open(f"/tmp/smart-saas-flow-{port}.log", "w")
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
        admin_id = psql("SELECT id FROM admin_users WHERE username='admin' LIMIT 1")
        super_tok = sign_jwt(admin_id, PLATFORM, "super_admin", "admin", "超管")
        ops_tok = sign_jwt(OPS_USER, PLATFORM, "ops", "ops_flow", "平台运营")

        print("=== platform settings & apply form config ===")
        st, body = http("PATCH", "/api/v1/platform/settings",
                        {"serviceName": "测试平台", "servicePhone": "400-000-0000", "defaultTrialQuota": 5,
                         "defaultAnnualPriceCents": 980000, "alipayAccountName": "测试科技"},
                        token=ops_tok, base=base)
        check("patch settings", st == 200, f"{st} {str(body)[:200]}")
        st, body = http("GET", "/api/v1/public/platform-profile", base=base)
        check("public profile", st == 200 and body.get("serviceName") == "测试平台" and body.get("servicePhone") == "400-000-0000", f"{st} {body}")
        st, body = http("GET", "/api/v1/public/saas/apply-config", base=base)
        check("apply config exposes pricing fields",
              st == 200 and body.get("trialQuota") == 5 and body.get("annualPriceCents") == 980000,
              f"{st} {body}")
        st, body = http("GET", "/api/v1/platform/settings", token=ops_tok, base=base)
        check("get settings platform ops", st == 200 and body.get("item", {}).get("activationEnabled") is True, f"{st}")
        st, body = http("POST", "/api/v1/platform/settings/apply-lead-form", {"siteId": OFFICIAL_SITE}, token=ops_tok, base=base)
        check("apply recommended lead form", st in (200, 201) and body.get("ok") is True, f"{st} {str(body)[:200]}")
        lf = psql(f"SELECT marketing_config_json->'leadFormConfig'->>'channel' FROM sites WHERE id='{OFFICIAL_SITE}'")
        check("leadFormConfig channel set", lf == "saas_apply", lf)
        domains = psql(f"SELECT array_to_string(allowed_domains, ',') FROM sites WHERE id='{OFFICIAL_SITE}'")
        check("official host auto-whitelisted", "ics.mychat.online" in domains, domains)

        print("=== official-site chat apply ===")
        origin = {"Origin": "http://127.0.0.1"}
        st, body = http("POST", "/api/v1/widget/lead", {
            "siteKey": "sk_official", "phone": PHONE, "name": "王经理",
            "customFields": {"company": COMPANY, "siteName": "智云官网"},
            "captureChannel": "saas_apply", "sourceUrl": "http://127.0.0.1/pricing",
        }, headers=origin, base=base)
        check("apply accepted", st in (200, 201) and "开通申请" in (body.get("confirmText") or ""), f"{st} {str(body)[:300]}")
        ch = psql(f"SELECT capture_channel FROM leads WHERE phone='{PHONE}' LIMIT 1")
        check("lead saved with existing legal channel", ch == "inline_card", ch)
        apps = psql("SELECT id, status, company_name, site_name, contact_name FROM saas_applications")
        check("application queued", "pending" in apps and COMPANY in apps and "智云官网" in apps, apps)
        app_id = psql("SELECT id FROM saas_applications WHERE phone='" + PHONE + "' AND status='pending' LIMIT 1")
        st, body = http("POST", "/api/v1/widget/lead", {
            "siteKey": "sk_official", "phone": PHONE, "name": "王经理",
            "customFields": {"company": COMPANY, "siteName": "智云官网"}, "captureChannel": "saas_apply",
        }, headers=origin, base=base)
        check("same phone throttled", st == 429, f"{st}")
        # other platform site (not applySiteId) must NOT create an application
        st, body = http("POST", "/api/v1/widget/lead", {
            "siteKey": "sk_other", "phone": "13900002222", "name": "李",
            "customFields": {"company": "别家公司", "siteName": "别的站"}, "captureChannel": "saas_apply",
        }, headers=origin, base=base)
        cnt = int(psql("SELECT COUNT(*) FROM saas_applications"))
        check("non-apply platform site creates no application", st in (200, 201) and cnt == 1, f"{st} cnt={cnt}")

        print("=== platform application queue ===")
        st, body = http("GET", "/api/v1/platform/applications?status=pending", token=ops_tok, base=base)
        check("list applications", st == 200 and any(a.get("id") == app_id for a in body.get("items", [])), f"{st}")
        st, body = http("PATCH", f"/api/v1/platform/applications/{app_id}", {"contactNotes": "已电话沟通，确认年费", "status": "contacted"}, token=ops_tok, base=base)
        check("mark contacted", st == 200 and body.get("item", {}).get("status") == "contacted", f"{st} {str(body)[:200]}")

        print("=== activation ===")
        st, body = http("POST", f"/api/v1/platform/applications/{app_id}/activate", {
            "freeQuota": 2, "annualPriceCents": 980000, "includedConversations": 100,
            "trialDays": 30, "siteDomain": "www.zhiyun.example.test",
        }, token=ops_tok, base=base)
        item = body.get("item", {}) if isinstance(body, dict) else {}
        check("activate 200", st in (200, 201) and bool(item.get("initialPassword")) and item.get("username") == USERNAME, f"{st} {str(body)[:300]}")
        global INITIAL_PW
        INITIAL_PW = item.get("initialPassword")
        tenant_id = item.get("tenantId", "")
        check("phone script built", "登录名" in (item.get("phoneScript") or ""), str(item.get("phoneScript"))[:80])
        st2, body2 = http("POST", f"/api/v1/platform/applications/{app_id}/activate", {"freeQuota": 2, "annualPriceCents": 980000}, token=ops_tok, base=base)
        check("re-activate rejected", st2 in (400, 409), f"{st2}")
        row = psql(f"SELECT kind, status, company_name FROM tenants WHERE id='{tenant_id}'")
        check("tenant created", "customer" in row and COMPANY in row, row)
        row = psql(f"SELECT s.renewal_price_cents, s.included_conversations_per_period, p.kind, p.quota_total FROM subscriptions s JOIN billing_periods p ON p.tenant_id=s.tenant_id WHERE s.tenant_id='{tenant_id}'")
        check("subscription + trial period", "980000" in row and "trial" in row and row.strip().endswith("2"), row)
        site_row = psql(f"SELECT id, allowed_domains::text, prompt_id IS NOT NULL FROM sites WHERE tenant_id='{tenant_id}'")
        check("site created with domain + default prompt", "www.zhiyun.example.test" in site_row and site_row.endswith("t"), site_row)
        site_key = psql(f"SELECT site_key FROM sites WHERE tenant_id='{tenant_id}'")
        prompt_cnt = int(psql(f"SELECT COUNT(*) FROM agent_prompts WHERE tenant_id='{tenant_id}'"))
        check("builtin prompts copied", prompt_cnt > 0, str(prompt_cnt))
        must = psql(f"SELECT must_change_password FROM admin_users WHERE tenant_id='{tenant_id}' AND role='tenant_owner'")
        check("owner must change password", must == "t", must)
        app_status = psql(f"SELECT status, activated_tenant_id FROM saas_applications WHERE id='{app_id}'")
        check("application activated", "activated" in app_status and tenant_id in app_status, app_status)

        print("=== first login + forced password change ===")
        st, body = http("POST", "/api/v1/auth/login", {"username": USERNAME, "password": INITIAL_PW}, base=base)
        check("login with initial password", st in (200, 201) and body.get("token"), f"{st} {str(body)[:200]}")
        tok = body.get("token", "")
        st, body = http("GET", "/api/v1/sites", token=tok, base=base)
        check("must-change account blocked on business API", st == 403 and body.get("code") == "PASSWORD_CHANGE_REQUIRED", f"{st} {str(body)[:200]}")
        st, body = http("GET", "/api/v1/auth/me", token=tok, base=base)
        check("me shows mustChangePassword + tenant", st == 200 and body.get("actor", {}).get("mustChangePassword") is True and body.get("actor", {}).get("tenant", {}).get("kind") == "customer", f"{st} {str(body)[:200]}")
        new_pw = "NewPassw0rd!2026"
        st, body = http("PATCH", "/api/v1/auth/password", {"oldPassword": INITIAL_PW, "newPassword": new_pw}, token=tok, base=base)
        check("change password", st == 200, f"{st} {str(body)[:200]}")
        st, body = http("POST", "/api/v1/auth/login", {"username": USERNAME, "password": new_pw}, base=base)
        check("login with new password", st in (200, 201) and body.get("token"), f"{st}")
        tok = body.get("token", "")
        st, body = http("GET", "/api/v1/sites", token=tok, base=base)
        check("customer sees own site", st == 200 and any(s.get("siteKey") == site_key for s in body.get("items", [])), f"{st}")
        st, body = http("GET", "/api/v1/auth/me", token=tok, base=base)
        check("me billingStatus ok", st == 200 and body.get("actor", {}).get("billingStatus") == "ok", str(body.get("actor", {}).get("billingStatus")))

        print("=== async job carries tenant (payload + row) ===")
        st, body = http("POST", "/api/v1/knowledge/reindex", {}, token=tok, base=base)
        job_row = psql(f"SELECT j.tenant_id, j.payload_json->>'tenantId' FROM async_jobs j JOIN tenants t ON t.id = j.tenant_id WHERE t.kind='customer' ORDER BY j.created_at DESC LIMIT 1")
        check("reindex job enqueued for customer tenant with payload tenantId", st in (200, 201) and job_row.split("\t")[0] == tenant_id and job_row.split("\t")[-1] == tenant_id, f"{st} {job_row}")

        print("=== renewal order -> report paid -> confirm ===")
        st, body = http("POST", "/api/v1/billing/orders", {}, token=tok, base=base)
        order = body.get("item", {}) if isinstance(body, dict) else {}
        check("create renewal order", st in (200, 201) and order.get("status") == "pending_payment" and order.get("amountCents") == 980000 and order.get("includedConversations") == 100, f"{st} {str(body)[:250]}")
        order_id = order.get("id")
        st, body = http("POST", "/api/v1/billing/orders", {}, token=tok, base=base)
        check("repeat create returns same open order", st in (200, 201) and body.get("item", {}).get("id") == order_id, f"{st}")
        st, body = http("POST", f"/api/v1/platform/orders/{order_id}/confirm", {"note": "x"}, token=ops_tok, base=base)
        check("confirm before report rejected", st == 400, f"{st} {str(body)[:150]}")
        st, body = http("POST", f"/api/v1/billing/orders/{order_id}/report-paid", {"payerNote": "支付宝尾号1234"}, token=tok, base=base)
        check("report paid", st in (200, 201) and body.get("item", {}).get("status") == "paid_reported", f"{st} {str(body)[:200]}")
        st, body = http("GET", "/api/v1/billing/summary", token=tok, base=base)
        check("summary still trial + pendingOrder reported", st == 200 and body.get("serviceStatus") == "ok" and body.get("period", {}).get("kind") == "trial" and body.get("pendingOrder", {}).get("status") == "paid_reported", f"{st} {str(body)[:200]}")
        st, body = http("POST", f"/api/v1/platform/orders/{order_id}/confirm", {"note": "已核对支付宝账单"}, token=ops_tok, base=base)
        check("confirm 200", st in (200, 201) and body.get("item", {}).get("status") == "paid", f"{st} {str(body)[:250]}")
        st, body = http("POST", f"/api/v1/platform/orders/{order_id}/confirm", {"note": "again"}, token=ops_tok, base=base)
        check("confirm idempotent", st in (200, 201) and body.get("idempotent") is True, f"{st} {str(body)[:150]}")
        st, body = http("GET", "/api/v1/billing/summary", token=tok, base=base)
        # first conversion: trial unused 2 gifted -> annual quota 102
        check("annual period formed with trial gift", st == 200 and body.get("period", {}).get("kind") == "annual" and body.get("period", {}).get("quotaTotal") == 102, f"{st} {str(body.get('period'))}")
        annual_id = psql(f"SELECT id FROM billing_periods WHERE tenant_id='{tenant_id}' AND kind='annual' LIMIT 1")
        trial_ended = psql(f"SELECT ends_at IS NOT NULL FROM billing_periods WHERE tenant_id='{tenant_id}' AND kind='trial'")
        check("trial period ended", trial_ended == "t", trial_ended)

        print("=== platform ops: quota pack / reject trial extension / adjust / reconcile / terms ===")
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/orders",
                        {"kind": "quota_pack", "amountCents": 10000, "includedConversations": 5, "targetPeriodId": annual_id},
                        token=ops_tok, base=base)
        pack = body.get("item", {}) if isinstance(body, dict) else {}
        check("platform quota_pack order", st in (200, 201) and pack.get("kind") == "quota_pack", f"{st} {str(body)[:200]}")
        st, body = http("POST", f"/api/v1/platform/orders/{pack.get('id')}/report-paid", {}, token=ops_tok, base=base)
        check("platform mark reported", st in (200, 201) and body.get("item", {}).get("status") == "paid_reported", f"{st}")
        st, body = http("POST", f"/api/v1/platform/orders/{pack.get('id')}/confirm", {}, token=ops_tok, base=base)
        quota = psql(f"SELECT quota_total FROM billing_periods WHERE id='{annual_id}'")
        check("quota pack adds only target period", st in (200, 201) and quota == "107", f"{st} quota={quota}")
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/orders",
                        {"kind": "trial_extension", "amountCents": 0, "extendDays": 10, "targetPeriodId": annual_id},
                        token=ops_tok, base=base)
        ext = body.get("item", {}) if isinstance(body, dict) else {}
        http("POST", f"/api/v1/platform/orders/{ext.get('id')}/report-paid", {}, token=ops_tok, base=base)
        st, body = http("POST", f"/api/v1/platform/orders/{ext.get('id')}/confirm", {}, token=ops_tok, base=base)
        check("trial extension rejected after conversion", st == 400, f"{st} {str(body)[:150]}")
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/quota-adjust", {"delta": -5, "reason": "测试调整"}, token=ops_tok, base=base)
        check("quota adjust -5", st in (200, 201) and body.get("quotaTotal") == 102, f"{st} {str(body)[:200]}")
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/quota-adjust", {"delta": 5}, token=ops_tok, base=base)
        check("quota adjust requires reason", st == 400, f"{st}")
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/reconcile", {}, token=ops_tok, base=base)
        check("reconcile ok", st in (200, 201) and body.get("serviceStatus") == "ok", f"{st} {str(body)[:150]}")
        st, body = http("PATCH", f"/api/v1/platform/customers/{tenant_id}",
                        {"renewalPriceCents": 1200000, "includedConversationsPerPeriod": 200, "notes": "重点客户"}, token=ops_tok, base=base)
        check("patch customer terms", st in (200, 201), f"{st}")
        terms = psql(f"SELECT renewal_price_cents, included_conversations_per_period FROM subscriptions WHERE tenant_id='{tenant_id}'")
        check("terms updated (future orders only)", "1200000" in terms and "200" in terms, terms)

        print("=== customers list/detail & suspend/resume & reset password ===")
        st, body = http("GET", "/api/v1/platform/customers", token=ops_tok, base=base)
        item = next((c for c in (body.get("items") or []) if c.get("id") == tenant_id), None) if isinstance(body, dict) else None
        check("customers list has customer", st == 200 and item is not None and item.get("status") in ("active", "trial"), f"{st} {str(item)[:200]}")
        st, body = http("GET", f"/api/v1/platform/customers/{tenant_id}", token=ops_tok, base=base)
        ci = body.get("item", {}) if isinstance(body, dict) else {}
        check("customer detail sections", st == 200 and len(ci.get("periods", [])) >= 2 and len(ci.get("orders", [])) >= 2 and len(ci.get("users", [])) >= 1 and len(ci.get("sites", [])) >= 1, f"{st} keys={list(ci)[:8]}")
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/suspend", {}, token=ops_tok, base=base)
        check("suspend customer", st in (200, 201) and body.get("serviceStatus") == "suspended", f"{st} {str(body)[:150]}")
        st, body = http("GET", "/api/v1/auth/me", token=tok, base=base)
        check("customer sees suspended in me", st == 200 and body.get("actor", {}).get("billingStatus") == "suspended", str(body.get("actor", {}).get("billingStatus")))
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/resume", {}, token=ops_tok, base=base)
        check("resume customer", st in (200, 201) and body.get("serviceStatus") == "ok", f"{st} {str(body)[:150]}")
        owner_id = psql(f"SELECT id FROM admin_users WHERE tenant_id='{tenant_id}' AND role='tenant_owner' LIMIT 1")
        st, body = http("POST", f"/api/v1/platform/customers/{tenant_id}/users/{owner_id}/reset-password", {}, token=ops_tok, base=base)
        check("reset customer user password", st in (200, 201) and bool(body.get("temporaryPassword")), f"{st} {str(body)[:150]}")
        st, body = http("GET", "/api/v1/sites", token=tok, base=base)
        check("reset password invalidates old session", st == 401, f"{st}")

        print("=== unauthorized role checks on platform module ===")
        st, body = http("GET", "/api/v1/platform/customers", token=tok, base=base)
        check("customer cannot call platform customers", st == 401 or st == 403, f"{st}")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except Exception:
            proc.kill()
        log.close()
        shutil.rmtree(env["RELEASES_DIR"], ignore_errors=True)
        shutil.rmtree(env["STORAGE_DIR"], ignore_errors=True)

    if failures:
        print(f"FAILED {len(failures)} checks: {failures}")
        sys.exit(1)
    print("ALL SAAS FLOW CHECKS PASSED")


if __name__ == "__main__":
    run()
