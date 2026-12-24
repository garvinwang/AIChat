#!/usr/bin/env python3
"""E2E + Node parity test for task 4.1:
- Auth guard: JWT bearer/cookie, CLI device tokens + scopes, invalid/expired/disabled/password-changed
- POST /api/v1/auth/login (Zod validation, rate limit, audit, cookie), logout, me, PATCH password
- CLI pairing: pair/start|poll|pending|:code|approve|reject, devices list, revoke + immediate revocation
Runs the exact same scenario against the Node controllers (probe) on cloned DB A and the Rust
server on cloned DB B (separate Redis DBs), then compares normalized transcripts, audit logs,
DB state and Redis state.
"""
import base64
import hashlib
import hmac
import http.client
import json
import os
import re
import subprocess
import sys
import time
import urllib.parse
from datetime import datetime, timezone

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_auth_rust"
NODE_DB = "omnidesk_auth_node"
RUST_PORT = 3119
BASE = f"http://127.0.0.1:{RUST_PORT}"
NODE_REDIS = "10"
RUST_REDIS = "11"
TENANT = "11111111-1111-4111-8111-111111111111"
PUBLIC_API_URL = "https://api.example.test"
PUBLIC_WEB_URL = "https://console.example.test"

ADMIN_PW = "AdminPassw0rd!2026"
OLD_PW = "OldPassw0rd!1"
NEW_PW = "NewPassw0rd!2"
RATE_PW = "RatePassw0rd!1"

UID_OPS = "44444444-4444-4444-8444-444444444401"
UID_AGENT = "44444444-4444-4444-8444-444444444402"
UID_DISABLED = "44444444-4444-4444-8444-444444444403"
UID_PWD = "44444444-4444-4444-8444-444444444404"
UID_RATE = "44444444-4444-4444-8444-444444444405"
UID_STALE = "44444444-4444-4444-8444-444444444406"

DEV_READ = "33333333-3333-4333-8333-333333333301"
DEV_ADMIN = "33333333-3333-4333-8333-333333333302"
DEV_NOREAD = "33333333-3333-4333-8333-333333333303"
DEV_REVOKED = "33333333-3333-4333-8333-333333333304"
DEV_FLAGGED = "33333333-3333-4333-8333-333333333305"

TOK_READ = "omd_dev_" + "1" * 48
TOK_ADMIN = "omd_dev_" + "2" * 48
TOK_NOREAD = "omd_dev_" + "3" * 48
TOK_REVOKED = "omd_dev_" + "4" * 48
TOK_FLAGGED = "omd_dev_" + "5" * 48

ISO_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$")
ISO_ANY_RE = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z")
UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
OMD_RE = re.compile(r"OMD-[A-Z2-9]{6}")

OMIT = object()


def load_env():
    vals = {}
    with open(os.path.join(ROOT, ".env")) as f:
        for line in f:
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, v = line.split("=", 1)
                vals[k.strip()] = v.strip()
    return vals


VALS = load_env()
REDIS_PW = VALS.get("REDIS_PASSWORD", "")


def psql(sql, db):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db,
         "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:400]}")
    return p.stdout.strip()


def redis_cli(args, db):
    p = subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={REDIS_PW}", "omnidesk-redis",
         "redis-cli", "-n", db, *args],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise RuntimeError(f"redis failed: {p.stderr}")
    return p.stdout.strip()


def scrypt_hash(password, salt_hex):
    dk = hashlib.scrypt(password.encode(), salt=salt_hex.encode(), n=16384, r=8, p=1,
                        dklen=64, maxmem=64 * 1024 * 1024)
    return f"scrypt:{salt_hex}:{dk.hex()}"


def sql_str(s):
    return "'" + s.replace("'", "''") + "'"


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def sign_jwt(sub, username, role, name, tenant=TENANT, iat=None, exp=None, ttl=3600):
    now = int(time.time())
    if iat is None:
        iat = now
    if exp is None:
        exp = now + ttl
    header = b64url(b'{"alg":"HS256","typ":"JWT"}')
    payload = b64url(json.dumps({
        "sub": sub, "username": username, "name": name, "role": role,
        "tenantId": tenant, "iat": iat, "exp": exp,
    }, ensure_ascii=False, separators=(",", ":")).encode())
    sig = hmac.new(VALS["JWT_SECRET"].encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest()
    return f"{header}.{payload}.{b64url(sig)}"


def verify_jwt(token):
    parts = token.split(".")
    assert len(parts) == 3, token
    header = json.loads(base64.urlsafe_b64decode(parts[0] + "=="))
    assert header == {"alg": "HS256", "typ": "JWT"}, header
    expected = base64.urlsafe_b64encode(
        hmac.new(VALS["JWT_SECRET"].encode(), f"{parts[0]}.{parts[1]}".encode(), hashlib.sha256).digest()
    ).rstrip(b"=").decode()
    assert parts[2] == expected, "bad jwt signature"
    return json.loads(base64.urlsafe_b64decode(parts[1] + "=="))


def env_base(which):
    env = os.environ.copy()
    for k, v in VALS.items():
        env[k] = v
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    redis_base = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + (RUST_DB if which == "rust" else NODE_DB)
    env["REDIS_URL"] = redis_base + "/" + (RUST_REDIS if which == "rust" else NODE_REDIS)
    env["PUBLIC_API_URL"] = PUBLIC_API_URL
    env["PUBLIC_WEB_URL"] = PUBLIC_WEB_URL
    env["STORAGE_DIR"] = "/tmp/omnidesk-p0-storage"
    env["SEED_DEMO_DATA"] = "false"
    env.pop("AUTH_DEV_BYPASS", None)
    return env


def run_node_probe(payload):
    env = env_base("node")
    p = subprocess.run(
        ["npx", "tsx", "--tsconfig", "apps/api/tsconfig.json", "rust/scripts/parity_auth_cli.ts"],
        cwd=ROOT, env=env, input=json.dumps(payload, ensure_ascii=False),
        capture_output=True, text=True, timeout=120,
    )
    for line in reversed(p.stdout.strip().splitlines()):
        if line.strip().startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"node probe failed: rc={p.returncode}\n{p.stdout}\n{p.stderr}")


