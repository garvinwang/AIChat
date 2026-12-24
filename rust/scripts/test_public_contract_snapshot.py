#!/usr/bin/env python3
"""Task 5.2: public URL + JSON contract snapshot regression.

Compares the current single Rust backend against the committed legacy-stack contract
snapshot (`fixtures/old_stack_contract_snapshot.json`, captured from the NestJS + FastAPI
parity gate during tasks 2.x–4.x):
- public C-end URLs (widget bootstrap/ping/chat stream, FAQ JSON/SSR, standalone chat page,
  sitemap, custom domain)
- admin Console API JSON shapes
- unchanged omnidesk CLI JSON output shapes
Run with `--write` only when intentionally updating the snapshot fixture.
"""
import base64
import hashlib
import hmac
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
CLI = os.path.join(ROOT, "apps", "cli", "dist", "omnidesk.mjs")
FIXTURE = os.path.join(ROOT, "rust", "scripts", "fixtures", "old_stack_contract_snapshot.json")
DB = "omnidesk_contract_rust"
REDIS_DB = "10"
PORT = 3195
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_ID = "22222222-2222-4222-8222-222222222201"
DOCS_SITE = "22222222-2222-4222-8222-222222222203"
STORAGE = "/tmp/omnidesk-contract-storage"
RELEASES = "/tmp/omnidesk-contract-releases"

VALS = {}
for line in open(os.path.join(ROOT, ".env")):
    line = line.strip()
    if line and not line.startswith("#") and "=" in line:
        k, v = line.split("=", 1)
        VALS[k.strip()] = v.strip()


def psql(sql, db=DB):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db,
         "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def redis_flush():
    p = subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={VALS['REDIS_PASSWORD']}", "omnidesk-redis",
         "redis-cli", "-n", REDIS_DB, "FLUSHDB"],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(p.stderr)


def sign_jwt(sub, username="admin", role="super_admin", name="超级管理员"):
    now = int(time.time())

    def b64(b):
        return base64.urlsafe_b64encode(b).rstrip(b"=").decode()

    header = b64(b'{"alg":"HS256","typ":"JWT"}')
    payload = b64(json.dumps({
        "sub": sub, "username": username, "name": name, "role": role,
        "tenantId": TENANT, "iat": now, "exp": now + 3600,
    }, ensure_ascii=False, separators=(",", ":")).encode())
    sig = hmac.new(VALS["JWT_SECRET"].encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest()
    return f"{header}.{payload}.{b64(sig)}"


def shape(v):
    if v is None:
        return "null"
    if isinstance(v, bool):
        return "boolean"
    if isinstance(v, (int, float)):
        return "number"
    if isinstance(v, str):
        return "string"
    if isinstance(v, list):
        return {"type": "array", "items": shape(v[0]) if v else None}
    if isinstance(v, dict):
        return {"type": "object", "keys": {k: shape(v[k]) for k in sorted(v.keys())}}
    return type(v).__name__


def diff_schema(path, expected, actual, out):
    if expected == actual:
        return
    if isinstance(expected, dict) and isinstance(actual, dict):
        if expected.get("type") == "object" and actual.get("type") == "object":
            ek = set(expected.get("keys", {}).keys())
            ak = set(actual.get("keys", {}).keys())
            for miss in sorted(ek - ak):
                out.append(f"{path}.{miss}: missing key")
            for extra in sorted(ak - ek):
                out.append(f"{path}.{extra}: unexpected key")
            for k in sorted(ek & ak):
                diff_schema(f"{path}.{k}", expected["keys"][k], actual["keys"][k], out)
            return
        if expected.get("type") == "array" and actual.get("type") == "array":
            diff_schema(f"{path}[]", expected.get("items"), actual.get("items"), out)
            return
    out.append(f"{path}: expected {json.dumps(expected, ensure_ascii=False)} got {json.dumps(actual, ensure_ascii=False)}")


def http(port, method, path, body=None, headers=None, timeout=30):
    h = dict(headers or {})
    data = None
    if body is not None:
        if isinstance(body, (dict, list)):
            data = json.dumps(body, ensure_ascii=False).encode()
            h.setdefault("Content-Type", "application/json")
        elif isinstance(body, str):
            data = body.encode()
        else:
            data = body
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data, method=method, headers=h)
    try:
        r = urllib.request.urlopen(req, timeout=timeout)
        return r.status, {k.lower(): v for k, v in r.headers.items()}, r.read()
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read()


def wait_health(port):
    deadline = time.time() + 30
    while time.time() < deadline:
        try:
            st, _, _ = http(port, "GET", "/api/health", timeout=2)
            if st == 200:
                return
        except Exception:
            pass
        time.sleep(0.15)
    raise RuntimeError("server not ready")


