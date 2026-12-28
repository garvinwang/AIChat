#!/usr/bin/env python3
"""Tenant isolation E2E suite (CI mandatory).

Seeds two customer tenants A and B (each with a site, knowledge source, FAQ, keyword,
prompt, procedure, connector, conversation, lead, async job, user, custom domain) and
verifies that:
  - resources of the other tenant are invisible (detail -> 404/403, list -> no B ids)
  - creating a resource referencing the other tenant's ids is rejected
  - custom domains are resolved globally by Host and cannot be claimed twice
  - platform-only endpoints reject customer roles, retired CLI routes return 404,
    CLI device tokens get 401
The suite passes when every check passes.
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
DB = "smart_saas_isolation"
PORT = 3150
PLATFORM = "11111111-1111-4111-8111-111111111111"
TENANT_A = "aaaa1111-1111-4111-8111-111111111111"
TENANT_B = "bbbb2222-2222-4222-8222-222222222222"
USER_A_OWNER = "aaaa1111-1111-4111-8111-111111111101"
USER_A_AGENT = "aaaa1111-1111-4111-8111-111111111102"
USER_B_OWNER = "bbbb2222-2222-4222-8222-222222222201"
SITE_A = "aaaa1111-1111-4111-8111-111111111111"
SITE_B = "bbbb2222-2222-4222-8222-222222222222"
KB_A = "aaaa1111-0000-4000-8000-000000000001"
KB_B = "bbbb2222-0000-4000-8000-000000000002"
FAQ_A = "aaaa1111-0000-4000-8000-000000000011"
FAQ_B = "bbbb2222-0000-4000-8000-000000000012"
LEAD_A = "aaaa1111-0000-4000-8000-000000000021"
LEAD_B = "bbbb2222-0000-4000-8000-000000000022"
PROC_A = "aaaa1111-0000-4000-8000-000000000031"
PROC_B = "bbbb2222-0000-4000-8000-000000000032"
CONN_A = "aaaa1111-0000-4000-8000-000000000041"
CONN_B = "bbbb2222-0000-4000-8000-000000000042"
PROMPT_A = "aaaa1111-0000-4000-8000-000000000051"
PROMPT_B = "bbbb2222-0000-4000-8000-000000000052"
JOB_A = "aaaa1111-0000-4000-8000-000000000061"
JOB_B = "bbbb2222-0000-4000-8000-000000000062"
VISITOR_A = "aaaa1111-0000-4000-8000-000000000071"
VISITOR_B = "bbbb2222-0000-4000-8000-000000000072"
CONV_A = "aaaa1111-0000-4000-8000-000000000081"
CONV_B = "bbbb2222-0000-4000-8000-000000000082"
DOMAIN_A = "faq.a.example.test"
DOMAIN_B = "faq.b.example.test"
PROPOSAL_A = "aaaa1111-0000-4000-8000-000000000091"
PROPOSAL_B = "bbbb2222-0000-4000-8000-000000000092"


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


def sign_jwt(sub: str, tenant_id: str = "", role: str = "tenant_owner", username: str = "u", name: str = "u", iat=None, exp=None):
    iat = int(time.time()) if iat is None else iat
    exp = iat + 3600 if exp is None else exp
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


def http(method, path, body=None, token=None, headers=None, base=None):
    h = {"Content-Type": "application/json"}
    if token:
        h["Authorization"] = "Bearer " + token
    h.update(headers or {})
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"{base or f'http://127.0.0.1:{PORT}'}{path}", data=data, method=method, headers=h)
    try:
        r = urllib.request.urlopen(req, timeout=20)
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


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def seed():
    subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB};"],
        check=True, capture_output=True,
    )
    # bootstrap schema + platform tenant/admin
    env = dict(os.environ)
    env.update(VALS)
    env["DATABASE_URL"] = db_url()
    env["SEED_DEMO_DATA"] = "false"
    subprocess.run([RUST_BIN, "--mode", "migrate"], cwd=ROOT, env=env, check=True, capture_output=True)

    pw_hash = psql("SELECT password_hash FROM admin_users WHERE username='admin' LIMIT 1")
    stmts = [
        f"""INSERT INTO tenants (id, name, kind, status, company_name) VALUES
            ('{TENANT_A}', 'A公司', 'customer', 'active', 'A公司'),
            ('{TENANT_B}', 'B公司', 'customer', 'active', 'B公司');""",
        f"""INSERT INTO admin_users (id, tenant_id, username, email, name, password_hash, role, status) VALUES
            ('{USER_A_OWNER}', '{TENANT_A}', 'aowner', NULL, 'A管理员', '{pw_hash}', 'tenant_owner', 'active'),
            ('{USER_A_AGENT}', '{TENANT_A}', 'aagent', NULL, 'A坐席', '{pw_hash}', 'tenant_agent', 'active'),
            ('{USER_B_OWNER}', '{TENANT_B}', 'bowner', NULL, 'B管理员', '{pw_hash}', 'tenant_owner', 'active');""",
        f"""INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status) VALUES
            ('{SITE_A}', '{TENANT_A}', 'sk_test_a', 'A站点', ARRAY['a.example.test']::text[], 'active', 'ok'),
            ('{SITE_B}', '{TENANT_B}', 'sk_test_b', 'B站点', ARRAY['b.example.test']::text[], 'active', 'ok');""",
        f"""INSERT INTO site_faq_domains (id, tenant_id, site_id, domain, is_primary, protocol, verification_status) VALUES
            ('{uuid.uuid4()}', '{TENANT_A}', '{SITE_A}', '{DOMAIN_A}', TRUE, 'https', 'verified'),
            ('{uuid.uuid4()}', '{TENANT_B}', '{SITE_B}', '{DOMAIN_B}', TRUE, 'https', 'verified');""",
        f"""INSERT INTO knowledge_sources (id, tenant_id, type, title, raw_content, site_ids) VALUES
            ('{KB_A}', '{TENANT_A}', 'file', 'A知识', 'A secret content', ARRAY['{SITE_A}']::uuid[]),
            ('{KB_B}', '{TENANT_B}', 'file', 'B知识', 'B secret content', ARRAY['{SITE_B}']::uuid[]);""",
        f"""INSERT INTO faq_documents (id, tenant_id, site_id, slug, question, summary, answer_md, status, published_at) VALUES
            ('{FAQ_A}', '{TENANT_A}', '{SITE_A}', 'a-faq', 'A问题', '', 'A答案', 'published', NOW()),
            ('{FAQ_B}', '{TENANT_B}', '{SITE_B}', 'b-faq', 'B问题', '', 'B答案', 'published', NOW());""",
        f"""INSERT INTO leads (id, tenant_id, site_id, phone, name, capture_channel) VALUES
            ('{LEAD_A}', '{TENANT_A}', '{SITE_A}', '13800000001', 'A线索', 'inline_card'),
            ('{LEAD_B}', '{TENANT_B}', '{SITE_B}', '13800000002', 'B线索', 'inline_card');""",
        f"""INSERT INTO procedures (id, tenant_id, name, site_ids, trigger_desc, steps_md) VALUES
            ('{PROC_A}', '{TENANT_A}', 'A流程', ARRAY['{SITE_A}']::uuid[], 'A触发', 'A步骤'),
            ('{PROC_B}', '{TENANT_B}', 'B流程', ARRAY['{SITE_B}']::uuid[], 'B触发', 'B步骤');""",
        f"""INSERT INTO connectors (id, tenant_id, type, name, endpoint, site_ids) VALUES
            ('{CONN_A}', '{TENANT_A}', 'rest', 'A连接器', 'https://a.example.test/api', ARRAY['{SITE_A}']::uuid[]),
            ('{CONN_B}', '{TENANT_B}', 'rest', 'B连接器', 'https://b.example.test/api', ARRAY['{SITE_B}']::uuid[]);""",
        f"""INSERT INTO agent_prompts (id, tenant_id, name, slug, category) VALUES
            ('{PROMPT_A}', '{TENANT_A}', 'A提示词', 'a-prompt', 'hybrid'),
            ('{PROMPT_B}', '{TENANT_B}', 'B提示词', 'b-prompt', 'hybrid');""",
        f"""INSERT INTO async_jobs (id, tenant_id, type, status, payload_json) VALUES
            ('{JOB_A}', '{TENANT_A}', 'kb_reindex', 'succeeded', '{{}}'::jsonb),
            ('{JOB_B}', '{TENANT_B}', 'kb_reindex', 'succeeded', '{{}}'::jsonb);""",
        f"""INSERT INTO visitors (id, tenant_id, site_id, visitor_uid) VALUES
            ('{VISITOR_A}', '{TENANT_A}', '{SITE_A}', 'va-0001'),
            ('{VISITOR_B}', '{TENANT_B}', '{SITE_B}', 'vb-0001');""",
        f"""INSERT INTO conversations (id, tenant_id, site_id, visitor_id, status) VALUES
            ('{CONV_A}', '{TENANT_A}', '{SITE_A}', '{VISITOR_A}', 'ai_active'),
            ('{CONV_B}', '{TENANT_B}', '{SITE_B}', '{VISITOR_B}', 'ai_active');""",
        f"""INSERT INTO prompt_optimization_proposals (id, tenant_id, site_id, prompt_id, target_scope, target_field, patch_mode, title, suggested_value, fingerprint, status) VALUES
            ('{PROPOSAL_A}', '{TENANT_A}', '{SITE_A}', '{PROMPT_A}', 'site_marketing', 'valueHook', 'update_value', 'A提案', '免费诊断', 'fp-a', 'pending'),
            ('{PROPOSAL_B}', '{TENANT_B}', '{SITE_B}', '{PROMPT_B}', 'site_marketing', 'valueHook', 'update_value', 'B提案', '免费评估', 'fp-b', 'pending');""",
    ]
    psql("\n".join(stmts))


def db_url():
    base = VALS["DATABASE_URL"]
    return base.rsplit("/", 1)[0] + "/" + DB


def run():
    seed()
    port = free_port()
    env = dict(os.environ)
    env.update(VALS)
    env["DATABASE_URL"] = db_url()
    env["API_PORT"] = str(port)
    env["RELEASES_DIR"] = f"/tmp/smart-saas-iso-releases-{port}"
    env["STORAGE_DIR"] = f"/tmp/smart-saas-iso-storage-{port}"
    os.makedirs(env["RELEASES_DIR"], exist_ok=True)
    os.makedirs(env["STORAGE_DIR"], exist_ok=True)
    env["SEED_DEMO_DATA"] = "false"
    env["AUTH_DEV_BYPASS"] = "false"
    # isolate redis logical db
    env["REDIS_URL"] = env["REDIS_URL"].rsplit("/", 1)[0] + "/9"
    toka = sign_jwt(USER_A_OWNER, TENANT_A, "tenant_owner", "aowner", "A管理员")
    toka_agent = sign_jwt(USER_A_AGENT, TENANT_A, "tenant_agent", "aagent", "A坐席")
    tokb = sign_jwt(USER_B_OWNER, TENANT_B, "tenant_owner", "bowner", "B管理员")
    log = open(f"/tmp/smart-saas-iso-{port}.log", "w")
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
        base = f"http://127.0.0.1:{port}"
        print("=== list endpoints only show own tenant ===")
        st, body = http("GET", "/api/v1/sites", token=toka, base=base)
        ids = [s.get("id") for s in (body.get("items") or [])]
        check("sites list A excludes B", st == 200 and SITE_A in ids and SITE_B not in ids, f"{st} {ids}")
        st, body = http("GET", "/api/v1/sites", token=tokb, base=base)
        ids = [s.get("id") for s in (body.get("items") or [])]
        check("sites list B excludes A", st == 200 and SITE_B in ids and SITE_A not in ids, f"{st} {ids}")

        st, body = http("GET", "/api/v1/knowledge/sources", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("kb list A excludes B", st == 200 and KB_A in text and KB_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/faqs", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("faq list A excludes B", st == 200 and FAQ_A in text and FAQ_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/leads", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("leads list A excludes B", st == 200 and LEAD_A in text and LEAD_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/procedures", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("procedures list A excludes B", st == 200 and PROC_A in text and PROC_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/connectors", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("connectors list A excludes B", st == 200 and CONN_A in text and CONN_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/prompts", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("prompts list A excludes B", st == 200 and PROMPT_A in text and PROMPT_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/jobs", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("jobs list A excludes B", st == 200 and JOB_A in text and JOB_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/conversations", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("conversations list A excludes B", st == 200 and CONV_A in text and CONV_B not in text, f"{st}")
        st, body = http("GET", "/api/v1/users", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("users list A excludes B", st == 200 and USER_A_OWNER in text and USER_B_OWNER not in text, f"{st}")

        print("=== evolution endpoints isolation ===")
        st, body = http("GET", f"/api/v1/evolution/proposals?siteId={SITE_A}&status=all", token=toka, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("evolution proposals A excludes B", st == 200 and PROPOSAL_A in text and PROPOSAL_B not in text, f"{st} {text[:200]}")
        st, body = http("GET", f"/api/v1/evolution/proposals?siteId={SITE_B}&status=all", token=tokb, base=base)
        text = json.dumps(body, ensure_ascii=False)
        check("evolution proposals B excludes A", st == 200 and PROPOSAL_B in text and PROPOSAL_A not in text, f"{st} {text[:200]}")
        st, body = http("GET", f"/api/v1/evolution/summary?siteId={SITE_A}", token=toka, base=base)
        check("evolution summary A shows own proposal", st == 200 and body.get("proposals", {}).get("pending") == 1, f"{st} {body}")
        st, _ = http("GET", f"/api/v1/evolution/summary?siteId={SITE_B}", token=toka, base=base)
        check("cross-tenant evolution summary siteId rejected", st == 404, f"{st}")
        st, _ = http("GET", f"/api/v1/evolution/proposals?siteId={SITE_B}", token=toka, base=base)
        check("cross-tenant evolution proposals siteId rejected", st == 404, f"{st}")
        st, _ = http("GET", f"/api/v1/evolution/insights?siteId={SITE_B}", token=toka, base=base)
        check("cross-tenant evolution insights siteId rejected", st == 404, f"{st}")
        st, body = http("GET", f"/api/v1/evolution/insights?siteId={SITE_A}", token=toka, base=base)
        check("evolution insights A empty and isolated", st == 200 and body.get("items") == [], f"{st} {body}")
        st, _ = http("POST", f"/api/v1/evolution/proposals/{PROPOSAL_A}/apply", {}, token=tokb, base=base)
        check("cross-tenant proposal apply rejected", st == 404, f"{st}")
        st, _ = http("POST", f"/api/v1/evolution/proposals/{PROPOSAL_A}/reject", {"reason": "x"}, token=tokb, base=base)
        check("cross-tenant proposal reject rejected", st == 404, f"{st}")

        print("=== detail endpoints hide other tenant's resources ===")
        for name, method, path in [
            ("site B diagnostics", "GET", f"/api/v1/sites/{SITE_B}/diagnostics"),
            ("kb B detail", "GET", f"/api/v1/knowledge/sources/{KB_B}"),
            ("faq B detail", "GET", f"/api/v1/faqs/{FAQ_B}"),
            ("lead B detail", "GET", f"/api/v1/leads/{LEAD_B}"),
            ("conversation B detail", "GET", f"/api/v1/conversations/{CONV_B}"),
            ("prompt B detail", "GET", f"/api/v1/prompts/{PROMPT_B}"),
            ("job B detail", "GET", f"/api/v1/jobs/{JOB_B}"),
        ]:
            st, _ = http(method, path, token=toka, base=base)
            check(name, st in (403, 404), f"status={st}")

        print("=== writes on other tenant's resources are rejected ===")
        st, _ = http("PATCH", f"/api/v1/sites/{SITE_B}", {"name": "hacked"}, token=toka, base=base)
        check("patch site B", st in (403, 404), f"{st}")
        st, _ = http("DELETE", f"/api/v1/faqs/{FAQ_B}", token=toka, base=base)
        check("delete faq B", st in (403, 404), f"{st}")
        st, _ = http("POST", f"/api/v1/users/{USER_B_OWNER}/reset-password", {"newPassword": "NewPassw0rd!2026"}, token=toka, base=base)
        check("reset user B password", st in (403, 404), f"{st}")
        # create knowledge source bound only to B's site -> must not attach to B
        st, body = http("POST", "/api/v1/knowledge/sources", {
            "type": "file", "title": "cross", "rawContent": "x", "siteIds": [SITE_B]
        }, token=toka, base=base)
        created_id = None
        if st in (200, 201) and isinstance(body, dict):
            item = body.get("item") or {}
            created_id = item.get("id")
        attached = False
        if created_id:
            row = psql(f"SELECT site_ids::text FROM knowledge_sources WHERE id='{created_id}'")
            attached = SITE_B in row
        check("cross-tenant siteIds not attached", not attached, f"{st} {body}")

        print("=== role / owner restrictions inside tenant ===")
        st, _ = http("POST", "/api/v1/sites", {"name": "x", "domain": "x.example.test"}, token=toka_agent, base=base)
        check("tenant_agent cannot create site", st == 403, f"{st}")
        st, _ = http("POST", "/api/v1/sites", {"name": "x", "domain": "x.example.test"}, token=toka, base=base)
        check("tenant_owner can create site", st in (200, 201), f"{st}")
        st, _ = http("POST", "/api/v1/users", {"username": "newowner2", "name": "x", "password": "Passw0rd!2026", "role": "tenant_agent"}, token=toka, base=base)
        check("tenant_owner can create agent", st in (200, 201), f"{st}")
        st, _ = http("POST", "/api/v1/users", {"username": "badrole", "name": "x", "password": "Passw0rd!2026", "role": "super_admin"}, token=toka, base=base)
        check("tenant_owner cannot create super_admin", st in (400, 403), f"{st}")

        print("=== platform-only endpoints and retired CLI ===")
        for name, method, path in [
            ("providers", "GET", "/api/v1/ai/providers"),
            ("routes", "GET", "/api/v1/ai/routes"),
            ("policy", "GET", "/api/v1/ai/policy"),
            ("demo init", "POST", "/api/v1/sites/demo/init"),
        ]:
            st, _ = http(method, path, token=toka, base=base)
            check(f"customer denied {name}", st == 403, f"{st}")
        for path in ["/api/v1/cli/pair/pending", "/api/v1/cli/devices", "/api/v1/releases", "/api/v1/releases/current",
                     "/api/v1/releases/faq-portal/themes", "/api/v1/system/status"]:
            st, _ = http("GET", path, token=toka, base=base)
            check(f"retired route 404 {path} (customer)", st == 404, f"{st}")
        admin_id = psql("SELECT id FROM admin_users WHERE username='admin' LIMIT 1")
        super_tok = sign_jwt(admin_id, PLATFORM, "super_admin", "admin", "超管")
        for path in ["/api/v1/cli/pair/pending", "/api/v1/releases", "/api/v1/system/status"]:
            st, _ = http("GET", path, token=super_tok, base=base)
            check(f"retired route 404 {path} (super_admin)", st == 404, f"{st}")
        st, _ = http("GET", "/api/v1/sites", token="omd_dev_whatever", base=base)
        check("device token rejected 401", st == 401, f"{st}")
        st, body = http("GET", "/api/v1/faq/themes", token=toka, base=base)
        check("faq themes readable by authenticated", st == 200 and isinstance(body.get("items"), list), f"{st}")
        st, _ = http("GET", "/api/v1/faq/themes", base=base)
        check("faq themes anonymous 401", st == 401, f"{st}")

        print("=== custom domain host routing ===")
        st, body = http("GET", f"/api/v1/public/faqs?siteKey=sk_test_b", base=base)
        check("public faqs by siteKey B works", st == 200, f"{st}")
        st, body = http("GET", "/faq/site/sk_test_b", base=base, headers={"Host": "faq.b.example.test"})
        check("site B faq page renders", st == 200, f"{st}")
        # A cannot bind B's domain
        st, _ = http("POST", f"/api/v1/sites/{SITE_A}/faq-domains", {"domain": DOMAIN_B}, token=toka, base=base)
        check("cannot claim domain already bound to B", st in (400, 409), f"{st}")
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
    print("ALL TENANT ISOLATION CHECKS PASSED")


if __name__ == "__main__":
    run()