ROUTES = {
    "login": ("POST", "/api/v1/auth/login", []),
    "logout": ("POST", "/api/v1/auth/logout", []),
    "me": ("GET", "/api/v1/auth/me", []),
    "password": ("PATCH", "/api/v1/auth/password", []),
    "pair_start": ("POST", "/api/v1/cli/pair/start", []),
    "pair_poll": ("POST", "/api/v1/cli/pair/poll", []),
    "pair_pending": ("GET", "/api/v1/cli/pair/pending", ["auth:admin"]),
    "pair_get": ("GET", "/api/v1/cli/pair/{code}", ["auth:admin"]),
    "pair_approve": ("POST", "/api/v1/cli/pair/{code}/approve", ["auth:admin"]),
    "pair_reject": ("POST", "/api/v1/cli/pair/{code}/reject", ["auth:admin"]),
    "devices": ("GET", "/api/v1/cli/devices", ["read"]),
    "revoke": ("POST", "/api/v1/cli/devices/{id}/revoke", ["auth:admin"]),
}


class Driver:
    def __init__(self, name, db, redis_db):
        self.name = name
        self.db = db
        self.redis_db = redis_db

    def call(self, action, body=OMIT, headers=None, code=None, id=None):
        method, path_tpl, scopes = ROUTES[action]
        headers = {k.lower(): v for k, v in (headers or {}).items()}
        if self.name == "node":
            payload = {"action": action, "headers": headers, "scopes": scopes}
            if body is not OMIT:
                payload["body"] = body
            if code is not None:
                payload["code"] = code
            if id is not None:
                payload["id"] = id
            r = run_node_probe(payload)
            return {"status": r["status"], "body": r["body"],
                    "setCookies": r.get("setCookies", [])}
        path = path_tpl
        if code is not None:
            path = path.replace("{code}", urllib.parse.quote(code, safe=""))
        if id is not None:
            path = path.replace("{id}", urllib.parse.quote(id, safe=""))
        data = None
        if body is not OMIT:
            data = json.dumps(body, ensure_ascii=False).encode()
            headers.setdefault("content-type", "application/json")
        conn = http.client.HTTPConnection("127.0.0.1", RUST_PORT, timeout=30)
        conn.request(method, path, body=data, headers=headers)
        resp = conn.getresponse()
        raw = resp.read()
        cookies = resp.headers.get_all("Set-Cookie") or []
        conn.close()
        parsed = None
        if raw:
            try:
                parsed = json.loads(raw.decode())
            except Exception:
                parsed = raw.decode()
        return {"status": resp.status, "body": parsed, "setCookies": cookies}

    def psql(self, sql):
        return psql(sql, self.db)

    def redis(self, args):
        return redis_cli(args, self.redis_db)


def iso_now_delta(s, expected_seconds, tolerance=15):
    assert isinstance(s, str) and ISO_RE.match(s), s
    dt = datetime.strptime(s, "%Y-%m-%dT%H:%M:%S.%fZ").replace(tzinfo=timezone.utc)
    delta = dt.timestamp() - time.time()
    assert abs(delta - expected_seconds) <= tolerance, (s, delta, expected_seconds)


def redact(obj):
    if isinstance(obj, str):
        if ISO_RE.match(obj):
            return "<ts>"
        return obj
    if isinstance(obj, list):
        return [redact(x) for x in obj]
    if isinstance(obj, dict):
        return {k: redact(v) for k, v in obj.items()}
    return obj


def norm_cookies(cookies):
    out = []
    for c in cookies:
        c = re.sub(r"^omnidesk_session=[^;]*", "omnidesk_session=<session>", c)
        c = re.sub(r"Expires=[^;]+", "Expires=<ts>", c)
        out.append(c)
    return out


def H(token=None, cookie=None, ip=None, ua=None):
    h = {}
    if token:
        h["authorization"] = f"Bearer {token}"
    if cookie:
        h["cookie"] = cookie
    if ip:
        h["x-forwarded-for"] = ip
    if ua:
        h["user-agent"] = ua
    return h


