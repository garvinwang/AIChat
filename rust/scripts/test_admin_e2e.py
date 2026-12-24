#!/usr/bin/env python3
"""E2E + Node HTTP parity test for task 4.2 (admin console controllers).
Starts the legacy NestJS dist server (with a temporary Python ai-engine container pointing at
the Node DB) and the Rust server against cloned DBs / separate Redis DBs, then exercises
admin endpoints and compares normalized status/body/headers.
"""
import hashlib
import base64
import hmac
import http.client
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.parse
import urllib.request
import zipfile
from datetime import datetime, timezone

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_admin_rust"
NODE_DB = "omnidesk_admin_node"
NODE_PORT = 3121
RUST_PORT = 3122
NODE_REDIS = "13"
RUST_REDIS = "12"
TENANT = "11111111-1111-4111-8111-111111111111"
ADMIN_PW = "AdminPassw0rd!2026"
CORP_ID = "22222222-2222-4222-8222-222222222201"
SHOP_ID = "22222222-2222-4222-8222-222222222204"
DOCS_ID = "22222222-2222-4222-8222-222222222203"
RELEASES_ROOT = "/tmp/omnidesk-admin-test-releases"
STORAGE_ROOT = "/tmp/omnidesk-admin-test-storage"
AI_PORT = 18100

ISO_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$")
ISO_ANY_RE = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z")
JS_DATE_RE = re.compile(r"^[A-Z][a-z]{2} [A-Z][a-z]{2} \d{2} \d{4} \d{2}:\d{2}:\d{2} GMT[+-]\d{4} \(.*\)$")
OMD_RE = re.compile(r"OMD-[A-Z2-9]{6}")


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
DB_PASS = urllib.parse.urlparse(VALS["DATABASE_URL"]).password or ""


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


