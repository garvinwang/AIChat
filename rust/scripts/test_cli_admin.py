#!/usr/bin/env python3
"""Task 4.2 CLI regression: exercises the unchanged omnidesk CLI against the Rust backend."""
import hashlib
import hmac
import json
import os
import shutil
import subprocess
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
DB = "omnidesk_cli_rust"
PORT = 3130
REDIS_DB = "14"
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_ID = "22222222-2222-4222-8222-222222222201"
SHOP_ID = "22222222-2222-4222-8222-222222222204"
STORAGE = "/tmp/omnidesk-cli-storage"
RELEASES = "/tmp/omnidesk-cli-releases"
CLI = os.path.join(ROOT, "apps", "cli", "dist", "omnidesk.mjs")


def load_env():
    vals = {}
    for line in open(os.path.join(ROOT, ".env")):
        line = line.strip()
        if line and not line.startswith("#") and "=" in line:
            k, v = line.split("=", 1)
            vals[k.strip()] = v.strip()
    return vals


VALS = load_env()


def psql(sql, db=DB):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db,
         "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def redis_cli(args):
    p = subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={VALS['REDIS_PASSWORD']}", "omnidesk-redis",
         "redis-cli", "-n", REDIS_DB, *args],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def sign_jwt(sub, username, role, name):
    import base64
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