def scenario(d: Driver):
    steps = []
    checks = {}

    def rec(name, r, body=None, cookies=None):
        steps.append({
            "step": name,
            "status": r["status"],
            "body": redact(r["body"]) if body is None else body,
            "cookies": norm_cookies(r["setCookies"]) if cookies is None else cookies,
        })

    admin_id = d.psql("SELECT id FROM admin_users WHERE username='admin'")
    admin_name = d.psql("SELECT name FROM admin_users WHERE username='admin'")
    assert admin_id

    # ---- T1 guard unauthenticated / bad token ----
    rec("me-no-auth", d.call("me", headers=H(ip="10.9.0.10")))
    rec("me-bad-bearer", d.call("me", headers=H(token="bad.token.here", ip="10.9.0.10")))
    expired = sign_jwt(admin_id, "admin", "super_admin", admin_name,
                       iat=int(time.time()) - 7200, exp=int(time.time()) - 10)
    rec("me-expired-jwt", d.call("me", headers=H(token=expired, ip="10.9.0.10")))

    # manual JWTs for role/status/password checks
    ops_name = d.psql(f"SELECT name FROM admin_users WHERE id='{UID_OPS}'")
    agent_name = d.psql(f"SELECT name FROM admin_users WHERE id='{UID_AGENT}'")
    disabled_name = d.psql(f"SELECT name FROM admin_users WHERE id='{UID_DISABLED}'")
    stale_name = d.psql(f"SELECT name FROM admin_users WHERE id='{UID_STALE}'")
    ops_tok = sign_jwt(UID_OPS, "opsuser", "ops", ops_name)
    agent_tok = sign_jwt(UID_AGENT, "agentuser", "agent", agent_name)
    disabled_tok = sign_jwt(UID_DISABLED, "disabled1", "ops", disabled_name)
    stale_tok = sign_jwt(UID_STALE, "stale", "ops", stale_name, iat=1767225600, exp=int(time.time()) + 3600)
    rec("me-ops", d.call("me", headers=H(token=ops_tok, ip="10.9.0.10")))
    rec("me-agent", d.call("me", headers=H(token=agent_tok, ip="10.9.0.10")))
    rec("me-disabled", d.call("me", headers=H(token=disabled_tok, ip="10.9.0.10")))
    rec("me-stale-pwd", d.call("me", headers=H(token=stale_tok, ip="10.9.0.10")))

    # ---- T2 login validation ----
    login_cases = [
        ("login-empty", {}),
        ("login-short-pw", {"username": "a", "password": "123"}),
        ("login-long-user", {"username": "x" * 81, "password": "1234"}),
        ("login-nonstring", {"username": 123, "password": "1234"}),
        ("login-null", None),
        ("login-array", []),
    ]
    for name, body in login_cases:
        rec(name, d.call("login", body=body, headers=H(ip="10.9.1.1", ua="AuthTest/1.0")))
    rec("login-no-user", d.call("login", body={"username": "nouser", "password": ADMIN_PW},
                                headers=H(ip="10.9.1.1", ua="AuthTest/1.0")))
    rec("login-disabled", d.call("login", body={"username": "disabled1", "password": ADMIN_PW},
                                 headers=H(ip="10.9.1.1", ua="AuthTest/1.0")))
    rec("login-wrong-pw", d.call("login", body={"username": "admin", "password": "WrongPass!1"},
                                 headers=H(ip="10.9.1.1", ua="AuthTest/1.0")))

    # ---- T3 login success + cookie + JWT ----
    r = d.call("login", body={"username": "  ADMIN  ", "password": ADMIN_PW},
               headers=H(ip="10.9.0.1", ua="AuthTest/1.0"))
    assert r["status"] == 200, r
    admin_tok = r["body"]["token"]
    payload = verify_jwt(admin_tok)
    assert payload["sub"] == admin_id and payload["username"] == "admin" and payload["role"] == "super_admin", payload
    assert payload["tenantId"] == TENANT and payload["name"] == admin_name, payload
    assert payload["exp"] - payload["iat"] == 7 * 24 * 3600, payload
    assert r["body"]["user"] == {
        "id": admin_id, "username": "admin", "name": admin_name, "role": "super_admin",
        "scopes": ["read", "ops:write", "web:deploy", "auth:admin"],
    }, r["body"]["user"]
    assert len(r["setCookies"]) == 1, r["setCookies"]
    ck = r["setCookies"][0]
    assert ck.startswith(f"omnidesk_session={admin_tok}; Max-Age=604800; Path=/; Expires="), ck
    assert ck.endswith("; HttpOnly; Secure; SameSite=Lax"), ck
    exp_match = re.search(r"Expires=([^;]+)", ck)
    exp_dt = datetime.strptime(exp_match.group(1), "%a, %d %b %Y %H:%M:%S GMT").replace(tzinfo=timezone.utc)
    assert abs(exp_dt.timestamp() - (time.time() + 604800)) < 10, exp_match.group(1)
    rec("login-ok", r, body={"token": "<session>", "user": r["body"]["user"]},
        cookies=norm_cookies(r["setCookies"]))
    assert d.psql("SELECT last_login_at IS NOT NULL FROM admin_users WHERE username='admin'") == "t"

    # ---- T4 login rate limit (12 / 5min) ----
    statuses = []
    last_body = None
    for i in range(13):
        rr = d.call("login", body={"username": "rateuser", "password": "WrongPass!1"},
                    headers=H(ip="10.9.0.2", ua="AuthTest/1.0"))
        statuses.append(rr["status"])
        last_body = rr["body"]
    checks["login_rate"] = {"statuses": statuses, "last": redact(last_body)}
    assert statuses == [401] * 12 + [429], statuses

    # ---- T5 me with valid tokens ----
    rec("me-admin-bearer", d.call("me", headers=H(token=admin_tok, ip="10.9.0.10")))
    rec("me-admin-cookie", d.call("me", headers=H(cookie=f"omnidesk_session={admin_tok}", ip="10.9.0.10")))

    # ---- T6 CLI static devices auth/scopes/revocation flags ----
    rec("me-cli-admin", d.call("me", headers=H(token=TOK_ADMIN, ip="10.9.0.11")))
    rec("me-cli-revoked-db", d.call("me", headers=H(token=TOK_REVOKED, ip="10.9.0.11")))
    rec("me-cli-flagged", d.call("me", headers=H(token=TOK_FLAGGED, ip="10.9.0.11")))
    rec("me-cli-unknown", d.call("me", headers=H(token="omd_dev_" + "9" * 48, ip="10.9.0.11")))
    rec("devices-no-read-scope", d.call("devices", headers=H(token=TOK_NOREAD, ip="10.9.0.11")))
    rec("pair-pending-cli-read-403", d.call("pair_pending", headers=H(token=TOK_READ, ip="10.9.0.11")))

    # ---- T7 logout ----
    r = d.call("logout", headers=H(token=admin_tok, ip="10.9.0.12"))
    assert r["status"] == 200 and r["body"] == {"ok": True}, r
    assert r["setCookies"] == ["omnidesk_session=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT"], r["setCookies"]
    rec("logout-bearer", r)
    r = d.call("logout", headers=H(cookie=f"omnidesk_session={admin_tok}", ip="10.9.0.12"))
    rec("logout-cookie", r)
    r = d.call("logout", headers=H(token="invalid.token.value", ip="10.9.0.12"))
    rec("logout-invalid", r)

    # ---- T8 change password ----
    r = d.call("login", body={"username": "pwduser", "password": OLD_PW},
               headers=H(ip="10.9.4.1", ua="AuthTest/1.0"))
    assert r["status"] == 200, r
    pwd_tok_old = r["body"]["token"]
    rec("login-pwduser-old", r, body={"token": "<session>", "user": r["body"]["user"]},
        cookies=norm_cookies(r["setCookies"]))
    time.sleep(1.1)
    rec("password-no-auth", d.call("password", body={"oldPassword": OLD_PW, "newPassword": NEW_PW},
                                   headers=H(ip="10.9.4.1")))
    pw_cases = [
        ("password-empty", {}),
        ("password-short-old", {"oldPassword": "123", "newPassword": NEW_PW}),
        ("password-short-new", {"oldPassword": OLD_PW, "newPassword": "short"}),
        ("password-same", {"oldPassword": OLD_PW, "newPassword": OLD_PW}),
        ("password-wrong-old", {"oldPassword": "WrongOld1", "newPassword": NEW_PW}),
    ]
    for name, body in pw_cases:
        rec(name, d.call("password", body=body, headers=H(token=pwd_tok_old, ip="10.9.4.1")))
    rec("password-cli-token", d.call("password", body={"oldPassword": OLD_PW, "newPassword": NEW_PW},
                                     headers=H(token=TOK_ADMIN, ip="10.9.4.1")))
    r = d.call("password", body={"oldPassword": OLD_PW, "newPassword": NEW_PW},
               headers=H(token=pwd_tok_old, ip="10.9.4.1"))
    assert r["status"] == 200 and r["body"].get("ok") is True, r
    pwd_tok_new = r["body"]["token"]
    assert pwd_tok_new != pwd_tok_old
    p_new = verify_jwt(pwd_tok_new)
    assert p_new["sub"] == UID_PWD and p_new["username"] == "pwduser" and p_new["role"] == "ops", p_new
    assert p_new["exp"] - p_new["iat"] == 7 * 24 * 3600
    assert d.psql(f"SELECT password_updated_at IS NOT NULL FROM admin_users WHERE id='{UID_PWD}'") == "t"
    rec("password-ok", r, body={"ok": True, "token": "<session>"}, cookies=norm_cookies(r["setCookies"]))
    rec("me-old-pwd-token", d.call("me", headers=H(token=pwd_tok_old, ip="10.9.4.1")))
    rec("me-new-pwd-token", d.call("me", headers=H(token=pwd_tok_new, ip="10.9.4.1")))
    rec("login-old-pw-after", d.call("login", body={"username": "pwduser", "password": OLD_PW},
                                     headers=H(ip="10.9.4.2", ua="AuthTest/1.0")))
    r = d.call("login", body={"username": "pwduser", "password": NEW_PW},
               headers=H(ip="10.9.4.2", ua="AuthTest/1.0"))
    assert r["status"] == 200, r
    rec("login-new-pw-after", r, body={"token": "<session>", "user": r["body"]["user"]},
        cookies=norm_cookies(r["setCookies"]))

    # ---- T9 pair/start validation & rate limit ----
    start_cases = [
        ("pair-start-empty", {}),
        ("pair-start-null", None),
        ("pair-start-bad-fields", {"deviceName": "", "hostname": 5, "platform": ["x"], "requestedScopes": ["x"]}),
        ("pair-start-enum-num", {"deviceName": "x", "requestedScopes": [1]}),
        ("pair-start-long", {"deviceName": "x" * 81}),
        ("pair-start-host-long", {"deviceName": "ok", "hostname": "h" * 121}),
    ]
    for name, body in start_cases:
        rec(name, d.call("pair_start", body=body, headers=H(ip="10.9.1.2")))
    statuses = []
    last_body = None
    for i in range(11):
        rr = d.call("pair_start", body={}, headers=H(ip="10.9.0.3"))
        statuses.append(rr["status"])
        last_body = rr["body"]
    checks["pair_start_rate"] = {"statuses": statuses, "last": redact(last_body)}
    assert statuses == [400] * 10 + [429], statuses

    # ---- T10 pair/start success + DB row ----
    r = d.call("pair_start", body={
        "deviceName": "  终端 A  ", "hostname": "mbp", "platform": "darwin",
        "requestedScopes": ["read", "ops:write"],
    }, headers=H(ip="10.9.0.4"))
    assert r["status"] == 200, r
    code = r["body"]["code"]
    secret = r["body"]["pollSecret"]
    assert re.match(r"^OMD-[A-Z2-9]{6}$", code), code
    assert re.match(r"^[0-9a-f]{48}$", secret), secret
    assert r["body"]["approveUrl"] == f"{PUBLIC_WEB_URL}/cli?code={code}", r["body"]
    assert r["body"]["pollIntervalMs"] == 2500
    iso_now_delta(r["body"]["expiresAt"], 600, tolerance=10)
    rec("pair-start-ok", r, body={
        "code": "<code>", "pollSecret": "<secret>",
        "approveUrl": f"{PUBLIC_WEB_URL}/cli?code=<code>",
        "expiresAt": "<ts>", "pollIntervalMs": 2500,
    })
    row = d.psql(
        "SELECT device_name, hostname, platform, array_to_string(requested_scopes, ','), status, "
        "poll_secret_hash, client_ip, EXTRACT(EPOCH FROM expires_at) - EXTRACT(EPOCH FROM NOW()) "
        f"FROM cli_pairing_codes WHERE code='{code}'"
    ).split("\t")
    assert row[:6] == ["终端 A", "mbp", "darwin", "read,ops:write", "pending",
                       hashlib.sha256(secret.encode()).hexdigest()], row
    assert row[6] == "10.9.0.4" and 590 <= float(row[7]) <= 601, row
    checks["pair_start_row"] = [row[0], row[1], row[2], row[3], row[4], row[6], True, True]

    # ---- T11 pair/poll validation/pending/rate limit ----
    rec("pair-poll-empty", d.call("pair_poll", body={}, headers=H(ip="10.9.2.1")))
    rec("pair-poll-short", d.call("pair_poll", body={"code": "ab", "pollSecret": "short"},
                                  headers=H(ip="10.9.2.1")))
    rec("pair-poll-unknown", d.call("pair_poll", body={"code": "OMD-XXXXXX", "pollSecret": "a" * 16},
                                    headers=H(ip="10.9.2.1")))
    rec("pair-poll-pending", d.call("pair_poll", body={"code": f"  {code.lower()}  ", "pollSecret": secret},
                                    headers=H(ip="10.9.2.1")))
    d.redis(["SET", "ratelimit:cli_pair_poll:10.9.0.5", "60", "EX", "60"])
    rec("pair-poll-rate", d.call("pair_poll", body={"code": "OMD-XXXXXX", "pollSecret": "a" * 16},
                                 headers=H(ip="10.9.0.5")))

    # ---- T12 pair pending/get ----
    r = d.call("pair_get", code=code, headers=H(token=admin_tok, ip="10.9.3.1"))
    assert r["status"] == 200 and r["body"]["item"]["code"] == code, r
    assert r["body"]["item"]["status"] == "pending"
    assert r["body"]["item"]["deviceName"] == "终端 A"
    rec("pair-get-ok", r, body={"item": {
        "code": "<code>", "deviceName": "终端 A", "hostname": "mbp", "platform": "darwin",
        "requestedScopes": ["read", "ops:write"], "status": "pending",
        "clientIp": "10.9.0.4", "expiresAt": "<ts>", "createdAt": "<ts>",
    }})
    rec("pair-get-unknown", d.call("pair_get", code="OMD-ZZZZZZ", headers=H(token=admin_tok, ip="10.9.3.1")))
    rec("pair-get-cli-read-403", d.call("pair_get", code=code, headers=H(token=TOK_READ, ip="10.9.3.1")))
    r = d.call("pair_pending", headers=H(token=TOK_ADMIN, ip="10.9.3.1"))
    assert r["status"] == 200 and len(r["body"]["items"]) == 1, r
    rec("pair-pending-ok", r, body={"items": [{
        "code": "<code>", "deviceName": "终端 A", "hostname": "mbp", "platform": "darwin",
        "requestedScopes": ["read", "ops:write"], "status": "pending",
        "clientIp": "10.9.0.4", "expiresAt": "<ts>", "createdAt": "<ts>",
    }]})
    rec("pair-pending-no-auth", d.call("pair_pending", headers=H(ip="10.9.3.1")))

    # ---- T13 approve ----
    rec("pair-approve-cli-read-403", d.call("pair_approve", code=code, body={},
                                            headers=H(token=TOK_READ, ip="10.9.3.1")))
    rec("pair-approve-bad-scopes", d.call("pair_approve", code=code, body={"scopes": ["bad"]},
                                          headers=H(token=admin_tok, ip="10.9.3.1")))
    rec("pair-approve-unknown", d.call("pair_approve", code="OMD-ZZZZZZ", body={},
                                       headers=H(token=admin_tok, ip="10.9.3.1")))
    r = d.call("pair_approve", code=code, body={"scopes": ["read", "web:deploy", "ops:write"]},
               headers=H(token=admin_tok, ip="10.9.3.1"))
    assert r["status"] == 200 and r["body"]["ok"] is True, r
    dev = r["body"]["device"]
    device_id = dev["id"]
    assert UUID_RE.fullmatch(device_id), dev
    token_prefix = dev["token_prefix"]
    assert re.match(r"^omd_dev_[0-9a-f]{6}$", token_prefix), dev
    assert dev["name"] == "终端 A" and dev["hostname"] == "mbp" and dev["platform"] == "darwin"
    assert dev["scopes"] == ["read", "web:deploy", "ops:write"] and dev["status"] == "active"
    assert ISO_RE.match(dev["created_at"]), dev
    assert set(dev.keys()) == {"id", "name", "hostname", "platform", "token_prefix", "scopes", "status", "created_at"}, dev
    rec("pair-approve-ok", r, body={"ok": True, "device": {
        "id": "<deviceId>", "name": "终端 A", "hostname": "mbp", "platform": "darwin",
        "token_prefix": "<prefix>", "scopes": ["read", "web:deploy", "ops:write"],
        "status": "active", "created_at": "<ts>",
    }})
    prow = d.psql(
        f"SELECT p.status, p.approved_device_id, p.issued_token_enc LIKE 'v1:%', dv.admin_user_id "
        f"FROM cli_pairing_codes p JOIN cli_devices dv ON dv.id=p.approved_device_id "
        f"WHERE p.code='{code}'"
    ).split("\t")
    assert prow == ["approved", device_id, "t", admin_id], prow
    rec("pair-approve-again", d.call("pair_approve", code=code, body={},
                                     headers=H(token=admin_tok, ip="10.9.3.1")))

    # ---- T14 poll approved: one-time token retrieval ----
    r = d.call("pair_poll", body={"code": code, "pollSecret": secret}, headers=H(ip="10.9.2.2"))
    assert r["status"] == 200 and r["body"]["status"] == "approved", r
    dev_token = r["body"]["token"]
    assert re.match(r"^omd_dev_[0-9a-f]{48}$", dev_token), dev_token
    assert dev_token[:14] == token_prefix
    assert r["body"]["deviceId"] == device_id and r["body"]["deviceName"] == "终端 A"
    assert r["body"]["scopes"] == ["read", "web:deploy", "ops:write"]
    rec("pair-poll-approved", r, body={
        "status": "approved", "token": "<deviceToken>", "deviceId": "<deviceId>",
        "deviceName": "终端 A", "scopes": ["read", "web:deploy", "ops:write"],
    })
    assert d.psql(f"SELECT status, issued_token_enc IS NULL FROM cli_pairing_codes WHERE code='{code}'") == "consumed\tt"
    assert d.psql(f"SELECT token_hash FROM cli_devices WHERE id='{device_id}'") == hashlib.sha256(dev_token.encode()).hexdigest()
    assert d.psql(f"SELECT last_ip FROM cli_devices WHERE id='{device_id}'") == "10.9.0.4"
    rec("pair-poll-consumed", d.call("pair_poll", body={"code": code, "pollSecret": secret},
                                     headers=H(ip="10.9.2.2")))
    rec("me-new-device", d.call("me", headers=H(token=dev_token, ip="10.9.3.1")),
        body={"actor": {
            "actorType": "cli_device", "id": "<deviceId>", "username": None,
            "name": "CLI:终端 A", "role": "cli",
            "scopes": ["read", "web:deploy", "ops:write"],
        }})
    time.sleep(0.4)

    # ---- T15 reject + rejected poll ----
    r = d.call("pair_start", body={"deviceName": "终端 B"}, headers=H(ip="10.9.0.6"))
    assert r["status"] == 200, r
    code_b, secret_b = r["body"]["code"], r["body"]["pollSecret"]
    assert d.psql(f"SELECT array_to_string(requested_scopes, ','), hostname IS NULL, platform IS NULL "
                  f"FROM cli_pairing_codes WHERE code='{code_b}'") == "read,ops:write,web:deploy,auth:admin\tt\tt"
    r = d.call("pair_reject", code=code_b, headers=H(token=admin_tok, ip="10.9.3.1"))
    assert r["status"] == 200 and r["body"] == {"ok": True, "code": code_b}, r
    rec("pair-reject-ok", r, body={"ok": True, "code": "<code>"})
    assert d.psql(f"SELECT status FROM cli_pairing_codes WHERE code='{code_b}'") == "rejected"
    rec("pair-reject-again", d.call("pair_reject", code=code_b, headers=H(token=admin_tok, ip="10.9.3.1")))
    rec("pair-poll-rejected", d.call("pair_poll", body={"code": code_b, "pollSecret": secret_b},
                                     headers=H(ip="10.9.2.3")))

    # ---- T16 expired flows ----
    def start_expired(name):
        rr = d.call("pair_start", body={"deviceName": name}, headers=H(ip="10.9.0.7"))
        assert rr["status"] == 200, rr
        c, s = rr["body"]["code"], rr["body"]["pollSecret"]
        d.psql(f"UPDATE cli_pairing_codes SET expires_at = NOW() - interval '1 minute' WHERE code='{c}'")
        return c, s

    c1, s1 = start_expired("终端 C1")
    rec("pair-poll-expired", d.call("pair_poll", body={"code": c1, "pollSecret": s1}, headers=H(ip="10.9.2.4")))
    assert d.psql(f"SELECT status FROM cli_pairing_codes WHERE code='{c1}'") == "expired"
    c2, _ = start_expired("终端 C2")
    r = d.call("pair_get", code=c2, headers=H(token=admin_tok, ip="10.9.3.1"))
    assert r["status"] == 200 and r["body"]["item"]["status"] == "expired", r
    rec("pair-get-expired", r, body={"item": {
        "code": "<code>", "deviceName": "终端 C2", "hostname": None, "platform": None,
        "requestedScopes": ["read", "ops:write", "web:deploy", "auth:admin"], "status": "expired",
        "clientIp": "10.9.0.7", "expiresAt": "<ts>", "createdAt": "<ts>",
    }})
    assert d.psql(f"SELECT status FROM cli_pairing_codes WHERE code='{c2}'") == "pending"
    c3, _ = start_expired("终端 C3")
    rec("pair-approve-expired", d.call("pair_approve", code=c3, body={},
                                       headers=H(token=admin_tok, ip="10.9.3.1")))
    assert d.psql(f"SELECT status FROM cli_pairing_codes WHERE code='{c3}'") == "expired"
    c4, _ = start_expired("终端 C4")
    r = d.call("pair_pending", headers=H(token=admin_tok, ip="10.9.3.1"))
    assert r["status"] == 200 and r["body"]["items"] == [], r
    rec("pair-pending-auto-expire", r)
    assert d.psql(f"SELECT status FROM cli_pairing_codes WHERE code='{c4}'") == "expired"
    assert d.psql(f"SELECT status FROM cli_pairing_codes WHERE code='{c2}'") == "expired"

    # ---- T17 devices list ----
    time.sleep(0.4)
    r = d.call("devices", headers=H(token=TOK_READ, ip="10.9.3.2"))
    assert r["status"] == 200, r
    items = r["body"]["items"]
    assert len(items) == 6, [x["name"] for x in items]
    order_names = [x["name"] for x in items]
    assert order_names[0] == "终端 A", order_names
    norm_items = []
    for it in items:
        assert set(it.keys()) == {"id", "name", "hostname", "platform", "tokenPrefix", "scopes", "status",
                                  "lastUsedAt", "lastIp", "revokedAt", "createdAt"}, it
        if it["id"] == device_id:
            nid, pref = "<deviceId>", "<prefix>"
        else:
            nid, pref = it["id"], it["tokenPrefix"]
        norm_items.append({
            "id": nid, "name": it["name"], "hostname": it["hostname"], "platform": it["platform"],
            "tokenPrefix": pref, "scopes": it["scopes"], "status": it["status"],
            "lastUsedAt": "set" if it["lastUsedAt"] else None,
            "lastIp": it["lastIp"],
            "revokedAt": "set" if it["revokedAt"] else None,
            "createdAt": "<ts>" if it["createdAt"] else None,
        })
    norm_items.sort(key=lambda x: x["name"])
    # verify last_used_at actually updated for the two used CLI devices
    by_name = {x["name"]: x for x in norm_items}
    assert by_name["终端 A"]["lastUsedAt"] == "set" and by_name["终端 A"]["lastIp"] == "10.9.3.1", by_name["终端 A"]
    assert by_name["Static Read"]["lastUsedAt"] == "set" and by_name["Static Read"]["lastIp"] == "10.9.3.2", by_name["Static Read"]
    rec("devices-ok", r, body={"items": norm_items})
    checks["devices_order"] = order_names
    rec("devices-agent-ok", d.call("devices", headers=H(token=agent_tok, ip="10.9.3.2")),
        body={"count": len(d.call("devices", headers=H(token=agent_tok, ip="10.9.3.3"))["body"]["items"])})
    rec("devices-no-auth", d.call("devices", headers=H(ip="10.9.3.2")))

    # ---- T18 revoke ----
    rec("revoke-cli-read-403", d.call("revoke", id=device_id, headers=H(token=TOK_READ, ip="10.9.3.1")))
    rec("revoke-unknown", d.call("revoke", id="33333333-3333-4333-8333-333333333399",
                                 headers=H(token=admin_tok, ip="10.9.3.1")))
    rec("revoke-invalid-uuid", d.call("revoke", id="not-a-uuid", headers=H(token=admin_tok, ip="10.9.3.1")))
    r = d.call("revoke", id=device_id, headers=H(token=admin_tok, ip="10.9.3.1"))
    assert r["status"] == 200 and r["body"] == {"ok": True, "id": device_id, "status": "revoked"}, r
    rec("revoke-ok", r, body={"ok": True, "id": "<deviceId>", "status": "revoked"})
    assert d.psql(f"SELECT status, revoked_at IS NOT NULL FROM cli_devices WHERE id='{device_id}'") == "revoked\tt"
    key = "cli:revoked:" + hashlib.sha256(dev_token.encode()).hexdigest()
    assert d.redis(["GET", key]) == "1"
    ttl = int(d.redis(["TTL", key]))
    assert 60 * 60 * 24 * 29 <= ttl <= 60 * 60 * 24 * 30, ttl
    rec("me-after-revoke-flag", d.call("me", headers=H(token=dev_token, ip="10.9.3.1")))
    d.redis(["DEL", key])
    rec("me-after-revoke-db", d.call("me", headers=H(token=dev_token, ip="10.9.3.1")))

    # ---- snapshots ----
    checks["audit"] = audit_snapshot(d)
    checks["redis"] = {
        "login_rate_count": d.redis(["GET", "ratelimit:login:10.9.0.2:rateuser"]),
        "pair_start_count": d.redis(["GET", "ratelimit:cli_pair_start:10.9.0.3"]),
        "pair_poll_count": d.redis(["GET", "ratelimit:cli_pair_poll:10.9.0.5"]),
        "flagged_exists": d.redis(["GET", "cli:revoked:" + hashlib.sha256(TOK_FLAGGED.encode()).hexdigest()]),
        "revoked_key_deleted": d.redis(["EXISTS", key]),
    }
    checks["admin_users"] = d.psql(
        "SELECT username, role, status, password_updated_at IS NOT NULL AS pwd_upd, "
        "(last_login_at IS NOT NULL) AS logged "
        "FROM admin_users ORDER BY username"
    )
    checks["cli_devices"] = d.psql(
        "SELECT name, COALESCE(hostname,'<null>'), COALESCE(platform,'<null>'), "
        "(token_prefix ~ '^omd_dev_[0-9a-f]{6}$') AS pref, (token_hash ~ '^[0-9a-f]{64}$') AS hash_ok, "
        "array_to_string(scopes, ','), status, admin_user_id IS NOT NULL AS has_admin, "
        "(last_used_at IS NOT NULL) AS used, COALESCE(last_ip,'<null>'), "
        "(revoked_at IS NOT NULL) AS revoked, (created_at < '2026-12-01') AS seeded "
        "FROM cli_devices ORDER BY name"
    )
    checks["cli_pairing_codes"] = d.psql(
        "SELECT device_name, COALESCE(hostname,'<null>'), COALESCE(platform,'<null>'), "
        "array_to_string(requested_scopes, ','), status, COALESCE(client_ip,'<null>'), "
        "(poll_secret_hash ~ '^[0-9a-f]{64}$') AS hash_ok, approved_device_id IS NOT NULL AS has_dev, "
        "issued_token_enc IS NOT NULL AS has_tok, COALESCE(issued_token_enc LIKE 'v1:%', false) AS enc "
        "FROM cli_pairing_codes ORDER BY device_name, status, COALESCE(client_ip,'')"
    )
    checks["pwduser_hash_is_new"] = (
        d.psql(f"SELECT password_hash FROM admin_users WHERE id='{UID_PWD}'").startswith("scrypt:")
    )
    return {"steps": steps, "checks": checks}


