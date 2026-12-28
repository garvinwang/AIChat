#!/usr/bin/env python3
"""Permission matrix E2E suite (CI mandatory).

Covers six identities plus an old CLI device token against platform-only endpoints,
business endpoints, owner-only endpoints, forced password change and WebSocket handshakes:
  - platform super_admin / ops / agent
  - customer tenant_owner / tenant_agent
  - customer tenant_owner with must_change_password = true
  - retired CLI device token
"""
import asyncio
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
DB = "smart_saas_permissions"
PLATFORM = "11111111-1111-4111-8111-111111111111"
TENANT = "cccc3333-3333-4333-8333-333333333333"
SITE = "cccc3333-0000-4000-8000-000000000001"
U_SUPER = "cccc3333-0000-4000-8000-000000000011"
U_OPS = "cccc3333-0000-4000-8000-000000000012"
U_P_AGENT = "cccc3333-0000-4000-8000-000000000013"
U_OWNER = "cccc3333-0000-4000-8000-000000000014"
U_C_AGENT = "cccc3333-0000-4000-8000-000000000015"
U_MUST_CHANGE = "cccc3333-0000-4000-8000-000000000016"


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
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:400]}")
    return p.stdout.strip()


def db_url():
    return VALS["DATABASE_URL"].rsplit("/", 1)[0] + "/" + DB


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def http(method, path, body=None, token=None, base=None):
    h = {"Content-Type": "application/json"}
    if token:
        h["Authorization"] = "Bearer " + token
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"{base}{path}", data=data, method=method, headers=h)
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


def seed():
    subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB};"],
        check=True, capture_output=True,
    )
    env = dict(os.environ); env.update(VALS); env["DATABASE_URL"] = db_url(); env["SEED_DEMO_DATA"] = "false"
    subprocess.run([RUST_BIN, "--mode", "migrate"], cwd=ROOT, env=env, check=True, capture_output=True)
    pw_hash = psql("SELECT password_hash FROM admin_users WHERE username='admin' LIMIT 1")
    psql(f"""
INSERT INTO tenants (id, name, kind, status, company_name) VALUES ('{TENANT}', 'C公司', 'customer', 'active', 'C公司');
INSERT INTO admin_users (id, tenant_id, username, email, name, password_hash, role, status, must_change_password) VALUES
  ('{U_SUPER}', '{PLATFORM}', 'super2', NULL, '超管2', '{pw_hash}', 'super_admin', 'active', FALSE),
  ('{U_OPS}', '{PLATFORM}', 'ops2', NULL, '运营2', '{pw_hash}', 'ops', 'active', FALSE),
  ('{U_P_AGENT}', '{PLATFORM}', 'pagent2', NULL, '平台坐席', '{pw_hash}', 'agent', 'active', FALSE),
  ('{U_OWNER}', '{TENANT}', 'cowner', NULL, '客户管理员', '{pw_hash}', 'tenant_owner', 'active', FALSE),
  ('{U_C_AGENT}', '{TENANT}', 'cagent', NULL, '客户坐席', '{pw_hash}', 'tenant_agent', 'active', FALSE),
  ('{U_MUST_CHANGE}', '{TENANT}', 'cmust', NULL, '待改密管理员', '{pw_hash}', 'tenant_owner', 'active', TRUE);
INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status)
  VALUES ('{SITE}', '{TENANT}', 'sk_perm_c', 'C站点', ARRAY['c.example.test']::text[], 'active', 'ok');
""")