def start_mock():
    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass
        def _send(self, code, obj):
            b = json.dumps(obj).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        def do_GET(self):
            if self.path.endswith("/hook"):
                self._send(200, {"ok": True})
            elif self.path.endswith("/models"):
                self._send(200, {"object": "list", "data": [{"id": "mock-chat", "object": "model"}]})
            else:
                self._send(404, {"error": "not found"})
        def do_POST(self):
            ln = int(self.headers.get("Content-Length", "0"))
            self.rfile.read(ln)
            if self.path.endswith("/chat/completions"):
                self._send(200, {
                    "id": "cmpl", "object": "chat.completion", "created": 1700000000, "model": "mock-chat",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "pong"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3},
                })
            else:
                self._send(404, {"error": "not found"})
    srv = ThreadingHTTPServer(("127.0.0.1", 18200), H)
    srv.request_queue_size = 64
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def main():
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_cli(["FLUSHDB"])
    shutil.rmtree(STORAGE, ignore_errors=True)
    shutil.rmtree(RELEASES, ignore_errors=True)
    os.makedirs(STORAGE, exist_ok=True)
    os.makedirs(os.path.join(RELEASES, "system"), exist_ok=True)
    home = tempfile.mkdtemp(prefix="omnidesk-cli-home-")
    os.makedirs(os.path.join(home, ".omnidesk"), exist_ok=True)
    admin_id = psql("SELECT id FROM admin_users WHERE username='admin'")
    admin_name = psql("SELECT name FROM admin_users WHERE username='admin'")
    token = sign_jwt(admin_id, "admin", "super_admin", admin_name)
    cred = {
        "defaultProfile": "default",
        "profiles": {
            "default": {
                "serverUrl": f"http://127.0.0.1:{PORT}",
                "webUrl": "https://console.example.test",
                "token": token,
                "deviceId": "cli-test-device",
                "deviceName": "CLI test",
                "scopes": ["read", "ops:write", "web:deploy", "auth:admin"],
                "savedAt": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()),
            }
        },
    }
    with open(os.path.join(home, ".omnidesk", "credentials.json"), "w") as f:
        json.dump(cred, f)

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

    mock = start_mock()
    logf = open("/tmp/cli-admin-rust.log", "w")
    wlogf = open("/tmp/cli-admin-worker.log", "w")
    server = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env,
                              stdout=logf, stderr=subprocess.STDOUT)
    worker = None
    cli_env = os.environ.copy()
    cli_env["HOME"] = home
    try:
        for _ in range(100):
            try:
                if urllib.request.urlopen(f"http://127.0.0.1:{PORT}/api/health", timeout=1).status == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("rust server not ready")
        wenv = dict(env)
        wenv["ASYNC_JOB_POLL_MS"] = "100"
        wenv["ASYNC_JOB_SWEEP_SEC"] = "1"
        wenv["JOB_QUEUE_CONSUMER_ENABLED"] = "true"
        worker = subprocess.Popen([RUST_BIN, "--mode", "worker"], cwd=ROOT, env=wenv,
                                  stdout=wlogf, stderr=subprocess.STDOUT)
        time.sleep(0.4)

        count = 0

        def cli(*args, expect_ok=True, parse_json=True, timeout=120):
            nonlocal count
            count += 1
            p = subprocess.run(
                ["node", CLI, *args, "--json"], cwd=ROOT, env=cli_env,
                capture_output=True, text=True, timeout=timeout,
            )
            if expect_ok and p.returncode != 0:
                raise AssertionError(f"CLI failed ({args}): rc={p.returncode}\nstdout={p.stdout[-1000:]}\nstderr={p.stderr[-1500:]}")
            if not expect_ok:
                return p
            if parse_json:
                try:
                    return json.loads(p.stdout)
                except Exception as e:
                    raise AssertionError(f"CLI non-JSON output for {args}: {e}\n{p.stdout[:1000]}")
            return p.stdout

        # auth / health / dashboard
        cli("auth", "status")
        devices = cli("auth", "devices")
        assert "items" in devices
        h = cli("health")
        assert h.get("status") == "ok" or h.get("ok") is True, h
        dash = cli("dashboard", "--range", "7d")
        assert isinstance(dash, dict)
        # sites
        sites = cli("sites", "list")
        assert len(sites.get("items", [])) >= 4
        site = cli("sites", "get", CORP_ID)
        assert site["item"]["id"] == CORP_ID
        diag = cli("sites", "diagnostics", CORP_ID)
        assert diag["siteId"] == CORP_ID
        fc = cli("sites", "faq-config", "get", CORP_ID)
        assert "faqConfig" in fc
        doms = cli("sites", "domains", "list", CORP_ID)
        assert "items" in doms
        created_site = cli("sites", "create", "--name", "CLI站点", "--domain", "cli.example.com", "--color", "#112233", "--chat-mode", "service")
        sid = created_site["item"]["id"]
        upd_site = cli("sites", "update", sid, "--name", "CLI站点改", "--domains", "a.example.com,b.example.com")
        assert upd_site["item"]["name"] == "CLI站点改"
        cli("sites", "rotate-secret", sid)
        cli("sites", "delete", sid)
        demo = cli("sites", "demo-init")
        assert demo.get("siteId")
        cli("sites", "demo-clear")
        # conversations
        conv = cli("conversations", "list", "--site", CORP_ID)
        conv_id = psql(f"SELECT id FROM conversations WHERE site_id='{CORP_ID}' ORDER BY created_at LIMIT 1")
        conv_detail = cli("conversations", "get", conv_id)
        assert conv_detail.get("item", {}).get("id") == conv_id or conv_detail.get("id") == conv_id
        cli("conversations", "reply", conv_id, "--content", "CLI 回复测试")
        cli("conversations", "note", conv_id, "--content", "CLI 内部备注")
        cli("conversations", "takeover", conv_id)
        cli("conversations", "handback", conv_id)
        cli("conversations", "analyze", conv_id)
        cli("conversations", "copilot", conv_id)
        cli("conversations", "resolve", conv_id)
        # leads
        cli("leads", "parse-preview", "--raw-text", "我是王五，电话 13800138000，想了解报价")
        lead = cli("leads", "create", "--site", CORP_ID, "--phone", "13812345678", "--name", "CLI客户", "--company", "CLI公司")
        lead_id = lead["item"]["id"]
        cli("leads", "get", lead_id)
        cli("leads", "update", lead_id, "--status", "qualified", "--intent", "A", "--notes", "CLI 跟进")
        cli("leads", "clean", lead_id)
        cli("leads", "batch-clean", "--site", CORP_ID)
        cli("leads", "list", "--site", CORP_ID)
        out_csv = os.path.join(home, "leads.csv")
        cli("leads", "export", "--site", CORP_ID, "--out", out_csv)
        assert os.path.exists(out_csv) and os.path.getsize(out_csv) > 10
        cli("leads", "delete", lead_id)
        # keywords
        kw = cli("keywords", "create", "--keyword", "CLI关键词", "--site", CORP_ID, "--priority", "high")
        kid = kw["item"]["id"]
        cli("keywords", "batch-create", "--lines", "CLI批量一\nCLI批量二", "--category", "业务场景")
        cli("keywords", "update", kid, "--priority", "low")
        cli("keywords", "list", "--site", CORP_ID)
        cli("keywords", "delete", kid)
        # knowledge
        cli("knowledge", "list")
        ksrc = cli("knowledge", "create", "--title", "CLI知识", "--content", "# CLI 文档\n\nCLI 测试知识内容。", "--sites", CORP_ID, "--audience", "public")
        ksid = ksrc["item"]["id"]
        cli("knowledge", "scope", ksid, "--sites", f"{CORP_ID},{SHOP_ID}")
        cli("knowledge", "sync", ksid)
        rej = cli("knowledge", "reindex", "--source", ksid, "--wait", timeout=180)
        assert rej.get("status") == "succeeded" or rej.get("job", {}).get("status") == "succeeded", rej
        found = cli("knowledge", "search", "CLI 测试知识内容", "--site", CORP_ID)
        assert isinstance(found, dict)
        up_file = os.path.join(home, "cli-upload.md")
        with open(up_file, "w") as f:
            f.write("# CLI 上传文档\n\nCLI 上传内容第一段。\n\nCLI 上传内容第二段。")
        kup = cli("knowledge", "upload", up_file, "--title", "CLI上传", "--site", CORP_ID)
        up_id = kup["item"]["id"]
        cli("knowledge", "delete", up_id)
        cli("knowledge", "delete", ksid)
        # faqs
        cli("faqs", "list")
        cli("faqs", "config", "get")
        cli("faqs", "config", "set", "--portal-enabled", "false")
        cli("faqs", "config", "set", "--portal-enabled", "true")
        faq = cli("faqs", "create", "--question", "CLI FAQ 问题？", "--answer", "CLI FAQ 完整回答内容。", "--slug", "cli-faq", "--site", CORP_ID)
        fid = faq["item"]["id"]
        cli("faqs", "get", fid)
        cli("faqs", "update", fid, "--question", "CLI FAQ 问题更新？", "--answer", "CLI FAQ 更新回答内容。", "--change-summary", "CLI 更新")
        md_out = os.path.join(home, "faq.md")
        cli("faqs", "export", fid, "--format", "md", "--out", md_out)
        assert os.path.exists(md_out) and "CLI FAQ" in open(md_out).read()
        cli("faqs", "publish", fid)
        cli("faqs", "archive", fid)
        cli("faqs", "generate", "--question", "如何开具发票？", "--site", CORP_ID)
        cli("faqs", "batch-generate", "--limit", "2", "--site", CORP_ID)
        cli("faqs", "reviews")
        cli("faqs", "delete", fid)
        # faq candidates
        cli("faq", "list")
        seed_src = psql(
            "SELECT source_id FROM knowledge_chunks WHERE source_id IN "
            "(SELECT id FROM knowledge_sources WHERE type != 'faq' ORDER BY created_at LIMIT 3) "
            "GROUP BY source_id ORDER BY count(*) DESC LIMIT 1")
        cli("faq", "generate", "--source", seed_src, "--count", "2", "--wait", timeout=180)
        cli("faq", "mine", "--days", "30", "--site", CORP_ID, "--max", "3", "--wait", timeout=180)
        cands = cli("faq", "list", "--status", "draft")
        if cands.get("items"):
            cid = cands["items"][0]["id"]
            cli("faq", "update", cid, "--question", cands["items"][0]["question"])
            cli("faq", "approve", cid)
            cli("faq", "publish", cid)
        if len(cands.get("items", [])) > 1:
            cli("faq", "delete", cands["items"][1]["id"])
        # ai
        cli("ai", "providers", "list")
        prov = cli("ai", "providers", "create", "--name", "CLI Provider",
                   "--base-url", "http://host.docker.internal:18200/v1", "--api-key", "sk-cli-test",
                   "--models", "mock-chat:chat,mock-embed:embedding")
        prov_id = prov["item"]["id"]
        cli("ai", "providers", "update", prov_id, "--name", "CLI Provider 改")
        cli("ai", "providers", "fetch-models", prov_id)
        cli("ai", "providers", "test", prov_id)
        cli("ai", "routes", "get")
        cli("ai", "routes", "set", "--scene", "chat_reply", "--model", "mock-chat", "--site", CORP_ID)
        cli("ai", "routes", "reset", "chat_reply", "--site", CORP_ID)
        cli("ai", "providers", "delete", prov_id)
        cli("ai", "policy", "get")
        cli("ai", "policy", "set", "--confidence", "75", "--supervisor", "true")
        cli("ai", "usage", "--range", "30d")
        # procedures & connectors
        cli("procedures", "list")
        proc = cli("procedures", "create", "--name", "CLI流程", "--trigger", "CLI触发", "--steps", "1. 第一步\n2. 第二步", "--site", CORP_ID)
        pid = proc["item"]["id"]
        cli("procedures", "update", pid, "--name", "CLI流程改")
        cli("procedures", "toggle", pid)
        cli("procedures", "delete", pid)
        cli("connectors", "list")
        conn = cli("connectors", "create", "--name", "CLI连接器", "--type", "rest", "--endpoint", "http://127.0.0.1:18200/hook")
        cid = conn["item"]["id"]
        cli("connectors", "update", cid, "--desc", "CLI desc")
        ctest = cli("connectors", "test", cid)
        assert ctest.get("ok") is True, ctest
        cli("connectors", "delete", cid)
        # qa
        cli("qa", "list")
        cli("qa", "gaps")
        qrun = cli("qa", "run", "--limit", "1", "--site", CORP_ID, "--wait", timeout=180)
        assert qrun.get("status") == "succeeded" or qrun.get("job", {}).get("status") == "succeeded", qrun
        # users / jobs / audit
        cli("users", "list")
        user = cli("users", "create", "--username", "cliuser", "--name", "CLI用户", "--password", "Passw0rd!123", "--role", "agent")
        uid = user["item"]["id"]
        cli("users", "update", uid, "--role", "ops", "--name", "CLI用户改")
        cli("users", "reset-password", uid, "--password", "NewPassw0rd!123")
        cli("users", "logs", admin_id)
        cli("users", "delete", uid)
        jobs = cli("jobs", "list")
        if jobs.get("items"):
            cli("jobs", "get", jobs["items"][0]["id"])
        cli("audit", "list", "--limit", "5")
        # system / web / faq-portal
        cli("system", "status")
        cli("system", "releases")
        src_out = os.path.join(home, "sys-src")
        cli("system", "pull", "--out", src_out, timeout=180)
        assert os.path.exists(os.path.join(src_out, "README.md")), os.listdir(src_out)[:10]
        cli("web", "releases")
        cli("web", "current")
        bundle_dir = os.path.join(home, "bundle1")
        os.makedirs(bundle_dir, exist_ok=True)
        with open(os.path.join(bundle_dir, "index.html"), "w") as f:
            f.write("<html><body>CLI console v1</body></html>")
        dep1 = cli("web", "deploy", "--target", "console", "--dir", bundle_dir, "--note", "CLI v1", timeout=180)
        rel1 = dep1["release"]["releaseNo"]
        with open(os.path.join(bundle_dir, "index.html"), "w") as f:
            f.write("<html><body>CLI console v2</body></html>")
        dep2 = cli("web", "deploy", "--target", "console", "--dir", bundle_dir, "--note", "CLI v2", timeout=180)
        cli("web", "current")
        cli("web", "rollback", rel1)
        pull_dir = os.path.join(home, "web-pull")
        cli("web", "pull", "--target", "console", "--out", pull_dir)
        assert os.path.exists(os.path.join(pull_dir, "index.html"))
        cli("faq-portal", "themes")
        theme_out = os.path.join(home, "faq-theme")
        cli("faq-portal", "pull", "--theme", "default", "--out", theme_out)
        assert os.path.exists(os.path.join(theme_out, "layout.hbs")), os.listdir(theme_out)[:10]
        print(f"CLI ADMIN REGRESSION: ALL PASS ({count} commands)")
    finally:
        for p in (server, worker):
            if p:
                p.terminate()
        for p in (server, worker):
            if p:
                try:
                    p.wait(timeout=5)
                except Exception:
                    p.kill()
        logf.close()
        wlogf.close()
        mock.shutdown()
        mock.server_close()
        shutil.rmtree(home, ignore_errors=True)


if __name__ == "__main__":
    main()