def sign_jwt(sub, username, role, name, tenant=TENANT, ttl=3600):
    now = int(time.time())
    header = b64url(b'{"alg":"HS256","typ":"JWT"}')
    payload = b64url(json.dumps({
        "sub": sub, "username": username, "name": name, "role": role,
        "tenantId": tenant, "iat": now, "exp": now + ttl,
    }, ensure_ascii=False, separators=(",", ":")).encode())
    sig = hmac.new(VALS["JWT_SECRET"].encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest()
    return f"{header}.{payload}.{b64url(sig)}"


def env_for(which):
    env = os.environ.copy()
    env.update(VALS)
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    redis_base = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + (RUST_DB if which == "rust" else NODE_DB)
    env["REDIS_URL"] = redis_base + "/" + (RUST_REDIS if which == "rust" else NODE_REDIS)
    env["PUBLIC_API_URL"] = "https://api.example.test"
    env["PUBLIC_WEB_URL"] = "https://console.example.test"
    env["STORAGE_DIR"] = f"{STORAGE_ROOT}/{which}"
    env["RELEASES_DIR"] = f"{RELEASES_ROOT}/{which}"
    env["SEED_DEMO_DATA"] = "false"
    env["SWAGGER_ENABLED"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env["AI_ENGINE_URL"] = f"http://127.0.0.1:{AI_PORT}"
    env.pop("AUTH_DEV_BYPASS", None)
    return env


class Client:
    def __init__(self, name, port, token=None):
        self.name = name
        self.port = port
        self.token = token
        self.placeholders = {}  # actual value -> placeholder
        self.counter = 0

    def reg(self, value, label="<id>"):
        if value is None:
            return
        if isinstance(value, (dict, list)):
            return
        self.placeholders[str(value)] = label

    def reg_many(self, values, label):
        for v in values:
            self.reg(v, label)

    def req(self, method, path, body=None, headers=None, raw=None, form=None):
        h = {}
        if self.token:
            h["authorization"] = f"Bearer {self.token}"
        data = None
        if raw is not None:
            data = raw
        elif form is not None:
            boundary = "----omnideskTestBoundary7MA4YWxkTrZu0gW"
            parts = []
            for k, v in form.items():
                if isinstance(v, tuple):
                    filename, content, ctype = v
                    parts.append(
                        f"--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"; filename=\"{filename}\"\r\n"
                        f"Content-Type: {ctype}\r\n\r\n".encode() + content + b"\r\n"
                    )
                else:
                    parts.append(
                        f"--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n".encode()
                    )
            parts.append(f"--{boundary}--\r\n".encode())
            data = b"".join(parts)
            h["content-type"] = f"multipart/form-data; boundary={boundary}"
        elif body is not None:
            data = json.dumps(body, ensure_ascii=False).encode()
            h.setdefault("content-type", "application/json")
        for k, v in (headers or {}).items():
            h[k.lower()] = v
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        conn.request(method, path, body=data, headers=h)
        resp = conn.getresponse()
        b = resp.read()
        hdrs = {k.lower(): v for k, v in resp.getheaders()}
        multi = {}
        for k, v in resp.getheaders():
            multi.setdefault(k.lower(), []).append(v)
        conn.close()
        parsed = None
        ctype = hdrs.get("content-type", "")
        if "json" in ctype and b:
            try:
                parsed = json.loads(b.decode())
            except Exception:
                parsed = b.decode(errors="replace")
        elif b and ("text/" in ctype or "csv" in ctype or "xml" in ctype or ctype == ""):
            try:
                parsed = b.decode()
            except Exception:
                parsed = b
        else:
            parsed = b
        return {"status": resp.status, "body": parsed, "raw": b, "headers": hdrs, "multi": multi}


def collect_fixed_uuids(db):
    cols = psql(
        "SELECT table_name||'.'||column_name FROM information_schema.columns "
        "WHERE table_schema='public' AND data_type='uuid'", db
    ).splitlines()
    found = set()
    for item in cols:
        table, col = item.split(".", 1)
        rows = psql(f'SELECT DISTINCT "{col}"::text FROM "{table}" WHERE "{col}" IS NOT NULL', db).splitlines()
        for r in rows:
            if r:
                found.add(r.lower())
    return found


class Ctx:
    def __init__(self):
        self.node = Client("node", NODE_PORT)
        self.rust = Client("rust", RUST_PORT)
        self.n_actions = 0
        self.fixed_uuids = collect_fixed_uuids(NODE_DB)

    def redact(self, v, client):
        if isinstance(v, str):
            if ISO_RE.match(v) or JS_DATE_RE.match(v):
                return "<ts>"
            # replace exact dynamic values (longest first)
            for actual, ph in sorted(client.placeholders.items(), key=lambda x: -len(x[0])):
                if actual and actual in v:
                    v = v.replace(actual, ph)
            v = OMD_RE.sub("<code>", v)
            v = ISO_ANY_RE.sub("<ts>", v)
            def repl_uuid(m):
                u = m.group(0).lower()
                if u in client.placeholders:
                    return client.placeholders[u]
                if u in self.fixed_uuids:
                    return u
                return "<dynuuid>"
            return re.sub(r"(?<![0-9a-f])[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?![0-9a-f])",
                          repl_uuid, v, flags=re.I)
        if isinstance(v, list):
            return [self.redact(x, client) for x in v]
        if isinstance(v, dict):
            return {k: self.redact(x, client) for k, x in v.items()}
        return v

    def compare(self, label, rn, rr, normalize=None, headers=False, status=True):
        self.n_actions += 1
        if status:
            assert rn["status"] == rr["status"], f"{label}: status node={rn['status']} rust={rr['status']} node_body={rn['body']} rust_body={rr['body']}"
        if not isinstance(rn["body"], bytes):
            bn = normalize(rn["body"], "node") if normalize else self.redact(rn["body"], self.node)
            br = normalize(rr["body"], "rust") if normalize else self.redact(rr["body"], self.rust)
            if bn != br:
                print(f"MISMATCH {label}:")
                print(" node:", json.dumps(bn, ensure_ascii=False)[:3000])
                print(" rust:", json.dumps(br, ensure_ascii=False)[:3000])
                raise AssertionError(f"body mismatch: {label}")
        if headers:
            hn = rn["headers"]
            hr = rr["headers"]
            for k in ("content-type", "content-disposition", "x-source-file-count"):
                vn = re.sub(r"[0-9a-f]{40,64}", "<hash>", str(hn.get(k, "")))
                vr = re.sub(r"[0-9a-f]{40,64}", "<hash>", str(hr.get(k, "")))
                assert vn == vr, f"{label}: header {k} node={vn} rust={vr}"
        return rn["body"], rr["body"]

    def both(self, label, method, path, body=None, headers=None, raw=None, form=None,
             normalize=None, headers_check=False, status=True):
        rn = self.node.req(method, path, body=body, headers=headers, raw=raw, form=form)
        rr = self.rust.req(method, path, body=body, headers=headers, raw=raw, form=form)
        self.compare(label, rn, rr, normalize=normalize, headers=headers_check, status=status)
        return rn, rr

    def both_paths(self, label, method, path_node, path_rust, body=None, headers=None, raw=None,
                   form=None, normalize=None, headers_check=False, status=True):
        rn = self.node.req(method, path_node, body=body, headers=headers, raw=raw, form=form)
        rr = self.rust.req(method, path_rust, body=body, headers=headers, raw=raw, form=form)
        self.compare(label, rn, rr, normalize=normalize, headers=headers_check, status=status)
        return rn, rr


def setup_dbs():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(
            ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
             "-c", f"DROP DATABASE IF EXISTS {db};",
             "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
            check=True, capture_output=True,
        )
    for db in (RUST_DB, NODE_DB):
        psql(f"UPDATE admin_users SET password_hash={sql_str(scrypt_hash(ADMIN_PW, 'aa' * 16))} "
             f"WHERE username='admin'", db)
        # fixed extra users for scope tests
        extra = [
            ("55555555-5555-4555-8555-555555555501", "opsuser", "运营员", "ops", "active"),
            ("55555555-5555-4555-8555-555555555502", "agentuser", "普通用户", "agent", "active"),
            ("55555555-5555-4555-8555-555555555503", "disabled1", "停用用户", "ops", "disabled"),
        ]
        for uid, uname, name, role, status in extra:
            psql(
                "INSERT INTO admin_users (id, tenant_id, username, name, password_hash, role, status) "
                f"VALUES ('{uid}', '{TENANT}', {sql_str(uname)}, {sql_str(name)}, "
                f"{sql_str(scrypt_hash('Passw0rd!2026', 'bb' * 16))}, '{role}', '{status}') "
                "ON CONFLICT (id) DO UPDATE SET username=EXCLUDED.username",
                db,
            )
        psql("DELETE FROM audit_logs; DELETE FROM async_jobs; DELETE FROM leads; DELETE FROM lead_activities;", db)
    for rdb in (NODE_REDIS, RUST_REDIS):
        redis_cli(["FLUSHDB"], rdb)
    for d in ("node", "rust"):
        shutil.rmtree(f"{STORAGE_ROOT}/{d}", ignore_errors=True)
        shutil.rmtree(f"{RELEASES_ROOT}/{d}", ignore_errors=True)
        os.makedirs(f"{STORAGE_ROOT}/{d}", exist_ok=True)
        os.makedirs(f"{RELEASES_ROOT}/{d}/system", exist_ok=True)


def start_ai_container():
    subprocess.run(["docker", "rm", "-f", "omnidesk-ai-admin-test"], capture_output=True)
    cmd = [
        "docker", "run", "-d", "--name", "omnidesk-ai-admin-test",
        "--network", "omnidesk-net", "-p", f"127.0.0.1:{AI_PORT}:8100",
        "-e", f"DATABASE_URL=postgresql://omnidesk:{DB_PASS}@omnidesk-postgres:5432/{NODE_DB}",
        "-e", f"APP_MASTER_KEY={VALS['APP_MASTER_KEY']}",
        "-e", f"JWT_SECRET={VALS['JWT_SECRET']}",
        "-e", f"INTERNAL_API_TOKEN={VALS['INTERNAL_API_TOKEN']}",
        "-e", "NODE_ENV=production",
        "-e", "ALLOW_PRIVATE_AI_ENDPOINTS=true",
        "-e", "OMNIDESK_SUPERVISED=false",
        "omnidesk-ai-engine",
    ]
    subprocess.run(cmd, check=True, capture_output=True)
    for _ in range(60):
        try:
            if urllib.request.urlopen(f"http://127.0.0.1:{AI_PORT}/health", timeout=1).status == 200:
                return
        except Exception:
            time.sleep(0.25)
    raise RuntimeError("temp ai-engine not ready")


def make_tar_gz(files):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for name, content in files.items():
            data = content.encode() if isinstance(content, str) else content
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mtime = 1700000000
            info.mode = 0o644
            tf.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def read_only_suite(ctx):
    corp = CORP_ID
    # find seeded ids on both DBs (identical clones)
    conv_id = psql("SELECT id FROM conversations WHERE site_id='" + corp + "' ORDER BY created_at LIMIT 1", NODE_DB)
    src_id = psql("SELECT id FROM knowledge_sources ORDER BY created_at LIMIT 1", NODE_DB)
    prompt_id = psql("SELECT id FROM agent_prompts ORDER BY created_at LIMIT 1", NODE_DB)
    faq_id = psql("SELECT id FROM faq_documents ORDER BY created_at LIMIT 1", NODE_DB)
    proc_id = psql("SELECT id FROM procedures ORDER BY created_at LIMIT 1", NODE_DB)
    conn_id = psql("SELECT id FROM connectors ORDER BY created_at LIMIT 1", NODE_DB)
    print("=== Admin read-only parity suite ===")
    cases = [
        ("audit", "GET", "/api/v1/audit"),
        ("audit-filter", "GET", "/api/v1/audit?category=login&limit=10"),
        ("jobs", "GET", "/api/v1/jobs"),
        ("analytics-qa", "GET", "/api/v1/analytics/qa?limit=5"),
        ("analytics-qa-site", "GET", f"/api/v1/analytics/qa?limit=5&siteId={corp}"),
        ("analytics-gaps", "GET", "/api/v1/analytics/gaps"),
        ("keywords", "GET", "/api/v1/keywords"),
        ("keywords-site", "GET", f"/api/v1/keywords?siteId={corp}"),
        ("users", "GET", "/api/v1/users"),
        ("dashboard", "GET", "/api/v1/dashboard/overview"),
        ("dashboard-30d", "GET", "/api/v1/dashboard/overview?range=30d"),
        ("dashboard-site", "GET", f"/api/v1/dashboard/overview?range=7d&siteId={corp}"),
        ("sites-platform-chat", "GET", "/api/v1/sites/platform-chat-settings"),
        ("sites-list", "GET", "/api/v1/sites"),
        ("sites-diagnostics", "GET", f"/api/v1/sites/{corp}/diagnostics"),
        ("sites-faq-config", "GET", f"/api/v1/sites/{corp}/faq-config"),
        ("sites-faq-domains", "GET", f"/api/v1/sites/{corp}/faq-domains"),
        ("sites-chat-domains", "GET", f"/api/v1/sites/{corp}/chat-domains"),
        ("ai-policy", "GET", "/api/v1/ai/policy"),
        ("procedures", "GET", "/api/v1/procedures"),
        ("connectors", "GET", "/api/v1/connectors"),
        ("ai-providers", "GET", "/api/v1/ai/providers"),
        ("ai-routes", "GET", "/api/v1/ai/routes"),
        ("ai-routes-site", "GET", f"/api/v1/ai/routes?siteId={corp}"),
        ("ai-usage", "GET", "/api/v1/ai/usage?range=30d"),
        ("conversations", "GET", "/api/v1/conversations"),
        ("conversations-site", "GET", f"/api/v1/conversations?siteId={corp}"),
        ("conversation-detail", "GET", f"/api/v1/conversations/{conv_id}"),
        ("leads", "GET", "/api/v1/leads"),
        ("leads-export", "GET", "/api/v1/leads/export"),
        ("knowledge-embedding-config", "GET", "/api/v1/knowledge/embedding-config"),
        ("knowledge-sources", "GET", "/api/v1/knowledge/sources"),
        ("knowledge-source-detail", "GET", f"/api/v1/knowledge/sources/{src_id}"),
        ("prompts-meta", "GET", "/api/v1/prompts/meta"),
        ("prompts", "GET", "/api/v1/prompts"),
        ("prompt-detail", "GET", f"/api/v1/prompts/{prompt_id}"),
        ("releases-current", "GET", "/api/v1/releases/current"),
        ("releases-themes", "GET", "/api/v1/releases/faq-portal/themes"),
        ("releases-list", "GET", "/api/v1/releases"),
        ("system-status", "GET", "/api/v1/system/status"),
        ("cli-skill-meta", "GET", "/api/v1/cli/skill-meta"),
    ]
    # admin_faq routes (if implemented)
    if b"/api/v1/faqs" in open(os.path.join(ROOT, "rust/crates/omnidesk-server/src/admin_faq.rs"), "rb").read():
        cases += [
            ("faqs", "GET", "/api/v1/faqs"),
            ("faqs-settings", "GET", "/api/v1/faqs/settings"),
            ("faqs-preview-data", "GET", "/api/v1/faqs/portal-preview-data"),
            ("faqs-reviews", "GET", "/api/v1/faqs/reviews/pending"),
            ("faqs-jobs", "GET", "/api/v1/faqs/jobs"),
            ("faq-detail", "GET", f"/api/v1/faqs/{faq_id}"),
            ("faq-candidates", "GET", "/api/v1/faq/candidates"),
        ]
    for label, method, path in cases:
        try:
            norm = None
            if label == "system-status":
                def norm(v, who):
                    v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
                    if isinstance(v, dict):
                        if "pid" in v:
                            v["pid"] = "<pid>"
                        if "uptimeSec" in v:
                            v["uptimeSec"] = "<uptime>"
                    return v
            ctx.both(label, method, path, normalize=norm)
            print(f"  OK {label}")
        except Exception as e:
            print(f"  FAIL {label}: {e}")
            raise
    # raw binary/zip endpoints: check status + key headers
    for label, path in [("cli-skill-package", "/api/v1/cli/skill-package"),
                        ("releases-export", "/api/v1/releases/export?target=console"),
                        ("releases-faq-export", "/api/v1/releases/faq-portal/export")]:
        try:
            rn = ctx.node.req("GET", path)
            rr = ctx.rust.req("GET", path)
            assert rn["status"] == rr["status"], (label, rn["status"], rr["status"])
            assert ("zip" in rn["headers"].get("content-type", "")) == ("zip" in rr["headers"].get("content-type", ""))
            print(f"  OK {label} status={rn['status']} bytes={len(rn['raw'])}/{len(rr['raw'])}")
        except Exception as e:
            print(f"  FAIL {label}: {e}")
            raise




def conversations_leads_suite(ctx):
    print("=== Conversations/leads mutation parity ===")
    conv_id = psql("SELECT id FROM conversations WHERE site_id='" + CORP_ID + "' ORDER BY created_at LIMIT 1", NODE_DB)
    ctx.both("conv-message", "POST", f"/api/v1/conversations/{conv_id}/messages", body={
        "content": "您好，我来协助您处理这个问题", "internalNote": False, "agentName": "测试坐席",
    })
    ctx.both("conv-note", "POST", f"/api/v1/conversations/{conv_id}/messages", body={
        "content": "内部备注：客户为重点意向", "internalNote": True, "agentName": "测试坐席",
    })
    ctx.both("conv-message-invalid", "POST", f"/api/v1/conversations/{conv_id}/messages", body={"content": ""})
    ctx.both("conv-unknown-message", "POST", "/api/v1/conversations/00000000-0000-0000-0000-000000000099/messages",
             body={"content": "hi"})
    ctx.both("conv-takeover", "POST", f"/api/v1/conversations/{conv_id}/takeover", body={"agentName": "测试坐席"})
    ctx.both("conv-detail-after-takeover", "GET", f"/api/v1/conversations/{conv_id}")
    ctx.both("conv-handback", "POST", f"/api/v1/conversations/{conv_id}/handback", body={})
    ctx.both("conv-analyze", "POST", f"/api/v1/conversations/{conv_id}/analyze",
             normalize=lambda v, who: ctx.redact(v, ctx.node if who == "node" else ctx.rust))
    ctx.both("conv-copilot", "POST", f"/api/v1/conversations/{conv_id}/copilot")
    ctx.both("conv-resolve", "POST", f"/api/v1/conversations/{conv_id}/resolve", body={})
    # wait for background auto-analysis + FAQ evolution to settle on both stacks
    for _ in range(100):
        fn = int(psql("SELECT COUNT(*) FROM faq_documents", NODE_DB))
        fr = int(psql("SELECT COUNT(*) FROM faq_documents", RUST_DB))
        kn = int(psql("SELECT COUNT(*) FROM knowledge_sources", NODE_DB))
        kr = int(psql("SELECT COUNT(*) FROM knowledge_sources", RUST_DB))
        if fn >= 4 and fr >= 4 and kn >= 6 and kr >= 6:
            break
        time.sleep(0.2)
    print("  background FAQ evolution counts node/rust:",
          psql("SELECT COUNT(*) FROM faq_documents", NODE_DB), psql("SELECT COUNT(*) FROM faq_documents", RUST_DB),
          psql("SELECT COUNT(*) FROM knowledge_sources", NODE_DB), psql("SELECT COUNT(*) FROM knowledge_sources", RUST_DB))
    ctx.both("conv-unknown-takeover", "POST", "/api/v1/conversations/00000000-0000-0000-0000-000000000099/takeover", body={})

    # ---- leads ----
    ctx.both("lead-parse-preview", "POST", "/api/v1/leads/parse-preview", body={
        "siteId": CORP_ID, "rawText": "您好，我是张三，公司 ABC，手机 138-0013-8000，想了解私有化部署报价",
    })
    rn, rr = ctx.both("lead-create", "POST", "/api/v1/leads", body={
        "siteId": CORP_ID, "phone": "13812345678", "name": "张三", "company": "ABC 公司",
        "intentSummary": "想了解私有化部署报价", "notes": "首次沟通", "captureChannel": "manual",
        "useAiClean": True,
    })
    lead_n = rn["body"]["item"]["id"]
    lead_r = rr["body"]["item"]["id"]
    ctx.node.reg(lead_n, "<lead>")
    ctx.rust.reg(lead_r, "<lead>")
    ctx.both("lead-create-invalid", "POST", "/api/v1/leads", body={"siteId": "bad", "phone": "1"})
    ctx.both("lead-list-after", "GET", "/api/v1/leads")
    ctx.both_paths("lead-detail", "GET", f"/api/v1/leads/{lead_n}", f"/api/v1/leads/{lead_r}")
    ctx.both_paths("lead-update", "PATCH", f"/api/v1/leads/{lead_n}", f"/api/v1/leads/{lead_r}", body={
        "status": "qualified", "notes": "已电话沟通", "intentLevel": "A", "leadScore": 88,
        "tags": ["高意向", "私有化"], "ownerName": "陈默", "cleanStatus": "needs_review",
    })
    ctx.both_paths("lead-clean", "POST", f"/api/v1/leads/{lead_n}/clean", f"/api/v1/leads/{lead_r}/clean", body={})
    ctx.both("lead-batch-clean", "POST", "/api/v1/leads/batch-clean", body={
        "siteId": CORP_ID, "onlyPending": True,
    })
    rn, rr = ctx.both("lead-ingest-public", "POST", "/api/v1/leads/ingest", body={
        "siteKey": "sk_live_corp_9f2a", "phone": "13900139000", "name": "李四",
        "rawText": "网页表单留言：想预约演示", "syncClean": True,
    }, headers={"X-Forwarded-For": "10.11.0.1"})
    ingest_n = rn["body"]["item"]["id"] if isinstance(rn["body"], dict) and rn["body"].get("item") else None
    ingest_r = rr["body"]["item"]["id"] if isinstance(rr["body"], dict) and rr["body"].get("item") else None
    if ingest_n:
        ctx.node.reg(ingest_n, "<ingestLead>")
        ctx.rust.reg(ingest_r, "<ingestLead>")
    ctx.both("lead-ingest-invalid", "POST", "/api/v1/leads/ingest", body={"siteKey": ""})
    ctx.both("lead-list-after-ingest", "GET", "/api/v1/leads")

    def norm_csv(v, who):
        if isinstance(v, bytes):
            v = v.decode(errors="replace")
        v = ISO_ANY_RE.sub("<ts>", v)
        v = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", v)
        # node Date.toString() formats in CSV may differ timezone representation
        v = re.sub(r"\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}", "<date>", v)
        return v
    rn = ctx.node.req("GET", "/api/v1/leads/export")
    rr = ctx.rust.req("GET", "/api/v1/leads/export")
    ctx.compare("lead-export", rn, rr, normalize=norm_csv, headers=True)
    if lead_n:
        ctx.both_paths("lead-delete", "DELETE", f"/api/v1/leads/{lead_n}", f"/api/v1/leads/{lead_r}")
        ctx.both_paths("lead-delete-again", "DELETE", f"/api/v1/leads/{lead_n}", f"/api/v1/leads/{lead_r}")
    ctx.both("lead-unknown-detail", "GET", "/api/v1/leads/00000000-0000-0000-0000-000000000099")


def prompts_knowledge_suite(ctx):
    print("=== Prompts/knowledge mutation parity ===")
    rn, rr = ctx.both("prompt-create", "POST", "/api/v1/prompts", body={
        "name": "测试提示词", "slug": "ui-test-prompt", "category": "custom", "description": "desc",
        "siteIds": [], "isDefault": False, "enabled": True,
        "rolePrompt": "你是测试顾问。", "knowledgePrompt": "依据知识库回答。",
        "leadGuidePrompt": "适度引导留电。", "guardrailPrompt": "不承诺未实现能力。",
        "outputStylePrompt": "简洁中文。",
        "variables": {"phoneGuideEnabled": True, "phoneGuideLevel": "balanced",
                      "leadTriggerTiming": "intent_or_turn2", "maxReplyChars": 300},
        "changeNote": "初始版本",
    })
    pid_n = rn["body"]["item"]["id"]
    pid_r = rr["body"]["item"]["id"]
    ctx.node.reg(pid_n, "<prompt>")
    ctx.rust.reg(pid_r, "<prompt>")
    ctx.both("prompt-create-invalid", "POST", "/api/v1/prompts", body={"name": ""})
    ctx.both_paths("prompt-update", "PATCH", f"/api/v1/prompts/{pid_n}", f"/api/v1/prompts/{pid_r}", body={
        "rolePrompt": "你是升级版测试顾问。", "name": "测试提示词改", "changeNote": "换角色",
    })
    rn, rr = ctx.both_paths("prompt-detail-after-update", "GET", f"/api/v1/prompts/{pid_n}",
                            f"/api/v1/prompts/{pid_r}")
    revs_n = rn["body"].get("revisions") or []
    revs_r = rr["body"].get("revisions") or []
    # register revision ids by index placeholder
    for i, (r_n, r_r) in enumerate(zip(revs_n, revs_r)):
        ctx.node.reg(r_n.get("id"), f"<rev{i}>")
        ctx.rust.reg(r_r.get("id"), f"<rev{i}>")
    def norm_dup(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict) and isinstance(v.get("item"), dict):
            v["item"]["slug"] = "<slug>"
        return v
    rn, rr = ctx.both_paths("prompt-duplicate", "POST", f"/api/v1/prompts/{pid_n}/duplicate",
                            f"/api/v1/prompts/{pid_r}/duplicate", body={}, normalize=norm_dup)
    dup_n = rn["body"]["item"]["id"]
    dup_r = rr["body"]["item"]["id"]
    ctx.node.reg(dup_n, "<dupPrompt>")
    ctx.rust.reg(dup_r, "<dupPrompt>")
    ctx.both_paths("prompt-bind-sites", "POST", f"/api/v1/prompts/{pid_n}/bind-sites",
                   f"/api/v1/prompts/{pid_r}/bind-sites", body={"siteIds": [CORP_ID]})
    if revs_n:
        rid_n = revs_n[-1]["id"]
        rid_r = revs_r[-1]["id"]
        rn = ctx.node.req("POST", f"/api/v1/prompts/{pid_n}/rollback", body={"revisionId": rid_n})
        rr = ctx.rust.req("POST", f"/api/v1/prompts/{pid_r}/rollback", body={"revisionId": rid_r})
        ctx.compare("prompt-rollback", rn, rr)
    ctx.both_paths("prompt-bind-none", "POST", f"/api/v1/prompts/{pid_n}/bind-sites",
                   f"/api/v1/prompts/{pid_r}/bind-sites", body={"siteIds": []})
    def norm_preview(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict):
            v.pop("latencyMs", None)
        return v
    ctx.both("prompt-preview", "POST", "/api/v1/prompts/preview-and-test", body={
        "siteId": CORP_ID, "message": "请介绍一下私有化部署", "chatMode": "hybrid",
        "leadCaptured": False, "turnCount": 1, "dryRunOnly": True, "history": [],
        "draft": {"name": "草稿提示词", "category": "custom", "rolePrompt": "草稿角色"},
    }, normalize=norm_preview)
    ctx.both("prompt-preview-invalid", "POST", "/api/v1/prompts/preview-and-test", body={"message": ""})
    ctx.both_paths("prompt-delete-dup", "DELETE", f"/api/v1/prompts/{dup_n}", f"/api/v1/prompts/{dup_r}")
    ctx.both_paths("prompt-delete", "DELETE", f"/api/v1/prompts/{pid_n}", f"/api/v1/prompts/{pid_r}")

    # ---- knowledge ----
    ctx.both("knowledge-embedding-config-invalid", "POST", "/api/v1/knowledge/embedding-config", body={
        "mode": "existing_provider", "providerId": "99999999-9999-4999-8999-999999999999",
        "model": "small-embed", "verify": False,
    })
    ctx.both("knowledge-parse-file", "POST", path="/api/v1/knowledge/parse-file", form={
        "file": ("guide.md", "# 标题\n\n第一段内容。\n\n第二段内容。".encode(), "text/markdown"),
    })
    ctx.both("knowledge-chunk-preview-program", "POST", "/api/v1/knowledge/chunk-preview", body={
        "text": "# 章节一\n\n内容一。\n\n## 小节\n\n内容二。",
        "chunkMode": "program", "chunkConfig": {"strategy": "heading_paragraph", "maxLen": 500, "overlap": 50},
    })
    ctx.both("knowledge-chunk-preview-none", "POST", "/api/v1/knowledge/chunk-preview", body={
        "text": "整篇内容不切片", "chunkMode": "none",
    })
    ctx.both("knowledge-chunk-preview-model", "POST", "/api/v1/knowledge/chunk-preview", body={
        "text": "模型切片测试", "chunkMode": "model",
    })
    rn, rr = ctx.both("knowledge-create", "POST", "/api/v1/knowledge/sources", body={
        "title": "测试知识源", "type": "file", "sourceUrl": "https://docs.example.test/kb-1",
        "siteIds": [CORP_ID], "audience": "public",
        "content": "# 测试文档\n\n这是第一段内容，介绍产品能力。\n\n这是第二段内容，介绍部署方式。",
        "chunkMode": "program", "chunkConfig": {"strategy": "heading_paragraph", "maxLen": 500, "overlap": 50},
    })
    src_n = rn["body"]["item"]["id"]
    src_r = rr["body"]["item"]["id"]
    ctx.node.reg(src_n, "<source>")
    ctx.rust.reg(src_r, "<source>")
    ctx.both_paths("knowledge-detail", "GET", f"/api/v1/knowledge/sources/{src_n}",
                   f"/api/v1/knowledge/sources/{src_r}")
    ctx.both_paths("knowledge-update", "PUT", f"/api/v1/knowledge/sources/{src_n}",
                   f"/api/v1/knowledge/sources/{src_r}", body={
                       "title": "测试知识源改", "type": "file", "sourceUrl": "https://docs.example.test/kb-1",
                       "siteIds": [CORP_ID], "audience": "authenticated",
                       "content": "# 更新文档\n\n更新后的第一段内容。\n\n更新后的第二段内容。",
                       "chunkMode": "program", "chunkConfig": {"strategy": "heading_paragraph", "maxLen": 500, "overlap": 50},
                   })
    ctx.both_paths("knowledge-scope", "PATCH", f"/api/v1/knowledge/sources/{src_n}/scope",
                   f"/api/v1/knowledge/sources/{src_r}/scope", body={"siteIds": [CORP_ID, SHOP_ID]})
    ctx.both_paths("knowledge-sync", "POST", f"/api/v1/knowledge/sources/{src_n}/sync",
                   f"/api/v1/knowledge/sources/{src_r}/sync", body={})
    rn = ctx.node.req("POST", "/api/v1/knowledge/sources/upload", form={
        "title": "上传知识源", "audience": "public", "siteIds": json.dumps([CORP_ID]),
        "chunkMode": "program", "chunkConfig": "{}",
        "file": ("upload.md", "# 上传文档\n\n上传内容第一段。\n\n上传内容第二段。".encode(), "text/markdown"),
    })
    rr = ctx.rust.req("POST", "/api/v1/knowledge/sources/upload", form={
        "title": "上传知识源", "audience": "public", "siteIds": json.dumps([CORP_ID]),
        "chunkMode": "program", "chunkConfig": "{}",
        "file": ("upload.md", "# 上传文档\n\n上传内容第一段。\n\n上传内容第二段。".encode(), "text/markdown"),
    })
    def norm_upload(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict) and isinstance(v.get("item"), dict):
            v["item"]["sourceUrl"] = "<storedUrl>"
            v["item"]["source_url"] = "<storedUrl>"
        return v
    ctx.compare("knowledge-upload", rn, rr, normalize=norm_upload)
    up_n = rn["body"]["item"]["id"]
    up_r = rr["body"]["item"]["id"]
    ctx.node.reg(up_n, "<uploadSource>")
    ctx.rust.reg(up_r, "<uploadSource>")
    # reindex job response (asynchronous); normalize job id/timestamps
    rn = ctx.node.req("POST", "/api/v1/knowledge/reindex", body={"sourceId": up_n})
    rr = ctx.rust.req("POST", "/api/v1/knowledge/reindex", body={"sourceId": up_r})
    def norm_job(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict) and isinstance(v.get("job"), dict):
            v["job"]["id"] = "<jobId>"
        return v
    ctx.compare("knowledge-reindex", rn, rr, normalize=norm_job)
    job_n = rn["body"]["job"]["id"]
    job_r = rr["body"]["job"]["id"]
    # wait for both jobs terminal
    for _ in range(60):
        sn = psql(f"SELECT status FROM async_jobs WHERE id='{job_n}'", NODE_DB)
        sr = psql(f"SELECT status FROM async_jobs WHERE id='{job_r}'", RUST_DB)
        if sn in ("succeeded", "failed") and sr in ("succeeded", "failed"):
            break
        time.sleep(0.2)
    jn = ctx.node.req("GET", f"/api/v1/jobs/{job_n}")
    jr = ctx.rust.req("GET", f"/api/v1/jobs/{job_r}")
    ctx.compare("knowledge-reindex-job-detail", jn, jr, normalize=norm_job)
    ctx.both_paths("knowledge-delete", "DELETE", f"/api/v1/knowledge/sources/{src_n}",
                   f"/api/v1/knowledge/sources/{src_r}")
    rn = ctx.node.req("POST", "/api/v1/knowledge/sources/batch-delete", body={"ids": [up_n]})
    rr = ctx.rust.req("POST", "/api/v1/knowledge/sources/batch-delete", body={"ids": [up_r]})
    ctx.compare("knowledge-batch-delete", rn, rr)
    ctx.both("knowledge-batch-delete-empty", "POST", "/api/v1/knowledge/sources/batch-delete", body={"ids": []})


def faq_suite(ctx):
    print("=== FAQ candidates/docs mutation parity ===")
    conv_id = psql("SELECT id FROM conversations WHERE site_id='" + CORP_ID + "' ORDER BY created_at LIMIT 1", NODE_DB)
    # settings PUT + GET
    ctx.both("faq-settings-put", "PUT", "/api/v1/faqs/settings", body={
        "moduleEnabled": True, "publicPortalEnabled": True, "globalHubEnabled": True,
        "autoPublishEnabled": False, "duplicateSimilarityThreshold": 0.8,
        "syncToKnowledgeBase": True, "requireReviewForUpdates": True,
    })
    ctx.both("faq-settings-get", "GET", "/api/v1/faqs/settings")

    # FAQ create with explicit slug
    rn, rr = ctx.both("faq-create", "POST", "/api/v1/faqs", body={
        "siteId": CORP_ID, "slug": "ui-test-faq", "question": "如何测试在线客服功能？",
        "summary": "测试摘要", "answerMd": "## 测试答案\n\n这是完整的测试回答内容。",
        "category": "常见问题", "keywords": ["测试", "在线客服"], "audience": "public",
        "status": "published",
    })
    fid_n = rn["body"]["item"]["id"]
    fid_r = rr["body"]["item"]["id"]
    ctx.node.reg(fid_n, "<faq>")
    ctx.rust.reg(fid_r, "<faq>")
    ctx.both("faq-list-after-create", "GET", "/api/v1/faqs")
    ctx.both_paths("faq-detail", "GET", f"/api/v1/faqs/{fid_n}", f"/api/v1/faqs/{fid_r}")
    rn = ctx.node.req("GET", f"/api/v1/faqs/{fid_n}/export?format=md")
    rr = ctx.rust.req("GET", f"/api/v1/faqs/{fid_r}/export?format=md")
    ctx.compare("faq-export-md", rn, rr, headers=True)
    ctx.both_paths("faq-update", "PATCH", f"/api/v1/faqs/{fid_n}", f"/api/v1/faqs/{fid_r}", body={
        "question": "如何测试在线客服功能？（更新）",
        "answerMd": "## 更新答案\n\n更新后的完整测试回答内容。",
        "summary": "更新摘要", "changeSummary": "更新测试答案",
    })
    rn, rr = ctx.both_paths("faq-detail-after-update", "GET", f"/api/v1/faqs/{fid_n}",
                            f"/api/v1/faqs/{fid_r}")
    revs_n = rn["body"].get("revisions") or []
    revs_r = rr["body"].get("revisions") or []
    for i, (a, b) in enumerate(zip(revs_n, revs_r)):
        ctx.node.reg(a.get("id"), f"<faqrev{i}>")
        ctx.rust.reg(b.get("id"), f"<faqrev{i}>")
    if revs_n:
        # use a non-current/latest revision for approve/reject/rollback if possible
        rid_n = revs_n[-1]["id"]
        rid_r = revs_r[-1]["id"]
        rn = ctx.node.req("POST", f"/api/v1/faqs/{fid_n}/revisions/{rid_n}/rollback")
        rr = ctx.rust.req("POST", f"/api/v1/faqs/{fid_r}/revisions/{rid_r}/rollback")
        def norm_rev(v, who):
            v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
            return v
        ctx.compare("faq-rollback-revision", rn, rr, normalize=norm_rev)
    ctx.both_paths("faq-publish", "POST", f"/api/v1/faqs/{fid_n}/publish", f"/api/v1/faqs/{fid_r}/publish")
    ctx.both_paths("faq-archive", "POST", f"/api/v1/faqs/{fid_n}/archive", f"/api/v1/faqs/{fid_r}/archive")

    # direct question generation
    def norm_ai(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        return v
    ctx.both("faq-generate-from-question", "POST", "/api/v1/faqs/generate/from-question", body={
        "siteId": CORP_ID, "questionText": "如何申请发票与报销凭证？",
    }, normalize=norm_ai)
    ctx.both("faq-generate-batch-invalid", "POST", "/api/v1/faqs/generate/batch", body={"limit": 0})
    ctx.both("faq-settings-invalid", "PUT", "/api/v1/faqs/settings", body={"duplicateSimilarityThreshold": 0.1})
    ctx.both_paths("faq-delete", "DELETE", f"/api/v1/faqs/{fid_n}", f"/api/v1/faqs/{fid_r}")

    # FAQ candidates generate-from-source async job
    seed_src = psql(
        "SELECT source_id FROM knowledge_chunks WHERE source_id IN "
        "(SELECT id FROM knowledge_sources WHERE type != 'faq' ORDER BY created_at LIMIT 3) "
        "GROUP BY source_id ORDER BY count(*) DESC LIMIT 1", NODE_DB)
    rn = ctx.node.req("POST", "/api/v1/faq/generate-from-source", body={"sourceId": seed_src, "count": 2})
    rr = ctx.rust.req("POST", "/api/v1/faq/generate-from-source", body={"sourceId": seed_src, "count": 2})
    def norm_cand_job(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict) and isinstance(v.get("job"), dict):
            v["job"]["id"] = "<jobId>"
        return v
    ctx.compare("faq-generate-from-source-job", rn, rr, normalize=norm_cand_job)
    job_n = rn["body"]["job"]["id"]
    job_r = rr["body"]["job"]["id"]
    for _ in range(100):
        sn = psql(f"SELECT status FROM async_jobs WHERE id='{job_n}'", NODE_DB)
        sr = psql(f"SELECT status FROM async_jobs WHERE id='{job_r}'", RUST_DB)
        if sn in ("succeeded", "failed") and sr in ("succeeded", "failed"):
            break
        time.sleep(0.2)
    assert sn == "succeeded" and sr == "succeeded", (sn, sr)
    def norm_job_detail(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict):
            for k in ("id",):
                v[k] = "<jobId>"
        return v
    jn = ctx.node.req("GET", f"/api/v1/jobs/{job_n}")
    jr = ctx.rust.req("GET", f"/api/v1/jobs/{job_r}")
    ctx.compare("faq-generate-job-detail", jn, jr, normalize=norm_job_detail)
    cand_n_list = ctx.node.req("GET", "/api/v1/faq/candidates?status=draft")
    cand_r_list = ctx.rust.req("GET", "/api/v1/faq/candidates?status=draft")
    # candidate IDs differ; register by position before compare
    n_items = cand_n_list["body"].get("items", [])
    r_items = cand_r_list["body"].get("items", [])
    for i, (a, b) in enumerate(zip(n_items, r_items)):
        ctx.node.reg(a.get("id"), f"<cand{i}>")
        ctx.rust.reg(b.get("id"), f"<cand{i}>")
    ctx.compare("faq-candidates-after-generate", cand_n_list, cand_r_list)
    print("  generated FAQ candidates:", len(n_items), len(r_items))
    if n_items and r_items:
        cn = n_items[0]["id"]
        cr = r_items[0]["id"]
        ctx.both_paths("faq-candidate-update", "PATCH", f"/api/v1/faq/candidates/{cn}",
                       f"/api/v1/faq/candidates/{cr}", body={
                           "question": n_items[0]["question"], "answer": n_items[0]["answer"],
                           "similarQuestions": n_items[0].get("similarQuestions", []),
                       })
        ctx.both_paths("faq-candidate-approve", "POST", f"/api/v1/faq/candidates/{cn}/approve",
                       f"/api/v1/faq/candidates/{cr}/approve")
        rn_c, rr_c = ctx.both_paths("faq-candidate-publish", "POST", f"/api/v1/faq/candidates/{cn}/publish",
                                    f"/api/v1/faq/candidates/{cr}/publish")
        # normalize random published source id
        srcn = rn_c["body"].get("sourceId")
        srcr = rr_c["body"].get("sourceId")
        if srcn:
            ctx.node.reg(srcn, "<candSource>")
            ctx.rust.reg(srcr, "<candSource>")
            ctx.both_paths("faq-candidate-publish-again", "POST", f"/api/v1/faq/candidates/{cn}/publish",
                           f"/api/v1/faq/candidates/{cr}/publish")
        if len(n_items) > 1:
            cn2, cr2 = n_items[1]["id"], r_items[1]["id"]
            ctx.node.reg(cn2, "<cand1>")
            ctx.rust.reg(cr2, "<cand1>")
            ctx.both_paths("faq-candidate-reject", "POST", f"/api/v1/faq/candidates/{cn2}/reject",
                           f"/api/v1/faq/candidates/{cr2}/reject")
            ctx.both_paths("faq-candidate-delete", "DELETE", f"/api/v1/faq/candidates/{cn2}",
                           f"/api/v1/faq/candidates/{cr2}")
    ctx.both("faq-candidates-invalid", "POST", "/api/v1/faq/generate-from-source", body={"sourceId": "bad"})
    ctx.both("faq-candidates-batch-empty", "POST", "/api/v1/faq/candidates/batch-publish", body={"ids": []})
    if n_items and r_items:
        cn, cr = n_items[0]["id"], r_items[0]["id"]
        rn_bp = ctx.node.req("POST", "/api/v1/faq/candidates/batch-publish", body={"ids": [cn]})
        rr_bp = ctx.rust.req("POST", "/api/v1/faq/candidates/batch-publish", body={"ids": [cr]})
        def norm_bp(v, who):
            v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
            if isinstance(v, dict):
                v["sourceIds"] = ["<candSource>"] * len(v.get("sourceIds", []))
            return v
        ctx.compare("faq-candidates-batch-publish", rn_bp, rr_bp, normalize=norm_bp)
    # mine from conversations (async job)
    rn = ctx.node.req("POST", "/api/v1/faq/mine-from-conversations", body={"days": 30, "siteId": CORP_ID, "maxItems": 3})
    rr = ctx.rust.req("POST", "/api/v1/faq/mine-from-conversations", body={"days": 30, "siteId": CORP_ID, "maxItems": 3})
    ctx.compare("faq-mine-job", rn, rr, normalize=norm_cand_job)
    jn = rn["body"]["job"]["id"]; jr = rr["body"]["job"]["id"]
    for _ in range(100):
        sn = psql(f"SELECT status FROM async_jobs WHERE id='{jn}'", NODE_DB)
        sr = psql(f"SELECT status FROM async_jobs WHERE id='{jr}'", RUST_DB)
        if sn in ("succeeded", "failed") and sr in ("succeeded", "failed"):
            break
        time.sleep(0.2)
    assert sn == sr == "succeeded", (sn, sr)
    jn_r = ctx.node.req("GET", f"/api/v1/jobs/{jn}"); jr_r = ctx.rust.req("GET", f"/api/v1/jobs/{jr}")
    ctx.compare("faq-mine-job-detail", jn_r, jr_r, normalize=norm_job_detail)
    # docs generate from conversation / keyword
    ctx.both("faq-generate-from-conversation", "POST",
             f"/api/v1/faqs/generate/from-conversation/{conv_id}", body={"force": False},
             normalize=norm_ai)
    seed_kw = psql("SELECT id FROM business_keywords ORDER BY created_at LIMIT 1", NODE_DB)
    ctx.both("faq-generate-from-keyword", "POST", f"/api/v1/faqs/generate/from-keyword/{seed_kw}",
             body={}, normalize=norm_ai)


def releases_system_misc_suite(ctx):
    print("=== Releases/system/CLI-skill/widget misc parity ===")
    # release deploy errors
    ctx.both("release-deploy-missing", "POST", "/api/v1/releases/deploy", body={})
    bundle = make_tar_gz({"index.html": "<html><body>console v1</body></html>", "assets/app.js": "console.log('v1');"})
    sha = hashlib.sha256(bundle).hexdigest()
    ctx.both("release-deploy-sha-mismatch", "POST", "/api/v1/releases/deploy", form={
        "target": "console", "themeKey": "default", "note": "bad sha",
        "sha256": "0" * 64, "bundle": ("console.tar.gz", bundle, "application/gzip"),
    })
    rn, rr = ctx.both("release-deploy-v1", "POST", "/api/v1/releases/deploy", form={
        "target": "console", "themeKey": "default", "note": "控制台 v1",
        "sha256": sha, "gitCommit": "abc1234",
        "bundle": ("console.tar.gz", bundle, "application/gzip"),
    })
    rel1_n = rn["body"]["release"]["releaseNo"]
    rel1_r = rr["body"]["release"]["releaseNo"]
    ctx.node.reg(rel1_n, "<release1>")
    ctx.rust.reg(rel1_r, "<release1>")
    bundle2 = make_tar_gz({"index.html": "<html><body>console v2</body></html>", "assets/app.js": "console.log('v2');"})
    sha2 = hashlib.sha256(bundle2).hexdigest()
    rn, rr = ctx.both("release-deploy-v2", "POST", "/api/v1/releases/deploy", form={
        "target": "console", "themeKey": "default", "note": "控制台 v2",
        "sha256": sha2, "bundle": ("console.tar.gz", bundle2, "application/gzip"),
    })
    rel2_n = rn["body"]["release"]["releaseNo"]
    rel2_r = rr["body"]["release"]["releaseNo"]
    ctx.node.reg(rel2_n, "<release2>")
    ctx.rust.reg(rel2_r, "<release2>")
    ctx.both("releases-list-after-deploy", "GET", "/api/v1/releases")
    ctx.both("releases-current-after-deploy", "GET", "/api/v1/releases/current")
    ctx.both_paths("release-rollback-v1", "POST", f"/api/v1/releases/{rel1_n}/rollback",
                   f"/api/v1/releases/{rel1_r}/rollback", body={})
    ctx.both("releases-current-after-rollback", "GET", "/api/v1/releases/current")
    ctx.both("release-rollback-unknown", "POST", "/api/v1/releases/WEB-NOPE-999/rollback", body={})
    ctx.both("release-deploy-invalid-theme", "POST", "/api/v1/releases/deploy", form={
        "target": "faq-portal", "themeKey": "Bad Theme!", "bundle": ("theme.tar.gz", bundle, "application/gzip"),
    })

    # system status/source-export
    def norm_status(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict):
            v.pop("pid", None)
            v.pop("uptimeSec", None)
        return v
    ctx.both("system-status-after", "GET", "/api/v1/system/status", normalize=norm_status)
    rn = ctx.node.req("GET", "/api/v1/system/source-export")
    rr = ctx.rust.req("GET", "/api/v1/system/source-export")
    assert rn["status"] == rr["status"] == 200, (rn["status"], rr["status"], rn["body"], rr["body"])
    for h in ("content-type", "content-disposition"):
        vn = re.sub(r"[0-9a-f]{40}", "<sha>", rn["headers"].get(h, ""))
        vr = re.sub(r"[0-9a-f]{40}", "<sha>", rr["headers"].get(h, ""))
        assert vn == vr, (h, vn, vr)
    assert len(rn["headers"].get("x-source-sha256", "")) == 64
    assert len(rr["headers"].get("x-source-sha256", "")) == 64
    assert rn["headers"].get("x-source-file-count") == rr["headers"].get("x-source-file-count"), (
        rn["headers"].get("x-source-file-count"), rr["headers"].get("x-source-file-count"))
    ctx.n_actions += 1
    print("  OK system source-export headers/body bytes:", len(rn["raw"]), len(rr["raw"]),
          "files:", rn["headers"].get("x-source-file-count"))
    # system deploy missing/sha mismatch only (do not mutate repo/build)
    ctx.both("system-deploy-missing", "POST", "/api/v1/system/deploy", body={})
    ctx.both("system-deploy-sha-mismatch", "POST", "/api/v1/system/deploy", form={
        "note": "bad", "sha256": "0" * 64,
        "bundle": ("src.tar.gz", bundle, "application/gzip"),
    })
    ctx.both("system-rollback-unknown", "POST", "/api/v1/system/SYS-NOPE-999/rollback", body={"restart": False, "withWeb": False})

    # scope enforcement on system routes
    ops_tok = sign_jwt("55555555-5555-4555-8555-555555555501", "opsuser", "ops", "运营员")
    hdr_ops = {"authorization": f"Bearer {ops_tok}"}
    rn = ctx.node.req("GET", "/api/v1/system/source-export", headers=hdr_ops)
    rr = ctx.rust.req("GET", "/api/v1/system/source-export", headers=hdr_ops)
    ctx.compare("system-source-export-scope-403", rn, rr)

    # CLI skill package ZIP contents parity
    rn = ctx.node.req("GET", "/api/v1/cli/skill-package")
    rr = ctx.rust.req("GET", "/api/v1/cli/skill-package")
    assert rn["status"] == rr["status"] == 200
    zn = zipfile.ZipFile(io.BytesIO(rn["raw"]))
    zr = zipfile.ZipFile(io.BytesIO(rr["raw"]))
    names_n = sorted(zn.namelist())
    names_r = sorted(zr.namelist())
    assert names_n == names_r, (names_n, names_r)
    diffs = []
    for name in names_n:
        bn = zn.read(name)
        br = zr.read(name)
        if bn == br:
            continue
        if name.endswith("config.template.json"):
            jn = json.loads(bn)
            jr = json.loads(br)
            jn["generatedAt"] = "<ts>"
            jr["generatedAt"] = "<ts>"
            if jn == jr:
                continue
        if name.endswith("CHECKSUMS.sha256"):
            ln = bn.decode().splitlines()
            lr = br.decode().splitlines()
            if len(ln) == len(lr) and all(
                (a == b) or (a.endswith("config.template.json") and b.endswith("config.template.json")
                             and a.split()[1:] == b.split()[1:] and len(a.split()[0]) == len(b.split()[0]) == 64)
                for a, b in zip(ln, lr)
            ):
                continue
        diffs.append((name, len(bn), len(br)))
    assert not diffs, diffs[:5]
    ctx.n_actions += 1
    print("  OK CLI skill package zip entries/content parity:", len(names_n), "files")

    # widget misc endpoints: bootstrap/ping/chat/feedback + brand upload
    site = "sk_live_corp_9f2a"
    origin_headers = {"Origin": "https://www.liekan.ai", "X-Forwarded-For": "10.12.0.1", "Host": "api.example.test"}
    ctx.both("widget-bootstrap", "GET", f"/api/v1/widget/bootstrap?siteKey={site}",
             headers=origin_headers)
    ctx.both("widget-bootstrap-missing", "GET", "/api/v1/widget/bootstrap")
    ctx.both("widget-ping", "POST", "/api/v1/widget/ping", body={
        "siteKey": site, "pageUrl": "https://www.liekan.ai/pricing", "sdkVersion": "1.2.3",
    }, headers=origin_headers)
    ctx.both("widget-ping-invalid", "POST", "/api/v1/widget/ping", body={"siteKey": ""}, headers=origin_headers)
    def norm_widget_chat(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict) and "syncToken" in v:
            v["syncToken"] = "<syncToken>"
        return v
    rn, rr = ctx.both("widget-chat", "POST", "/api/v1/widget/chat", body={
        "siteKey": site, "message": "你好，请介绍一下私有化部署", "visitorUid": "vu_misc_test",
    }, headers={**origin_headers, "X-Forwarded-For": "10.12.0.2"}, normalize=norm_widget_chat)
    # human feedback on seeded conversation
    conv_id = psql("SELECT id FROM conversations WHERE site_id='" + CORP_ID + "' ORDER BY created_at LIMIT 1", NODE_DB)
    ctx.both("widget-feedback", "POST", "/api/v1/widget/feedback", body={
        "siteKey": site, "conversationId": conv_id, "helpful": True,
    }, headers={**origin_headers, "X-Forwarded-For": "10.12.0.3"})
    ctx.both("widget-feedback-invalid", "POST", "/api/v1/widget/feedback", body={
        "siteKey": site, "conversationId": "bad", "helpful": "yes",
    }, headers=origin_headers)
    png = bytes.fromhex("89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d49444154789c6360000000020001e221bc330000000049454e44ae426082")
    rn = ctx.node.req("POST", f"/api/v1/sites/{CORP_ID}/assets/upload", form={
        "file": ("logo.png", png, "image/png"),
    })
    rr = ctx.rust.req("POST", f"/api/v1/sites/{CORP_ID}/assets/upload", form={
        "file": ("logo.png", png, "image/png"),
    })
    def norm_upload_asset(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict):
            if v.get("filename"):
                v["filename"] = "<filename>"
            if isinstance(v.get("url"), str):
                v["url"] = f"/api/v1/public/site-assets/{CORP_ID}/<filename>"
        return v
    ctx.compare("site-asset-upload", rn, rr, normalize=norm_upload_asset)
    ctx.both("site-asset-upload-invalid", "POST", f"/api/v1/sites/{CORP_ID}/assets/upload", form={
        "file": ("evil.svg", b"<svg></svg>", "image/svg+xml"),
    })
    ctx.both("site-asset-upload-bad-site", "POST", "/api/v1/sites/bad/assets/upload", form={
        "file": ("logo.png", png, "image/png"),
    })


def extra_suite(ctx):
    print("=== Extra admin parity (analytics run-batch, embedding config, demo site) ===")
    # analytics run-batch job
    rn = ctx.node.req("POST", "/api/v1/analytics/run-batch", body={"limit": 2, "siteId": CORP_ID})
    rr = ctx.rust.req("POST", "/api/v1/analytics/run-batch", body={"limit": 2, "siteId": CORP_ID})
    def norm_job(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict) and isinstance(v.get("job"), dict):
            v["job"]["id"] = "<jobId>"
        return v
    ctx.compare("analytics-run-batch", rn, rr, normalize=norm_job)
    jn = rn["body"]["job"]["id"]; jr = rr["body"]["job"]["id"]
    for _ in range(100):
        sn = psql(f"SELECT status FROM async_jobs WHERE id='{jn}'", NODE_DB)
        sr = psql(f"SELECT status FROM async_jobs WHERE id='{jr}'", RUST_DB)
        if sn in ("succeeded", "failed") and sr in ("succeeded", "failed"):
            break
        time.sleep(0.2)
    assert sn == sr == "succeeded", (sn, sr)
    def norm_job_detail(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict):
            v["id"] = "<jobId>"
        return v
    jn_r = ctx.node.req("GET", f"/api/v1/jobs/{jn}"); jr_r = ctx.rust.req("GET", f"/api/v1/jobs/{jr}")
    ctx.compare("analytics-run-batch-job", jn_r, jr_r, normalize=norm_job_detail)
    ctx.both("analytics-qa-after", "GET", "/api/v1/analytics/qa?limit=10")

    # knowledge embedding-config setup with existing mock provider
    rn, rr = ctx.both("embed-provider-create", "POST", "/api/v1/ai/providers", body={
        "name": "Embed Mock", "providerType": "openai_compatible",
        "baseUrl": "http://host.docker.internal:18200/v1", "apiKey": "sk-embed-mock",
        "models": [{"id": "mock-embed", "capabilities": ["embedding"]}],
        "timeoutMs": 5000, "maxRetries": 1, "enabled": True,
    })
    pn = rn["body"]["item"]["id"]; pr = rr["body"]["item"]["id"]
    ctx.node.reg(pn, "<embedProvider>"); ctx.rust.reg(pr, "<embedProvider>")
    rn_e = ctx.node.req("POST", "/api/v1/knowledge/embedding-config", body={
        "mode": "existing_provider", "providerId": pn, "model": "mock-embed", "verify": False,
    })
    rr_e = ctx.rust.req("POST", "/api/v1/knowledge/embedding-config", body={
        "mode": "existing_provider", "providerId": pr, "model": "mock-embed", "verify": False,
    })
    ctx.compare("embedding-config-setup", rn_e, rr_e)
    ctx.both("embedding-config-get-after", "GET", "/api/v1/knowledge/embedding-config")
    ctx.both_paths("embed-provider-delete", "DELETE", f"/api/v1/ai/providers/{pn}",
                   f"/api/v1/ai/providers/{pr}")

    # demo site init / clear
    def norm_demo(v, who):
        return ctx.redact(v, ctx.node if who == "node" else ctx.rust)
    ctx.both("demo-init", "POST", "/api/v1/sites/demo/init", body={}, normalize=norm_demo)
    ctx.both("sites-list-after-demo", "GET", "/api/v1/sites")
    ctx.both("demo-clear", "DELETE", "/api/v1/sites/demo", normalize=norm_demo)
    ctx.both("demo-clear-again", "DELETE", "/api/v1/sites/demo", normalize=norm_demo)

def mock_openai_server():
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import threading

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def _send(self, code, obj):
            data = json.dumps(obj).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            if self.path.endswith("/hook"):
                self._send(200, {"ok": True})
            elif self.path.endswith("/models"):
                self._send(200, {"object": "list", "data": [
                    {"id": "mock-chat", "object": "model"},
                    {"id": "mock-embed", "object": "model"},
                ]})
            else:
                self._send(404, {"error": "not found"})

        def do_POST(self):
            ln = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(ln)
            try:
                body = json.loads(raw or b"{}")
            except Exception:
                body = {}
            if self.path.endswith("/chat/completions"):
                self._send(200, {
                    "id": "chatcmpl-mock", "object": "chat.completion", "created": 1700000000,
                    "model": body.get("model", "mock-chat"),
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "pong"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4},
                })
            elif self.path.endswith("/embeddings"):
                inputs = body.get("input", [])
                if isinstance(inputs, str):
                    inputs = [inputs]
                data = []
                for i, _ in enumerate(inputs):
                    vec = [0.01] * 4
                    data.append({"object": "embedding", "index": i, "embedding": vec})
                self._send(200, {"object": "list", "data": data, "model": body.get("model", "mock-embed"),
                                 "usage": {"prompt_tokens": 2, "total_tokens": 2}})
            else:
                self._send(404, {"error": "not found"})

    srv = ThreadingHTTPServer(("0.0.0.0", 18200), Handler)
    srv.request_queue_size = 128
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def core_mutation_suite(ctx):
    print("=== Core/users/keywords/ai-ops mutation parity ===")
    # ---- users ----
    rn, rr = ctx.both("users-create", "POST", "/api/v1/users", body={
        "username": "uitester", "name": "UI 测试", "password": "Passw0rd!123", "role": "agent",
    })
    uid_n = rn["body"]["item"]["id"]
    uid_r = rr["body"]["item"]["id"]
    ctx.node.reg(uid_n, "<createdUser>")
    ctx.rust.reg(uid_r, "<createdUser>")
    ctx.both("users-create-dup", "POST", "/api/v1/users", body={
        "username": "uitester", "name": "UI 测试", "password": "Passw0rd!123", "role": "agent",
    })
    ctx.both("users-create-invalid", "POST", "/api/v1/users", body={
        "username": "a", "name": "", "password": "short", "role": "agent",
    })
    ctx.both("users-list-after-create", "GET", "/api/v1/users")
    ctx.both_paths("users-update", "PATCH", f"/api/v1/users/{uid_n}", f"/api/v1/users/{uid_r}", body={
        "name": "改名用户", "role": "ops", "status": "active",
    })
    ctx.both_paths("users-reset-password", "POST", f"/api/v1/users/{uid_n}/reset-password",
                   f"/api/v1/users/{uid_r}/reset-password", body={"newPassword": "NewPassw0rd!123"})
    ctx.both_paths("users-logs", "GET", f"/api/v1/users/{uid_n}/logs", f"/api/v1/users/{uid_r}/logs")
    admin_id = psql("SELECT id FROM admin_users WHERE username='admin'", NODE_DB)
    ctx.both("users-self-disable", "PATCH", f"/api/v1/users/{admin_id}", body={"status": "disabled"})
    ctx.both("users-last-superadmin", "PATCH", f"/api/v1/users/{admin_id}", body={"role": "agent"})
    ctx.both("users-delete-self", "DELETE", f"/api/v1/users/{admin_id}")
    ctx.both_paths("users-delete", "DELETE", f"/api/v1/users/{uid_n}", f"/api/v1/users/{uid_r}")
    ctx.both_paths("users-delete-again", "DELETE", f"/api/v1/users/{uid_n}", f"/api/v1/users/{uid_r}")

    # ---- keywords ----
    rn, rr = ctx.both("keywords-create", "POST", "/api/v1/keywords", body={
        "siteId": CORP_ID, "keyword": "测试关键词", "category": "产品能力",
        "synonyms": ["同义词一", "同义词二"], "priority": "high", "intentHint": "测试意图", "enabled": True,
    })
    kid_n = rn["body"]["item"]["id"]
    kid_r = rr["body"]["item"]["id"]
    ctx.node.reg(kid_n, "<keyword>")
    ctx.rust.reg(kid_r, "<keyword>")
    ctx.both("keywords-create-dup", "POST", "/api/v1/keywords", body={
        "siteId": CORP_ID, "keyword": "测试关键词",
    })
    ctx.both("keywords-create-invalid", "POST", "/api/v1/keywords", body={"keyword": ""})
    ctx.both("keywords-batch", "POST", "/api/v1/keywords/batch", body={
        "siteId": CORP_ID, "category": "业务场景", "priority": "medium",
        "rawLines": "批量词一\n批量词二,批量别名\n\n批量词三",
    })
    ctx.both_paths("keywords-update", "PATCH", f"/api/v1/keywords/{kid_n}", f"/api/v1/keywords/{kid_r}", body={
        "keyword": "测试关键词改", "priority": "low", "enabled": False,
    })
    ctx.both("keywords-list-after", "GET", "/api/v1/keywords")
    ctx.both_paths("keywords-delete", "DELETE", f"/api/v1/keywords/{kid_n}", f"/api/v1/keywords/{kid_r}")

    # ---- ai-ops ----
    ctx.both("ai-policy-patch", "PATCH", "/api/v1/ai/policy", body={
        "routerModel": "fast-router-x", "reasonerModel": "reasoner-y",
        "confidenceThreshold": 80, "refundCapCny": 600, "supervisorEnabled": False,
    })
    ctx.both("ai-policy-invalid", "PATCH", "/api/v1/ai/policy", body={"confidenceThreshold": 10})
    ctx.both("ai-policy-get-after", "GET", "/api/v1/ai/policy")
    rn, rr = ctx.both("procedure-create", "POST", "/api/v1/procedures", body={
        "name": "测试流程", "siteIds": [CORP_ID], "requireAuth": True,
        "triggerDesc": "测试触发", "stepsMd": "第一步\n第二步",
        "guardrailSummary": "测试护栏", "toolNames": ["lookup_order"],
    })
    pid_n = rn["body"]["item"]["id"] if "item" in rn["body"] else rn["body"].get("id")
    pid_r = rr["body"]["item"]["id"] if "item" in rr["body"] else rr["body"].get("id")
    ctx.node.reg(pid_n, "<procedure>")
    ctx.rust.reg(pid_r, "<procedure>")
    ctx.both_paths("procedure-update", "PATCH", f"/api/v1/procedures/{pid_n}", f"/api/v1/procedures/{pid_r}", body={
        "name": "测试流程改", "enabled": False, "guardrailSummary": "新护栏",
    })
    ctx.both("procedures-after", "GET", "/api/v1/procedures")
    ctx.both_paths("procedure-delete", "DELETE", f"/api/v1/procedures/{pid_n}", f"/api/v1/procedures/{pid_r}")
    rn, rr = ctx.both("connector-create", "POST", "/api/v1/connectors", body={
        "name": "测试连接器", "type": "rest", "endpoint": "http://127.0.0.1:18200/hook",
        "authConfig": "Bearer test", "description": "desc", "timeoutMs": 5000, "siteIds": [CORP_ID],
    })
    cid_n = rn["body"]["item"]["id"] if "item" in rn["body"] else rn["body"].get("id")
    cid_r = rr["body"]["item"]["id"] if "item" in rr["body"] else rr["body"].get("id")
    ctx.node.reg(cid_n, "<connector>")
    ctx.rust.reg(cid_r, "<connector>")
    ctx.both_paths("connector-update", "PATCH", f"/api/v1/connectors/{cid_n}", f"/api/v1/connectors/{cid_r}", body={
        "name": "测试连接器改", "enabled": False, "description": "desc2",
    })
    ctx.both("connectors-after", "GET", "/api/v1/connectors")
    def norm_connector_test(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict):
            v.pop("latencyMs", None)
        return v
    ctx.both_paths("connector-test", "POST", f"/api/v1/connectors/{cid_n}/test",
                   f"/api/v1/connectors/{cid_r}/test", body={}, normalize=norm_connector_test)
    ctx.both_paths("connector-delete", "DELETE", f"/api/v1/connectors/{cid_n}", f"/api/v1/connectors/{cid_r}")
    # invalid uuid behavior
    ctx.both("procedure-invalid-id", "PATCH", "/api/v1/procedures/not-a-uuid", body={"name": "x"})


def ai_provider_suite(ctx):
    print("=== AI providers/routes/usage mutation parity ===")
    rn, rr = ctx.both("provider-create", "POST", "/api/v1/ai/providers", body={
        "name": "Mock 供应商", "providerType": "openai_compatible",
        "baseUrl": "http://host.docker.internal:18200/v1", "apiKey": "sk-mock-secret-123456",
        "models": [{"id": "mock-chat", "label": "Mock Chat", "capabilities": ["chat"]},
                   {"id": "mock-embed", "capabilities": ["embedding"]}],
        "timeoutMs": 5000, "maxRetries": 1, "enabled": True,
    })
    prov_n = rn["body"]["item"]["id"] if "item" in rn["body"] else rn["body"].get("id")
    prov_r = rr["body"]["item"]["id"] if "item" in rr["body"] else rr["body"].get("id")
    ctx.node.reg(prov_n, "<provider>")
    ctx.rust.reg(prov_r, "<provider>")
    ctx.both("provider-create-invalid", "POST", "/api/v1/ai/providers", body={"name": ""})
    ctx.both("providers-after", "GET", "/api/v1/ai/providers")
    ctx.both_paths("provider-update", "PATCH", f"/api/v1/ai/providers/{prov_n}", f"/api/v1/ai/providers/{prov_r}", body={
        "name": "Mock 供应商改", "timeoutMs": 6000,
    })
    ctx.both_paths("provider-bind-default", "POST", f"/api/v1/ai/providers/{prov_n}/bind-default",
                   f"/api/v1/ai/providers/{prov_r}/bind-default", body={})
    ctx.both("routes-after-bind", "GET", "/api/v1/ai/routes")
    ctx.both("route-upsert", "PUT", "/api/v1/ai/routes/chat_reply", body={
        "siteId": CORP_ID, "primaryProviderId": None, "primaryModel": "override-model",
        "temperature": 0.2, "maxTokens": 800, "timeoutMs": 6000, "enabled": True,
    })
    ctx.both_paths("route-upsert-provider", "PUT", "/api/v1/ai/routes/chat_reply",
                   "/api/v1/ai/routes/chat_reply", body={
        "siteId": CORP_ID, "primaryProviderId": None, "primaryModel": "override-model",
        "temperature": 0.2, "maxTokens": 800, "timeoutMs": 6000, "enabled": True,
    })
    ctx.both("route-upsert-invalid", "PUT", "/api/v1/ai/routes/unknown_scene", body={"enabled": True})
    ctx.both("routes-with-site", "GET", f"/api/v1/ai/routes?siteId={CORP_ID}")
    ctx.both("route-delete-site-override", "DELETE", f"/api/v1/ai/routes/chat_reply?siteId={CORP_ID}")
    # Node's Python ai-engine runs in Docker (host.docker.internal); Rust runs on host.
    psql(f"UPDATE ai_providers SET base_url='http://127.0.0.1:18200/v1' WHERE id='{prov_r}'", RUST_DB)
    def norm_provider(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict):
            v.pop("latencyMs", None)
            v.pop("durationMs", None)
        return v
    ctx.both_paths("provider-test", "POST", f"/api/v1/ai/providers/{prov_n}/test",
                   f"/api/v1/ai/providers/{prov_r}/test", body={"testModel": "mock-chat"},
                   normalize=norm_provider)
    ctx.both_paths("provider-fetch-models", "POST", f"/api/v1/ai/providers/{prov_n}/fetch-models",
                   f"/api/v1/ai/providers/{prov_r}/fetch-models", body={}, normalize=norm_provider)
    ctx.both_paths("provider-delete", "DELETE", f"/api/v1/ai/providers/{prov_n}",
                   f"/api/v1/ai/providers/{prov_r}")
    ctx.both("provider-delete-again", "DELETE", f"/api/v1/ai/providers/{prov_n}")


def sites_mutation_suite(ctx):
    print("=== Sites mutation parity ===")
    ctx.both("site-platform-chat-patch", "PATCH", "/api/v1/sites/platform-chat-settings", body={
        "publicBaseUrl": "https://chat.example.test", "cnameTarget": "chat.example.test",
        "defaultFooterText": "平台页脚",
    })
    ctx.both("site-platform-chat-get", "GET", "/api/v1/sites/platform-chat-settings")
    ctx.both("site-platform-chat-patch-invalid", "PATCH", "/api/v1/sites/platform-chat-settings",
             body={"publicBaseUrl": "ftp://bad"})
    def norm_site_create(v, who):
        v = ctx.redact(v, ctx.node if who == "node" else ctx.rust)
        if isinstance(v, dict) and isinstance(v.get("item"), dict):
            sk = v["item"].get("siteKey")
            hs = v["item"].get("hmacSecret")
            def repl(x):
                if isinstance(x, str):
                    if sk and sk != "<siteKey>":
                        x = x.replace(sk, "<siteKey>")
                    if hs and hs != "<hmacSecret>":
                        x = x.replace(hs, "<hmacSecret>")
                    return x
                if isinstance(x, list):
                    return [repl(y) for y in x]
                if isinstance(x, dict):
                    return {k: repl(y) for k, y in x.items()}
                return x
            v = repl(v)
            v["item"]["siteKey"] = "<siteKey>"
            v["item"]["hmacSecret"] = "<hmacSecret>"
        return v
    rn, rr = ctx.both("site-create", "POST", "/api/v1/sites", body={
        "name": "测试站点", "domain": "test.example.com", "themeColor": "#112233",
        "kbScope": "公开产品与报价库", "brandTitle": "测试顾问", "welcome": "您好",
        "chatMode": "service",
    }, normalize=norm_site_create)
    sid_n = rn["body"]["item"]["id"]
    sid_r = rr["body"]["item"]["id"]
    ctx.node.reg(sid_n, "<site>")
    ctx.rust.reg(sid_r, "<site>")
    ctx.node.reg(rn["body"]["item"]["siteKey"], "<siteKey>")
    ctx.rust.reg(rr["body"]["item"]["siteKey"], "<siteKey>")
    ctx.node.reg(rn["body"]["item"]["hmacSecret"], "<hmacSecret>")
    ctx.rust.reg(rr["body"]["item"]["hmacSecret"], "<hmacSecret>")
    ctx.both("sites-list-after-create", "GET", "/api/v1/sites")
    ctx.both_paths("site-update", "PATCH", f"/api/v1/sites/{sid_n}", f"/api/v1/sites/{sid_r}", body={
        "name": "测试站点改", "allowedDomains": ["test2.example.com", "*.test2.example.com"],
        "status": "paused", "themeJson": {"welcome": "改欢迎语"},
        "proactiveRulesJson": [{"id": "p1", "path": "/", "enabled": True, "message": "hi", "dwellSec": 10}],
        "chatMode": "marketing",
        "marketingConfigJson": {"personaName": "测试人设", "personaTitle": "顾问"},
        "faqConfigJson": {"faqEnabled": True, "portalTitle": "测试帮助中心"},
        "chatPageConfigJson": {"enabled": True, "launchMode": "standalone_redirect"},
    })
    ctx.both_paths("site-faq-config-get", "GET", f"/api/v1/sites/{sid_n}/faq-config",
                   f"/api/v1/sites/{sid_r}/faq-config")
    ctx.both_paths("site-faq-config-patch", "PATCH", f"/api/v1/sites/{sid_n}/faq-config",
                   f"/api/v1/sites/{sid_r}/faq-config", body={"faqEnabled": True, "pageSize": 12, "themeKey": "default"})
    rn, rr = ctx.both_paths("site-faq-domain-add", "POST", f"/api/v1/sites/{sid_n}/faq-domains",
                            f"/api/v1/sites/{sid_r}/faq-domains", body={
                                "domain": "help.test2.example.com", "isPrimary": True,
                                "protocol": "https", "dnsRecordType": "CNAME"})
    dn_n = rn["body"]["item"]["id"]
    dn_r = rr["body"]["item"]["id"]
    ctx.node.reg(dn_n, "<faqDomain>")
    ctx.rust.reg(dn_r, "<faqDomain>")
    ctx.both_paths("site-faq-domain-verify-notfound", "POST",
                   f"/api/v1/sites/{sid_n}/faq-domains/00000000-0000-0000-0000-000000000099/verify",
                   f"/api/v1/sites/{sid_r}/faq-domains/00000000-0000-0000-0000-000000000099/verify", body={})
    ctx.both_paths("site-faq-domain-list", "GET", f"/api/v1/sites/{sid_n}/faq-domains",
                   f"/api/v1/sites/{sid_r}/faq-domains")
    ctx.both_paths("site-faq-domain-set-primary", "POST",
                   f"/api/v1/sites/{sid_n}/faq-domains/{dn_n}/set-primary",
                   f"/api/v1/sites/{sid_r}/faq-domains/{dn_r}/set-primary", body={})
    ctx.both_paths("site-faq-domain-delete", "DELETE", f"/api/v1/sites/{sid_n}/faq-domains/{dn_n}",
                   f"/api/v1/sites/{sid_r}/faq-domains/{dn_r}")
    rn, rr = ctx.both_paths("site-chat-domain-add", "POST", f"/api/v1/sites/{sid_n}/chat-domains",
                            f"/api/v1/sites/{sid_r}/chat-domains", body={
                                "domain": "chat.test2.example.com", "isPrimary": True,
                                "protocol": "https", "dnsRecordType": "CNAME"})
    cdn_n = rn["body"]["item"]["id"]
    cdn_r = rr["body"]["item"]["id"]
    ctx.node.reg(cdn_n, "<chatDomain>")
    ctx.rust.reg(cdn_r, "<chatDomain>")
    ctx.both_paths("site-chat-domain-verify-notfound", "POST",
                   f"/api/v1/sites/{sid_n}/chat-domains/00000000-0000-0000-0000-000000000099/verify",
                   f"/api/v1/sites/{sid_r}/chat-domains/00000000-0000-0000-0000-000000000099/verify", body={})
    ctx.both_paths("site-chat-domain-list", "GET", f"/api/v1/sites/{sid_n}/chat-domains",
                   f"/api/v1/sites/{sid_r}/chat-domains")
    ctx.both_paths("site-chat-domain-set-primary", "POST",
                   f"/api/v1/sites/{sid_n}/chat-domains/{cdn_n}/set-primary",
                   f"/api/v1/sites/{sid_r}/chat-domains/{cdn_r}/set-primary", body={})
    ctx.both_paths("site-chat-domain-delete", "DELETE", f"/api/v1/sites/{sid_n}/chat-domains/{cdn_n}",
                   f"/api/v1/sites/{sid_r}/chat-domains/{cdn_r}")
    ctx.both_paths("site-diagnostics", "GET", f"/api/v1/sites/{sid_n}/diagnostics",
                   f"/api/v1/sites/{sid_r}/diagnostics")
    # rotate secret -> random; verify shape separately
    rn = ctx.node.req("POST", f"/api/v1/sites/{sid_n}/rotate-secret", body={})
    rr = ctx.rust.req("POST", f"/api/v1/sites/{sid_r}/rotate-secret", body={})
    assert rn["status"] == rr["status"] == 201, (rn, rr)
    assert set(rn["body"].keys()) == set(rr["body"].keys()), (rn["body"], rr["body"])
    new_sec_n = rn["body"]["item"].get("hmacSecret")
    new_sec_r = rr["body"]["item"].get("hmacSecret")
    assert new_sec_n and new_sec_r and new_sec_n != new_sec_r
    assert new_sec_n.startswith("whsec_") and new_sec_r.startswith("whsec_")
    ctx.node.reg(new_sec_n, "<newSecret>")
    ctx.rust.reg(new_sec_r, "<newSecret>")
    ctx.node.placeholders.pop(rn["body"]["item"]["siteKey"], None) if False else None
    rn["body"]["item"]["hmacSecret"] = "<hmacSecret>"
    rr["body"]["item"]["hmacSecret"] = "<hmacSecret>"
    ctx.compare("site-rotate-secret", rn, rr)
    ctx.node.reg(new_sec_n, "<hmacSecret>")
    ctx.rust.reg(new_sec_r, "<hmacSecret>")
    ctx.both_paths("site-delete", "DELETE", f"/api/v1/sites/{sid_n}", f"/api/v1/sites/{sid_r}")
    ctx.both_paths("site-delete-again", "DELETE", f"/api/v1/sites/{sid_n}", f"/api/v1/sites/{sid_r}")

def main():
    setup_dbs()
    start_ai_container()
    nenv = env_for("node")
    nenv["API_PORT"] = str(NODE_PORT)
    nenv["API_HOST"] = "127.0.0.1"
    renv = env_for("rust")
    renv["API_PORT"] = str(RUST_PORT)
    renv["API_HOST"] = "127.0.0.1"
    nlog = open("/tmp/admin-node.log", "w")
    rlog = open("/tmp/admin-rust.log", "w")
    wlog = open("/tmp/admin-worker.log", "w")
    node = subprocess.Popen(["node", "apps/api/dist/main.js"], cwd=ROOT, env=nenv, stdout=nlog, stderr=subprocess.STDOUT)
    rust = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=renv, stdout=rlog, stderr=subprocess.STDOUT)
    worker = None
    try:
        for port in (NODE_PORT, RUST_PORT):
            for _ in range(120):
                try:
                    if urllib.request.urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1).status == 200:
                        break
                except Exception:
                    time.sleep(0.25)
            else:
                raise RuntimeError(f"server {port} not ready")
        wenv = dict(renv)
        wenv["ASYNC_JOB_POLL_MS"] = "100"
        wenv["ASYNC_JOB_SWEEP_SEC"] = "1"
        wenv["JOB_QUEUE_CONSUMER_ENABLED"] = "true"
        worker = subprocess.Popen([RUST_BIN, "--mode", "worker"], cwd=ROOT, env=wenv, stdout=wlog, stderr=subprocess.STDOUT)
        time.sleep(0.4)
        ctx = Ctx()
        for c in (ctx.node, ctx.rust):
            st = c.req("POST", "/api/v1/auth/login", body={"username": "admin", "password": ADMIN_PW})
            assert st["status"] == 201, (c.name, st)
            c.token = st["body"]["token"]
        read_only_suite(ctx)

        if "--read-only" in sys.argv:
            print(f"ADMIN ADMIN READ-ONLY PARITY: ALL PASS ({ctx.n_actions} comparisons)")
            return
        mock = mock_openai_server()
        try:
            core_mutation_suite(ctx)
            ai_provider_suite(ctx)
            sites_mutation_suite(ctx)
            conversations_leads_suite(ctx)
            prompts_knowledge_suite(ctx)
            faq_suite(ctx)
            releases_system_misc_suite(ctx)
            extra_suite(ctx)
        finally:
            mock.shutdown()
            mock.server_close()
        print(f"ADMIN E2E PARITY: ALL PASS ({ctx.n_actions} comparisons)")
    finally:
        for p in (node, rust, worker):
            if p:
                p.terminate()
        for p in (node, rust, worker):
            if p:
                try:
                    p.wait(timeout=5)
                except Exception:
                    p.kill()
        subprocess.run(["docker", "rm", "-f", "omnidesk-ai-admin-test"], capture_output=True)
        nlog.close()
        rlog.close()
        wlog.close()


if __name__ == "__main__":
    main()