def audit_snapshot(d):
    out = d.psql(
        "SELECT action, actor_type, COALESCE(actor_id,''), actor_label, resource_type, "
        "COALESCE(resource_id,''), summary, meta_json::text, COALESCE(ip,'') "
        "FROM audit_logs ORDER BY 1,2,3,4,5,6,7,8,9"
    )
    rows = []
    for line in out.splitlines():
        cols = line.split("\t")
        for idx, col in enumerate(cols):
            col = ISO_ANY_RE.sub("<ts>", col)
            col = UUID_RE.sub("<uuid>", col)
            col = OMD_RE.sub("<code>", col)
            cols[idx] = col
        rows.append(cols)
    return rows


def setup_dbs():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(
            ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
             "-c", f"DROP DATABASE IF EXISTS {db};",
             "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
            check=True, capture_output=True,
        )
    for db in (RUST_DB, NODE_DB):
        psql("DELETE FROM cli_pairing_codes; DELETE FROM cli_devices; DELETE FROM audit_logs;", db)
        # known admin password
        psql(f"UPDATE admin_users SET password_hash={sql_str(scrypt_hash(ADMIN_PW, 'aa' * 16))} "
             f"WHERE username='admin'", db)
        users = [
            (UID_OPS, "opsuser", "运营员", "ops", "active", RATE_PW, "NULL"),
            (UID_AGENT, "agentuser", "普通客服", "agent", "active", RATE_PW, "NULL"),
            (UID_DISABLED, "disabled1", "停用账号", "ops", "disabled", RATE_PW, "NULL"),
            (UID_PWD, "pwduser", "改密用户", "ops", "active", OLD_PW, "NULL"),
            (UID_RATE, "rateuser", "限流用户", "ops", "active", RATE_PW, "NULL"),
            (UID_STALE, "stale", "旧会话用户", "ops", "active", RATE_PW, "'2026-01-02T00:00:00.000Z'"),
        ]
        for uid, uname, name, role, status, pw, pwd_upd in users:
            psql(
                "INSERT INTO admin_users (id, tenant_id, username, name, password_hash, role, status, password_updated_at) "
                f"VALUES ('{uid}', '{TENANT}', {sql_str(uname)}, {sql_str(name)}, "
                f"{sql_str(scrypt_hash(pw, 'bb' * 16))}, '{role}', '{status}', {pwd_upd}) "
                "ON CONFLICT (id) DO UPDATE SET username=EXCLUDED.username",
                db,
            )
        devices = [
            (DEV_READ, "Static Read", TOK_READ, ["read"], "active", "2026-01-01T10:00:00Z", None, None),
            (DEV_ADMIN, "Static Admin", TOK_ADMIN, ["read", "ops:write", "web:deploy", "auth:admin"], "active",
             "2026-01-02T10:00:00Z", None, None),
            (DEV_NOREAD, "Static NoRead", TOK_NOREAD, ["ops:write"], "active", "2026-01-03T10:00:00Z", None, None),
            (DEV_REVOKED, "Static Revoked", TOK_REVOKED, ["read"], "revoked", "2026-01-04T10:00:00Z",
             "10.0.0.9", "2026-01-05T10:00:00Z"),
            (DEV_FLAGGED, "Static Flagged", TOK_FLAGGED, ["read"], "active", "2026-01-05T10:00:00Z", None, None),
        ]
        for did, name, tok, scopes, status, created, last_ip, revoked_at in devices:
            arr = "ARRAY[" + ",".join(sql_str(s) for s in scopes) + "]::text[]"
            psql(
                "INSERT INTO cli_devices (id, tenant_id, admin_user_id, name, hostname, platform, "
                "token_prefix, token_hash, scopes, status, last_ip, revoked_at, created_at) VALUES ("
                f"'{did}', '{TENANT}', NULL, {sql_str(name)}, 'host-{name}', 'linux', "
                f"{sql_str(tok[:14])}, {sql_str(hashlib.sha256(tok.encode()).hexdigest())}, {arr}, "
                f"'{status}', {sql_str(last_ip) if last_ip else 'NULL'}, "
                f"{sql_str(revoked_at) if revoked_at else 'NULL'}, '{created}')",
                db,
            )
    for rdb in (NODE_REDIS, RUST_REDIS):
        redis_cli(["FLUSHDB"], rdb)
        redis_cli(["SET", "cli:revoked:" + hashlib.sha256(TOK_FLAGGED.encode()).hexdigest(), "1", "EX", "2592000"], rdb)