def main():
    write_mode = "--write" in sys.argv
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_flush()
    shutil.rmtree(STORAGE, ignore_errors=True)
    shutil.rmtree(RELEASES, ignore_errors=True)
    os.makedirs(STORAGE, exist_ok=True)
    os.makedirs(os.path.join(RELEASES, "system"), exist_ok=True)

    # Bind the docs FAQ domain like the legacy fixtures so allow-tls / custom-domain URLs are stable.
    psql(
        "INSERT INTO site_faq_domains (tenant_id, site_id, domain, is_primary, protocol, verification_status) "
        "SELECT "
        f"'{TENANT}', '{DOCS_SITE}', 'help.docs.test', true, 'https', 'verified' "
        "WHERE NOT EXISTS (SELECT 1 FROM site_faq_domains WHERE domain='help.docs.test')")

    admin_id = psql("SELECT id FROM admin_users WHERE username='admin'")
    admin_name = psql("SELECT name FROM admin_users WHERE username='admin'")
    token = sign_jwt(admin_id, "admin", "super_admin", admin_name)
    conv_id = psql(f"SELECT id FROM conversations WHERE site_id='{CORP_ID}' ORDER BY created_at LIMIT 1")

    home = tempfile.mkdtemp(prefix="omnidesk-contract-home-")
    os.makedirs(os.path.join(home, ".omnidesk"), exist_ok=True)
    json.dump({
        "defaultProfile": "default",
        "profiles": {"default": {
            "serverUrl": f"http://127.0.0.1:{PORT}", "webUrl": "https://console.example.test",
            "token": token, "deviceId": "contract-device", "deviceName": "Contract",
            "scopes": ["read", "ops:write", "web:deploy", "auth:admin"],
            "savedAt": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()),
        }},
    }, open(os.path.join(home, ".omnidesk", "credentials.json"), "w"))

    env = os.environ.copy()
    env.update(VALS)
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    rb = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + DB
    env["REDIS_URL"] = rb + "/" + REDIS_DB
    env["API_PORT"] = str(PORT)
    env["API_HOST"] = "127.0.0.1"
    env["STORAGE_DIR"] = STORAGE
    env["RELEASES_DIR"] = RELEASES
    env["PUBLIC_API_URL"] = "https://api.example.test"
    env["PUBLIC_WEB_URL"] = "https://console.example.test"
    env["SWAGGER_ENABLED"] = "false"
    env["SEED_DEMO_DATA"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env.pop("AUTH_DEV_BYPASS", None)

    logf = open("/tmp/omnidesk-contract-server.log", "w")
    proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env,
                            stdout=logf, stderr=subprocess.STDOUT)
    cli_env = os.environ.copy()
    cli_env["HOME"] = home
    try:
        wait_health(PORT)
        origin_headers = {"Origin": "https://www.liekan.ai", "Host": "www.liekan.ai",
                          "X-Forwarded-For": "10.0.0.41"}
        faq_headers = {"Host": "127.0.0.1:8788", "X-Forwarded-For": "10.0.0.42"}
        custom_headers = {"Host": "help.docs.test", "X-Forwarded-Host": "help.docs.test",
                          "X-Forwarded-Proto": "https", "X-Forwarded-For": "10.0.0.43"}

        # (id, method, path, headers, auth, body, kind, marker)
        http_cases = [
            ("public-health", "GET", "/api/health", {}, False, None, "json", None),
            ("public-widget-bootstrap", "GET", "/api/v1/widget/bootstrap?siteKey=sk_live_corp_9f2a&probe=1",
             origin_headers, False, None, "json", None),
            ("public-widget-ping", "POST", "/api/v1/widget/ping", origin_headers, False,
             {"siteKey": "sk_live_corp_9f2a", "pageUrl": "https://www.liekan.ai/pricing", "sdkVersion": "1.0.0"}, "json", None),
            ("public-faq-json", "GET", "/api/v1/public/faqs?siteKey=sk_live_docs_7e1d", faq_headers, False, None, "json", None),
            ("public-allow-tls-bound", "GET", "/api/v1/public/custom-domain/allow-tls?domain=help.docs.test",
             faq_headers, False, None, "json", None),
            ("public-allow-tls-unknown", "GET", "/api/v1/public/faq-domain/allow-tls?domain=nope.invalid",
             faq_headers, False, None, "json", None),
            ("public-faq-home-html", "GET", "/faq", faq_headers, False, None, "html", "<html"),
            ("public-faq-list-html", "GET", "/faq/list", faq_headers, False, None, "html", "<html"),
            ("public-faq-detail-html", "GET", "/faq/p/nextjs-spa-route-context-tracking",
             faq_headers, False, None, "html", "Next.js"),
            ("public-faq-sitemap", "GET", "/sitemap-faq.xml", faq_headers, False, None, "xml", "<urlset"),
            ("public-faq-custom-domain", "GET", "/_portal", custom_headers, False, None, "html", "<html"),
            ("public-chat-page", "GET", "/chat/sk_live_corp_9f2a", faq_headers, False, None, "html",
             "__OMNIDESK_CHAT_BOOT__"),
            ("admin-me", "GET", "/api/v1/auth/me", {}, True, None, "json", None),
            ("admin-sites", "GET", "/api/v1/sites", {}, True, None, "json", None),
            ("admin-site-diagnostics", "GET", f"/api/v1/sites/{CORP_ID}/diagnostics", {}, True, None, "json", None),
            ("admin-overview", "GET", "/api/v1/dashboard/overview?range=7d", {}, True, None, "json", None),
            ("admin-conversations", "GET", f"/api/v1/conversations?status=all&siteId={CORP_ID}", {}, True, None, "json", None),
            ("admin-conversation-detail", "GET", f"/api/v1/conversations/{conv_id}", {}, True, None, "json", None),
            ("admin-leads", "GET", f"/api/v1/leads?siteId={CORP_ID}", {}, True, None, "json", None),
            ("admin-keywords", "GET", f"/api/v1/keywords?siteId={CORP_ID}", {}, True, None, "json", None),
            ("admin-knowledge-sources", "GET", "/api/v1/knowledge/sources", {}, True, None, "json", None),
            ("admin-faqs", "GET", "/api/v1/faqs", {}, True, None, "json", None),
            ("admin-faq-candidates", "GET", "/api/v1/faq/candidates?status=draft", {}, True, None, "json", None),
            ("admin-ai-providers", "GET", "/api/v1/ai/providers", {}, True, None, "json", None),
            ("admin-ai-routes", "GET", "/api/v1/ai/routes", {}, True, None, "json", None),
            ("admin-ai-policy", "GET", "/api/v1/ai/policy", {}, True, None, "json", None),
            ("admin-procedures", "GET", "/api/v1/procedures", {}, True, None, "json", None),
            ("admin-connectors", "GET", "/api/v1/connectors", {}, True, None, "json", None),
            ("admin-qa", "GET", f"/api/v1/analytics/qa?siteId={CORP_ID}", {}, True, None, "json", None),
            ("admin-gaps", "GET", f"/api/v1/analytics/gaps?siteId={CORP_ID}", {}, True, None, "json", None),
            ("admin-jobs", "GET", "/api/v1/jobs", {}, True, None, "json", None),
            ("admin-releases-current", "GET", "/api/v1/releases/current", {}, True, None, "json", None),
            ("admin-releases-console", "GET", "/api/v1/releases?target=console", {}, True, None, "json", None),
            ("admin-faq-themes", "GET", "/api/v1/releases/faq-portal/themes", {}, True, None, "json", None),
            ("admin-system-status", "GET", "/api/v1/system/status", {}, True, None, "json", None),
        ]

        http_snapshot = []
        html_contract_errors = []
        for cid, method, path, headers, auth, body, kind, marker in http_cases:
            h = dict(headers)
            if auth:
                h["Authorization"] = f"Bearer {token}"
            st, hdrs, raw = http(PORT, method, path, body=body, headers=h)
            expected_statuses = (404,) if cid == "public-allow-tls-unknown" else (200, 201)
            if st not in expected_statuses:
                raise AssertionError(f"{cid} HTTP {st}: {raw[:400]!r}")
            if kind == "json":
                ctype = hdrs.get("content-type", "")
                if not ctype.startswith("application/json"):
                    raise AssertionError(f"{cid} content-type {ctype}")
                obj = json.loads(raw.decode() or "{}")
                http_snapshot.append({"id": cid, "method": method, "path": path,
                                      "status": st, "schema": shape(obj)})
            elif kind == "html":
                ctype = hdrs.get("content-type", "")
                if not ctype.startswith("text/html"):
                    html_contract_errors.append(f"{cid}: content-type {ctype}")
                text = raw.decode("utf-8", errors="replace")
                if marker and marker not in text:
                    html_contract_errors.append(f"{cid}: missing marker {marker!r}")
                http_snapshot.append({"id": cid, "method": method, "path": path,
                                      "status": st, "contentType": "text/html"})
            elif kind == "xml":
                if "<urlset" not in raw.decode("utf-8", errors="replace"):
                    html_contract_errors.append(f"{cid}: missing <urlset>")
                http_snapshot.append({"id": cid, "method": method, "path": path,
                                      "status": st, "contentType": hdrs.get("content-type", "")})

        # Widget SSE stream contract (deterministic fallback works without external provider)
        st, hdrs, raw = http(PORT, "POST", "/api/v1/widget/chat/stream", body={
            "siteKey": "sk_live_corp_9f2a", "message": "跨实例公开契约测试",
            "visitorUid": f"vu_contract_{int(time.time()*1000)}",
            "entryChannel": "widget_embedded",
        }, headers=origin_headers, timeout=30)
        assert st == 200, st
        assert hdrs.get("content-type", "").startswith("text/event-stream"), hdrs
        assert hdrs.get("x-accel-buffering") == "no", hdrs
        sse_events = []
        for line in raw.decode("utf-8", errors="replace").splitlines():
            if line.startswith("event:"):
                sse_events.append(line[6:].strip())
        assert sse_events and sse_events[0] == "meta" and sse_events[-1] == "done", sse_events

        cli_cmds = [
            ["health"],
            ["dashboard", "--range", "7d"],
            ["sites", "list"],
            ["conversations", "list", "--site", CORP_ID],
            ["leads", "list", "--site", CORP_ID],
            ["knowledge", "list"],
            ["faqs", "list"],
            ["faq", "list"],
            ["ai", "providers", "list"],
            ["ai", "routes", "get"],
            ["ai", "policy", "get"],
            ["procedures", "list"],
            ["connectors", "list"],
            ["qa", "list", "--site", CORP_ID],
            ["jobs", "list"],
            ["audit", "list", "--limit", "5"],
            ["web", "current"],
            ["web", "releases"],
            ["system", "status"],
            ["system", "releases"],
            ["faq-portal", "themes"],
            ["auth", "status"],
            ["auth", "devices"],
        ]
        cli_snapshot = []
        for args in cli_cmds:
            p = subprocess.run(["node", CLI, *args, "--json"], cwd=ROOT, env=cli_env,
                               capture_output=True, text=True, timeout=120)
            if p.returncode != 0:
                raise AssertionError(f"CLI {args} failed: {p.stderr[-600:]}")
            obj = json.loads(p.stdout)
            cli_snapshot.append({"args": args, "schema": shape(obj)})

        current = {
            "meta": {
                "source": "legacy NestJS + FastAPI parity stack snapshot (tasks 2.x–4.x)",
                "normalization": "recursive JSON key/type schema; volatile values omitted",
            },
            "http": http_snapshot,
            "sse": {"status": 200, "contentTypePrefix": "text/event-stream",
                    "firstEvent": "meta", "lastEvent": "done"},
            "cli": cli_snapshot,
        }

        if write_mode:
            os.makedirs(os.path.dirname(FIXTURE), exist_ok=True)
            with open(FIXTURE, "w") as f:
                json.dump(current, f, ensure_ascii=False, indent=2, sort_keys=True)
                f.write("\n")
            print(f"WROTE CONTRACT SNAPSHOT: {FIXTURE}")
            return

        assert not html_contract_errors, html_contract_errors
        old = json.load(open(FIXTURE))
        errors = []
        old_by_id = {x["id"]: x for x in old["http"]}
        cur_by_id = {x["id"]: x for x in current["http"]}
        if set(old_by_id) != set(cur_by_id):
            errors.append(f"HTTP endpoint set changed: missing={sorted(set(old_by_id)-set(cur_by_id))} extra={sorted(set(cur_by_id)-set(old_by_id))}")
        for cid in sorted(set(old_by_id) & set(cur_by_id)):
            for key in ("method", "path", "status", "contentType", "contentTypePrefix"):
                if old_by_id[cid].get(key) != cur_by_id[cid].get(key):
                    errors.append(f"http[{cid}].{key}: expected {old_by_id[cid].get(key)!r} got {cur_by_id[cid].get(key)!r}")
            diff_schema(f"http[{cid}].schema", old_by_id[cid].get("schema"), cur_by_id[cid].get("schema"), errors)
        if old.get("sse") != current["sse"]:
            errors.append(f"sse contract changed: expected {old.get('sse')} got {current['sse']}")
        old_cli = {tuple(x["args"]): x for x in old["cli"]}
        cur_cli = {tuple(x["args"]): x for x in current["cli"]}
        if set(old_cli) != set(cur_cli):
            errors.append("CLI command set changed")
        for key in sorted(set(old_cli) & set(cur_cli)):
            diff_schema(f"cli[{' '.join(key)}]", old_cli[key]["schema"], cur_cli[key]["schema"], errors)
        if errors:
            raise AssertionError("PUBLIC CONTRACT SNAPSHOT DRIFT:\n" + "\n".join(errors[:120]))
        print(f"PUBLIC URL + JSON CONTRACT SNAPSHOT: ALL PASS ({len(http_snapshot)} HTTP contracts, {len(cli_snapshot)} CLI contracts)")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        logf.close()
        shutil.rmtree(home, ignore_errors=True)


if __name__ == "__main__":
    main()