def run():
    seed()
    port = free_port()
    env = dict(os.environ); env.update(VALS)
    env["DATABASE_URL"] = db_url()
    env["API_PORT"] = str(port)
    env["RELEASES_DIR"] = f"/tmp/smart-saas-perm-releases-{port}"
    env["STORAGE_DIR"] = f"/tmp/smart-saas-perm-storage-{port}"
    os.makedirs(env["RELEASES_DIR"], exist_ok=True); os.makedirs(env["STORAGE_DIR"], exist_ok=True)
    env["SEED_DEMO_DATA"] = "false"; env["AUTH_DEV_BYPASS"] = "false"
    env["REDIS_URL"] = env["REDIS_URL"].rsplit("/", 1)[0] + "/10"
    base = f"http://127.0.0.1:{port}"
    log = open(f"/tmp/smart-saas-perm-{port}.log", "w")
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
        tok = {
            "super": sign_jwt(U_SUPER, PLATFORM, "super_admin", "super2", "超管2"),
            "ops": sign_jwt(U_OPS, PLATFORM, "ops", "ops2", "运营2"),
            "pagent": sign_jwt(U_P_AGENT, PLATFORM, "agent", "pagent2", "平台坐席"),
            "owner": sign_jwt(U_OWNER, TENANT, "tenant_owner", "cowner", "客户管理员"),
            "cagent": sign_jwt(U_C_AGENT, TENANT, "tenant_agent", "cagent", "客户坐席"),
            "must": sign_jwt(U_MUST_CHANGE, TENANT, "tenant_owner", "cmust", "待改密管理员"),
        }
        device = "omd_dev_" + "a" * 32

        print("=== platform operations endpoints ===")
        for ident, path, expected in [
            ("super", "/api/v1/ai/providers", 200),
            ("ops", "/api/v1/ai/providers", 200),
            ("pagent", "/api/v1/ai/providers", 403),
            ("owner", "/api/v1/ai/providers", 403),
            ("cagent", "/api/v1/ai/providers", 403),
            ("super", "/api/v1/ai/routes", 200),
            ("ops", "/api/v1/ai/routes", 200),
            ("pagent", "/api/v1/ai/routes", 403),
            ("owner", "/api/v1/ai/routes", 403),
            ("super", "/api/v1/ai/policy", 200),
            ("pagent", "/api/v1/ai/policy", 403),
            ("owner", "/api/v1/ai/policy", 403),
        ]:
            st, _ = http("GET", path, token=tok[ident], base=base)
            check(f"{ident} GET {path} -> {expected}", st == expected, f"{st}")

        print("=== business endpoints ===")
        for ident in ["super", "ops", "pagent", "owner", "cagent"]:
            st, _ = http("GET", "/api/v1/sites", token=tok[ident], base=base)
            check(f"{ident} GET /api/v1/sites -> 200", st == 200, f"{st}")
        for ident in ["super", "ops", "pagent", "owner", "cagent"]:
            st, _ = http("GET", "/api/v1/evolution/summary", token=tok[ident], base=base)
            check(f"{ident} GET /api/v1/evolution/summary -> 200", st == 200, f"{st}")
        st, _ = http("GET", "/api/v1/evolution/summary", token=None, base=base)
        check("anonymous GET /api/v1/evolution/summary -> 401", st == 401, f"{st}")
        st, _ = http("POST", "/api/v1/evolution/sweep", {}, token=None, base=base)
        check("anonymous POST /api/v1/evolution/sweep -> 401", st == 401, f"{st}")
        st, _ = http("POST", "/api/v1/evolution/proposals/00000000-0000-4000-8000-000000000001/apply", {}, token=tok["owner"], base=base)
        check("owner evolution apply unknown id -> 404", st == 404, f"{st}")
        st, _ = http("POST", "/api/v1/sites", {"name": "x", "domain": "x.example.test"}, token=tok["cagent"], base=base)
        check("cagent POST site -> 403 (owner only)", st == 403, f"{st}")
        st, _ = http("POST", "/api/v1/sites", {"name": "x", "domain": "x.example.test"}, token=tok["owner"], base=base)
        check("owner POST site -> 200/201", st in (200, 201), f"{st}")

        print("=== forced password change ===")
        st, _ = http("GET", "/api/v1/auth/me", token=tok["must"], base=base)
        check("must-change account reads /auth/me", st == 200, f"{st}")
        st, body = http("GET", "/api/v1/sites", token=tok["must"], base=base)
        code = body.get("code") if isinstance(body, dict) else None
        check("must-change account blocked on business API", st == 403 and code == "PASSWORD_CHANGE_REQUIRED", f"{st} {body}")
        st, _ = http("GET", "/api/v1/platform/customers", token=tok["must"], base=base)
        check("must-change account blocked on platform API", st == 403, f"{st}")
        st, body = http("GET", "/api/v1/evolution/summary", token=tok["must"], base=base)
        code = body.get("code") if isinstance(body, dict) else None
        check("must-change account blocked on evolution read", st == 403 and code == "PASSWORD_CHANGE_REQUIRED", f"{st} {body}")
        st, _ = http("POST", "/api/v1/evolution/sweep", {}, token=tok["must"], base=base)
        check("must-change account blocked on evolution write", st == 403, f"{st}")

        print("=== retired CLI device token ===")
        st, _ = http("GET", "/api/v1/sites", token=device, base=base)
        check("device token on business API -> 401", st == 401, f"{st}")
        st, _ = http("GET", "/api/v1/auth/me", token=device, base=base)
        check("device token on /auth/me -> 401", st == 401, f"{st}")
        st, _ = http("GET", "/api/v1/evolution/summary", token=device, base=base)
        check("device token on evolution API -> 401", st == 401, f"{st}")

        print("=== retired routes ===")
        for path in ["/api/v1/cli/pair/start", "/api/v1/cli/devices", "/api/v1/releases", "/api/v1/system/status"]:
            st, _ = http("POST" if path.endswith("/start") else "GET", path, {} if path.endswith("/start") else None,
                         token=tok["super"], base=base)
            check(f"retired {path} -> 404", st == 404, f"{st}")

        print("=== websocket handshakes ===")
        try:
            import websockets
        except Exception:
            print("  skip websockets checks (python package missing)")
        else:
            async def ws_try(token, query=""):
                uri = f"ws://127.0.0.1:{port}/ws" + (("?token=" + token) if query else "")
                hdr = {"Authorization": "Bearer " + token} if not query else None
                try:
                    async with websockets.connect(uri, additional_headers=hdr, open_timeout=4) as ws:
                        msg = await asyncio.wait_for(ws.recv(), 3)
                        return True, msg
                except Exception as e:
                    return False, str(e)

            ok, detail = asyncio.run(ws_try(tok["must"]))
            check("must-change account WS rejected", not ok, detail)
            ok, _ = asyncio.run(ws_try(device))
            check("device token WS rejected", not ok)
            ok, _ = asyncio.run(ws_try(tok["pagent"]))
            check("platform agent WS connects", ok)
            ok, _ = asyncio.run(ws_try(tok["super"]))
            check("super_admin WS connects", ok)
            ok, _ = asyncio.run(ws_try(tok["owner"]))
            check("tenant owner WS connects", ok)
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
    print("ALL PERMISSION MATRIX CHECKS PASSED")


if __name__ == "__main__":
    run()