def main():
    setup_dbs()
    env = env_base("rust")
    env["API_PORT"] = str(RUST_PORT)
    logf = open("/tmp/auth-cli-rust.log", "w")
    proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env,
                            stdout=logf, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(80):
            try:
                urllib.request.urlopen(BASE + "/api/health", timeout=1)
                break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("rust server not ready")

        print("=== Node scenario ===")
        node_driver = Driver("node", NODE_DB, NODE_REDIS)
        node_res = scenario(node_driver)
        print("=== Rust scenario ===")
        rust_driver = Driver("rust", RUST_DB, RUST_REDIS)
        rust_res = scenario(rust_driver)

        # compare steps one by one for readable diffs
        assert len(node_res["steps"]) == len(rust_res["steps"])
        for ns, rs in zip(node_res["steps"], rust_res["steps"]):
            assert ns["step"] == rs["step"]
            if ns != rs:
                print(f"MISMATCH step {ns['step']}:")
                print("  node:", json.dumps(ns, ensure_ascii=False))
                print("  rust:", json.dumps(rs, ensure_ascii=False))
                raise AssertionError(f"step mismatch: {ns['step']}")
        for key in ("login_rate", "pair_start_rate"):
            if node_res["checks"][key] != rust_res["checks"][key]:
                print(f"MISMATCH check {key}:")
                print("  node:", json.dumps(node_res["checks"][key], ensure_ascii=False))
                print("  rust:", json.dumps(rust_res["checks"][key], ensure_ascii=False))
                raise AssertionError(f"check mismatch: {key}")
        for key in node_res["checks"]:
            if key in ("login_rate", "pair_start_rate"):
                continue
            if node_res["checks"][key] != rust_res["checks"][key]:
                print(f"MISMATCH check {key}:")
                print("  node:", node_res["checks"][key])
                print("  rust:", rust_res["checks"][key])
                raise AssertionError(f"check mismatch: {key}")
        print(f"  OK {len(node_res['steps'])} HTTP steps parity (status/body/cookies normalized)")
        print(f"  OK rate limits, audit logs ({len(node_res['checks']['audit'])} rows), DB snapshots, Redis state")
        print("AUTH + CLI PAIRING/REVOKE E2E: ALL PASS")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        logf.close()


if __name__ == "__main__":
    import urllib.request
    main()
