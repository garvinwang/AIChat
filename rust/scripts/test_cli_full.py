#!/usr/bin/env python3
"""Task 4.6: full omnidesk CLI command regression against the Rust backend.

Exercises every command/branch in the unchanged CLI: global flags, auth/pairing/profile/
device/revoke/skill upgrade, health/dashboard, sites + faq-config + domains, conversations,
leads, keywords, knowledge, FAQs + revisions, FAQ candidates, AI providers/routes/policy/
usage, procedures, connectors, QA/jobs/audit, users, web pull/build/deploy/rollback,
faq-portal pull/preview, and system status/pull/deploy/rollback.
"""
import base64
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
CLI = os.path.join(ROOT, "apps", "cli", "dist", "omnidesk.mjs")
DB = "omnidesk_cli_full"
PORT = 3131
REDIS_DB = "13"
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_ID = "22222222-2222-4222-8222-222222222201"
SHOP_ID = "22222222-2222-4222-8222-222222222204"
STORAGE = "/tmp/omnidesk-cli-full-storage"
RELEASES = "/tmp/omnidesk-cli-full-releases"
MOCK_PORT = 18210
BUILD_LOG = "/tmp/omnidesk-cli-full-build.log"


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


def psql_id(sql, db=DB):
    return psql(sql, db).splitlines()[0].strip()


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


class MockHandler(BaseHTTPRequestHandler):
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


def main():
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_flush()
    home = tempfile.mkdtemp(prefix="omnidesk-cli-full-home-")
    fake_repo = tempfile.mkdtemp(prefix="omnidesk-cli-full-repo-")
    fake_src = tempfile.mkdtemp(prefix="omnidesk-cli-full-src-")
    os.makedirs(os.path.join(fake_repo, "apps", "api"), exist_ok=True)
    open(os.path.join(fake_repo, "package.json"), "w").write('{"name":"cli-full-server-repo"}\n')
    open(os.path.join(fake_repo, "apps", "api", "package.json"), "w").write('{"name":"@fake/api"}\n')
    open(os.path.join(fake_repo, "README.md"), "w").write("# Fake server repo\n")
    open(os.path.join(fake_repo, "docker-compose.yml"), "w").write("services: {}\n")
    os.makedirs(os.path.join(fake_src, "apps", "api"), exist_ok=True)
    os.makedirs(os.path.join(fake_src, "rust"), exist_ok=True)
    open(os.path.join(fake_src, "package.json"), "w").write('{"name":"cli-full-src"}\n')
    open(os.path.join(fake_src, "apps", "api", "package.json"), "w").write('{"name":"@cli/src"}\n')
    open(os.path.join(fake_src, "README.md"), "w").write("# CLI full source\n")
    open(os.path.join(fake_src, "rust", "Cargo.toml"), "w").write("[workspace]\nmembers = []\n")

    shutil.rmtree(STORAGE, ignore_errors=True)
    shutil.rmtree(RELEASES, ignore_errors=True)
    os.makedirs(STORAGE, exist_ok=True)
    os.makedirs(os.path.join(RELEASES, "system"), exist_ok=True)
    if os.path.exists(BUILD_LOG):
        os.remove(BUILD_LOG)

    admin_id = psql("SELECT id FROM admin_users WHERE username='admin'")
    admin_name = psql("SELECT name FROM admin_users WHERE username='admin'")
    token = sign_jwt(admin_id, "admin", "super_admin", admin_name)
    os.makedirs(os.path.join(home, ".omnidesk"), exist_ok=True)
    cred = {
        "defaultProfile": "default",
        "profiles": {
            "default": {
                "serverUrl": f"http://127.0.0.1:{PORT}",
                "webUrl": "https://console.example.test",
                "token": token,
                "deviceId": "cli-full-device",
                "deviceName": "CLI full",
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
    env["OMNIDESK_BUILT_BINARY_PATH"] = "rust/target/release/omnidesk-server"
    env["OMNIDESK_SYSTEM_BUILD_CMD"] = (
        f"echo build >> {BUILD_LOG}; mkdir -p rust/target/release; "
        f"cp '{RUST_BIN}' rust/target/release/omnidesk-server"
    )
    env.pop("AUTH_DEV_BYPASS", None)

    mock = ThreadingHTTPServer(("127.0.0.1", MOCK_PORT), MockHandler)
    mock.request_queue_size = 64
    threading.Thread(target=mock.serve_forever, daemon=True).start()

    logf = open("/tmp/cli-full-server.log", "w")
    wlogf = open("/tmp/cli-full-worker.log", "w")
    server = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=fake_repo, env=env,
                              stdout=logf, stderr=subprocess.STDOUT)
    worker = None
    cli_env = os.environ.copy()
    cli_env["HOME"] = home
    preview_procs = []
    try:
        for _ in range(100):
            try:
                if urllib.request.urlopen(f"http://127.0.0.1:{PORT}/api/health", timeout=1).status == 200:
                    break
            except Exception:
                time.sleep(0.2)
        else:
            raise RuntimeError("rust server not ready")
        wenv = dict(env)
        wenv["ASYNC_JOB_POLL_MS"] = "100"
        wenv["ASYNC_JOB_SWEEP_SEC"] = "1"
        wenv["JOB_QUEUE_CONSUMER_ENABLED"] = "true"
        worker = subprocess.Popen([RUST_BIN, "--mode", "worker"], cwd=fake_repo, env=wenv,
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
                raise AssertionError(f"CLI failed ({args}): rc={p.returncode}\nstdout={p.stdout[-1200:]}\nstderr={p.stderr[-1800:]}")
            if not expect_ok:
                return p
            if parse_json:
                try:
                    return json.loads(p.stdout)
                except Exception as e:
                    raise AssertionError(f"CLI non-JSON output for {args}: {e}\n{p.stdout[:1200]}")
            return p.stdout

        # ---- global flags ----
        ver = cli("--version")
        assert ver.get("version")
        help_p = subprocess.run(["node", CLI, "--help"], cwd=ROOT, env=cli_env,
                                capture_output=True, text=True, timeout=30)
        assert help_p.returncode == 0 and "omnidesk" in help_p.stdout

        # ---- auth profiles / pairing approved / device revoke / logout / upgrade ----
        assert cli("auth", "profiles")["defaultProfile"] == "default"
        assert cli("auth", "status")["authenticated"] is True
        cli("auth", "devices")

        login_env = dict(cli_env)
        login_proc = subprocess.Popen(
            ["node", CLI, "auth", "login", "--profile", "paired",
             "--server", f"http://127.0.0.1:{PORT}", "--web-url", "https://console.example.test",
             "--name", "CLI Pair Device", "--scopes", "read,ops:write,web:deploy,auth:admin", "--json"],
            cwd=ROOT, env=login_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        started_line = None
        deadline = time.time() + 15
        while time.time() < deadline:
            line = login_proc.stderr.readline()
            if not line:
                break
            try:
                ev = json.loads(line.strip())
                if ev.get("event") == "pair_started":
                    started_line = ev
                    break
            except Exception:
                pass
        assert started_line and started_line.get("code"), "auth login did not emit pair_started"
        pair_code = started_line["code"]
        pending = cli("auth", "pair-pending")
        assert any(it.get("code") == pair_code for it in pending.get("items", [])), pending
        approved = cli("auth", "pair-approve", pair_code)
        assert approved.get("ok") is not False, approved
        out, err = login_proc.communicate(timeout=20)
        assert login_proc.returncode == 0, (login_proc.returncode, out, err)
        login_res = json.loads(out)
        paired_device = login_res.get("deviceId")
        assert paired_device, login_res
        assert any(p["name"] == "paired" for p in cli("auth", "profiles")["profiles"])
        cli("auth", "use", "paired")
        st_paired = cli("auth", "status")
        assert st_paired["profile"] == "paired" and st_paired["authenticated"] is True
        cli("auth", "use", "default")
        cli("auth", "revoke", paired_device)
        cli("auth", "logout", "--profile", "paired")
        assert not any(p["name"] == "paired" for p in cli("auth", "profiles")["profiles"])

        # rejected pairing flow
        rej_proc = subprocess.Popen(
            ["node", CLI, "auth", "login", "--profile", "rejected",
             "--server", f"http://127.0.0.1:{PORT}", "--name", "CLI Reject Device", "--json"],
            cwd=ROOT, env=cli_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        rej_code = None
        deadline = time.time() + 15
        while time.time() < deadline:
            line = rej_proc.stderr.readline()
            if not line:
                break
            try:
                ev = json.loads(line.strip())
                if ev.get("event") == "pair_started":
                    rej_code = ev["code"]
                    break
            except Exception:
                pass
        assert rej_code
        assert any(it.get("code") == rej_code for it in cli("auth", "pair-pending").get("items", []))
        cli("auth", "pair-reject", rej_code)
        rej_out, rej_err = rej_proc.communicate(timeout=20)
        assert rej_proc.returncode != 0, (rej_out, rej_err)
        cli("auth", "logout", "--profile", "rejected")

        # password change via CLI on a dedicated user/profile
        user_pwd = cli("users", "create", "--username", "clipwd", "--name", "CLI改密",
                       "--password", "OldPassw0rd!1", "--role", "ops")
        pwd_uid = user_pwd["item"]["id"]
        pwd_tok = sign_jwt(pwd_uid, "clipwd", "ops", "CLI改密")
        cred_file = os.path.join(home, ".omnidesk", "credentials.json")
        store = json.load(open(cred_file))
        store["profiles"]["pwduser"] = {
            "serverUrl": f"http://127.0.0.1:{PORT}", "webUrl": "https://console.example.test",
            "token": pwd_tok, "deviceId": "pwd-device", "deviceName": "pwd user",
            "scopes": ["read", "ops:write"], "savedAt": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()),
        }
        json.dump(store, open(cred_file, "w"))
        cli("auth", "use", "pwduser")
        pwd_res = cli("auth", "password", "--current", "OldPassw0rd!1", "--new", "NewPassw0rd!2")
        assert pwd_res.get("ok") is True, pwd_res
        cli("auth", "use", "default")
        # new password works against /auth/login
        req = urllib.request.Request(
            f"http://127.0.0.1:{PORT}/api/v1/auth/login",
            data=json.dumps({"username": "clipwd", "password": "NewPassw0rd!2"}).encode(),
            headers={"Content-Type": "application/json"}, method="POST",
        )
        with urllib.request.urlopen(req, timeout=10) as r:
            assert r.status == 201
        cli("users", "delete", pwd_uid)

        # upgrade-skill (writes only into temporary HOME)
        up_skill = cli("auth", "upgrade-skill", "--target", "claude", timeout=60)
        assert up_skill.get("ok") is True
        assert os.path.exists(os.path.join(home, ".claude", "skills", "omnidesk-admin", "SKILL.md"))

        # ---- health / dashboard ----
        h = cli("health")
        assert h.get("status") == "ok" or h.get("ok") is True, h
        assert isinstance(cli("dashboard", "--range", "7d", "--site", CORP_ID), dict)

        # ---- sites + faq-config + domains ----
        sites = cli("sites", "list")
        assert len(sites.get("items", [])) >= 4
        assert cli("sites", "get", CORP_ID)["item"]["id"] == CORP_ID
        diag = cli("sites", "diagnostics", CORP_ID)
        assert diag["siteId"] == CORP_ID
        assert "faqConfig" in cli("sites", "faq-config", "get", CORP_ID)
        site = cli("sites", "create", "--name", "CLI全量站点", "--domain", "cli-full.example.com",
                   "--color", "#112233", "--chat-mode", "service", "--brand-title", "CLI全量",
                   "--welcome", "欢迎", "--kb-scope", "site")
        sid = site["item"]["id"]
        json_file = os.path.join(home, "site-patch.json")
        json.dump({"themeJson": {"position": "bottom-right"}}, open(json_file, "w"))
        upd = cli("sites", "update", sid, "--json-file", json_file, "--name", "CLI全量站点改",
                  "--status", "active", "--domains", "a.example.com,b.example.com",
                  "--short-name", "全量", "--color", "#445566", "--position", "bottom-left",
                  "--brand-title", "全量改", "--welcome", "欢迎改", "--kb-scope", "all",
                  "--host-style", "floating", "--quick-prompts", "问一,问二",
                  "--hmac-enabled", "true", "--spa-tracking", "true",
                  "--persona-name", "小全", "--persona-title", "顾问", "--value-hook", "免费诊断",
                  "--sla-text", "5分钟回电", "--lead-timing", "after_reply",
                  "--system-prompt", "你是顾问", "--intent-keywords", "报价,部署",
                  "--persist-history", "true", "--show-citations", "true")
        assert upd["item"]["name"] == "CLI全量站点改"
        fc_set = cli("sites", "faq-config", "set", sid, "--faq-enabled", "true",
                     "--portal-enabled", "true", "--disabled-action", "not_found",
                     "--redirect-url", "https://help.example.com", "--redirect-status", "302",
                     "--preserve-path", "true", "--allow-default-path", "true",
                     "--force-primary", "false", "--include-global", "true",
                     "--embed-widget", "true", "--seo-index", "true", "--page-size", "20",
                     "--theme", "default", "--portal-title", "CLI 帮助中心",
                     "--portal-subtitle", "全量回归", "--home-url", "https://example.com",
                     "--logo-url", "", "--favicon-url", "", "--footer-text", "CLI Footer",
                     "--seo-description", "CLI SEO", "--custom-css", "body{--x:1}",
                     "--header-links-json", '[{"label":"官网","url":"https://example.com"}]')
        assert isinstance(fc_set, dict)
        dom = cli("sites", "domains", "add", sid, "--domain", "help.cli-full.example.com",
                  "--primary", "true", "--protocol", "https", "--record-type", "CNAME")
        dom_id = dom["item"]["id"]
        cli("sites", "domains", "list", sid)
        cli("sites", "domains", "verify", sid, dom_id)
        cli("sites", "domains", "set-primary", sid, dom_id)
        cli("sites", "domains", "delete", sid, dom_id)
        cli("sites", "rotate-secret", sid)
        cli("sites", "delete", sid)
        cli("sites", "demo-init")
        cli("sites", "demo-clear")

        # ---- conversations ----
        conv = cli("conversations", "list", "--status", "all", "--site", CORP_ID)
        conv_id = psql(f"SELECT id FROM conversations WHERE site_id='{CORP_ID}' ORDER BY created_at LIMIT 1")
        assert cli("conversations", "get", conv_id).get("item", {}).get("id") == conv_id
        cli("conversations", "reply", conv_id, "--content", "CLI 全量回复")
        cli("conversations", "note", conv_id, "--content", "CLI 全量备注")
        cli("conversations", "takeover", conv_id)
        cli("conversations", "handback", conv_id)
        cli("conversations", "copilot", conv_id)
        cli("conversations", "analyze", conv_id)
        cli("conversations", "resolve", conv_id)

        # ---- leads ----
        cli("leads", "parse-preview", "--raw-text", "我是王五，电话 13800138000，想了解报价")
        lead = cli("leads", "create", "--site", CORP_ID, "--phone", "13812345678",
                   "--name", "CLI全量客户", "--company", "全量公司", "--wechat", "wx123",
                   "--email", "cli@example.com", "--city", "上海", "--budget", "50万",
                   "--intent-summary", "私有化部署", "--notes", "初始备注", "--source-url", "https://x.test")
        lead_id = lead["item"]["id"]
        cli("leads", "get", lead_id)
        cli("leads", "update", lead_id, "--status", "qualified", "--intent", "A", "--owner", "顾问A",
            "--notes", "CLI 跟进", "--phone", "13812345679", "--wechat", "wx456",
            "--name", "CLI全量客户改", "--company", "全量公司改", "--email", "cli2@example.com",
            "--city", "北京", "--budget", "80万", "--intent-summary", "升级意向",
            "--clean-status", "cleaned", "--score", "88", "--tags", "高意向,私有化",
            "--next-follow-up", "2026-12-31T10:00:00.000Z")
        cli("leads", "clean", lead_id)
        cli("leads", "batch-clean", "--site", CORP_ID, "--ids", lead_id, "--only-pending", "false")
        cli("leads", "list", "--site", CORP_ID, "--status", "qualified", "--intent", "A",
            "--clean-status", "cleaned", "--channel", "manual", "--q", "CLI")
        out_csv = os.path.join(home, "leads.csv")
        cli("leads", "export", "--site", CORP_ID, "--out", out_csv)
        assert os.path.exists(out_csv) and os.path.getsize(out_csv) > 10
        cli("leads", "delete", lead_id)

        # ---- keywords ----
        kw = cli("keywords", "create", "--keyword", "CLI全量关键词", "--site", CORP_ID,
                 "--priority", "high", "--category", "产品能力", "--synonyms", "全量词,测试词",
                 "--intent-hint", "关注全量")
        kid = kw["item"]["id"]
        kw_file = os.path.join(home, "kw.txt")
        open(kw_file, "w").write("CLI文件词一\nCLI文件词二\n")
        cli("keywords", "batch-create", "--file", kw_file, "--category", "业务场景")
        cli("keywords", "update", kid, "--keyword", "CLI全量关键词改", "--category", "产品能力",
            "--priority", "low", "--intent-hint", "改", "--enabled", "false",
            "--synonyms", "词A,词B", "--site", "global")
        cli("keywords", "list", "--site", CORP_ID, "--scope-mode", "effective", "--category", "产品能力",
            "--priority", "low", "--coverage", "all", "--q", "CLI")
        cli("keywords", "delete", kid)

        # ---- knowledge ----
        cli("knowledge", "list")
        ksrc = cli("knowledge", "create", "--title", "CLI全量知识",
                   "--content", "# CLI 全量文档\n\nCLI 全量测试知识内容。", "--sites", CORP_ID,
                   "--audience", "public")
        ksid = ksrc["item"]["id"]
        cli("knowledge", "scope", ksid, "--sites", f"{CORP_ID},{SHOP_ID}")
        cli("knowledge", "sync", ksid)
        rej = cli("knowledge", "reindex", "--source", ksid, "--wait", timeout=180)
        assert rej.get("status") == "succeeded" or rej.get("job", {}).get("status") == "succeeded", rej
        assert isinstance(cli("knowledge", "search", "CLI 全量测试知识内容", "--site", CORP_ID), dict)
        up_file = os.path.join(home, "cli-full-upload.md")
        open(up_file, "w").write("# CLI 上传\n\n全量回归上传内容。")
        kup = cli("knowledge", "upload", up_file, "--title", "CLI全量上传", "--site", CORP_ID)
        cli("knowledge", "delete", kup["item"]["id"])
        cli("knowledge", "delete", ksid)

        # ---- FAQs + config + generation + revisions ----
        cli("faqs", "config", "get")
        cli("faqs", "config", "set", "--module-enabled", "true", "--hide-menu", "false",
            "--portal-enabled", "true", "--global-hub", "true", "--disabled-action", "not_found",
            "--redirect-url", "https://help.example.com", "--redirect-status", "302",
            "--cname-target", "help.example.com", "--default-theme", "default",
            "--auto-trigger", "true", "--auto-publish", "false", "--auto-confidence", "0.85",
            "--require-review", "true", "--dup-threshold", "0.8", "--sync-kb", "true")
        faq = cli("faqs", "create", "--question", "CLI全量 FAQ 问题？", "--answer", "CLI全量 FAQ 完整回答。",
                  "--slug", "cli-full-faq", "--site", CORP_ID, "--summary", "摘要",
                  "--category", "常见问题", "--keywords", "全量,回归", "--audience", "public")
        fid = faq["item"]["id"]
        cli("faqs", "get", fid)
        cli("faqs", "update", fid, "--question", "CLI全量 FAQ 问题更新？", "--answer", "CLI全量 FAQ 更新回答。",
            "--summary", "新摘要", "--category", "常见问题", "--slug", "cli-full-faq",
            "--audience", "public", "--change-summary", "CLI 更新")
        md_out = os.path.join(home, "faq-full.md")
        cli("faqs", "export", fid, "--format", "md", "--out", md_out)
        assert os.path.exists(md_out) and os.path.getsize(md_out) > 5
        # seed pending revisions and exercise approve / reject / rollback
        rev_ok = psql_id(
            "INSERT INTO faq_revisions (tenant_id, faq_id, version, action, trigger_source, change_summary, "
            "prev_question, prev_answer_md, new_question, new_answer_md, status, created_by) VALUES "
            f"('{TENANT}', '{fid}', 2, 'manual_edit', 'manual', 'CLI 审批通过', '旧问题', '旧回答', "
            "'CLI全量 FAQ 问题更新？', 'CLI全量 FAQ 更新回答。', 'pending_approval', 'cli-test') RETURNING id")
        rev_rej = psql_id(
            "INSERT INTO faq_revisions (tenant_id, faq_id, version, action, trigger_source, change_summary, "
            "prev_question, prev_answer_md, new_question, new_answer_md, status, created_by) VALUES "
            f"('{TENANT}', '{fid}', 3, 'manual_edit', 'manual', 'CLI 审批驳回', '旧问题', '旧回答', "
            "'驳回问题', '驳回回答', 'pending_approval', 'cli-test') RETURNING id")
        cli("faqs", "reviews", "--site", CORP_ID)
        cli("faqs", "revision", fid, rev_ok, "--action", "approve")
        cli("faqs", "revision", fid, rev_rej, "--action", "reject")
        cli("faqs", "revision", fid, rev_ok, "--action", "rollback")
        cli("faqs", "publish", fid)
        cli("faqs", "archive", fid)
        kw_tmp = cli("keywords", "create", "--keyword", "CLI生成词", "--site", CORP_ID)
        kw_tmp_id = kw_tmp["item"]["id"]
        cli("faqs", "generate", "--question", "如何开具全量发票？", "--site", CORP_ID)
        cli("faqs", "generate", "--conversation", conv_id)
        cli("faqs", "generate", "--keyword", kw_tmp_id)
        cli("faqs", "batch-generate", "--limit", "1", "--site", CORP_ID)
        cli("keywords", "delete", kw_tmp_id)
        cli("faqs", "list", "--site", CORP_ID, "--scope-mode", "effective", "--status", "published",
            "--audience", "public", "--q", "CLI")
        cli("faqs", "delete", fid)

        # ---- FAQ candidates ----
        cli("faq", "list", "--status", "draft", "--site", CORP_ID)
        seed_src = psql(
            "SELECT source_id FROM knowledge_chunks WHERE source_id IN "
            "(SELECT id FROM knowledge_sources WHERE type != 'faq' ORDER BY created_at LIMIT 3) "
            "GROUP BY source_id ORDER BY count(*) DESC LIMIT 1")
        cli("faq", "generate", "--source", seed_src, "--count", "1", "--wait", timeout=180)
        cli("faq", "mine", "--days", "30", "--site", CORP_ID, "--max", "1", "--wait", timeout=180)
        cand_ids = []
        for i in range(4):
            cid = psql_id(
                "INSERT INTO faq_candidates (tenant_id, site_ids, audience, question, similar_questions_json, "
                "answer, origin_type, status) VALUES "
                f"('{TENANT}', ARRAY['{CORP_ID}'::uuid], 'public', 'CLI候选问题{i}？', '[]'::jsonb, "
                f"'CLI候选答案{i}', 'manual', 'draft') RETURNING id")
            cand_ids.append(cid)
        cli("faq", "update", cand_ids[0], "--question", "CLI候选问题0改？", "--answer", "CLI候选答案0改",
            "--audience", "public")
        cli("faq", "approve", cand_ids[0])
        cli("faq", "reject", cand_ids[1])
        cli("faq", "approve", cand_ids[2])
        cli("faq", "publish", cand_ids[2])
        cli("faq", "batch-publish", "--ids", cand_ids[3], "--site", CORP_ID)
        cli("faq", "delete", cand_ids[0])
        cli("faq", "delete", cand_ids[1])
        cli("faq", "delete", cand_ids[2])
        cli("faq", "delete", cand_ids[3])

        # ---- AI providers / routes / policy / usage ----
        cli("ai", "providers", "list")
        prov = cli("ai", "providers", "create", "--name", "CLI Full Provider",
                   "--base-url", f"http://127.0.0.1:{MOCK_PORT}/v1", "--api-key", "sk-full-test",
                   "--models", "mock-chat:chat,mock-embed:embedding", "--type", "openai_compatible",
                   "--timeout", "10000", "--max-retries", "1")
        prov_id = prov["item"]["id"]
        cli("ai", "providers", "update", prov_id, "--name", "CLI Full Provider 改",
            "--base-url", f"http://127.0.0.1:{MOCK_PORT}/v1", "--api-key", "sk-full-test-2",
            "--enabled", "true", "--timeout", "12000", "--max-retries", "0",
            "--models", "mock-chat:chat")
        cli("ai", "providers", "fetch-models", prov_id)
        cli("ai", "providers", "test", prov_id, "--model", "mock-chat")
        cli("ai", "routes", "get")
        cli("ai", "routes", "get", "--site", CORP_ID)
        cli("ai", "routes", "set", "--scene", "chat_reply", "--provider", prov_id,
            "--model", "mock-chat", "--site", CORP_ID, "--temperature", "0.2",
            "--max-tokens", "512", "--timeout", "10000", "--enabled", "true",
            "--daily-token-limit", "100000")
        cli("ai", "routes", "reset", "chat_reply", "--site", CORP_ID)
        cli("ai", "providers", "delete", prov_id)
        cli("ai", "policy", "get")
        cli("ai", "policy", "set", "--router-model", "mock-chat", "--reasoner-model", "mock-chat",
            "--confidence", "75", "--refund-cap", "500", "--supervisor", "true")
        cli("ai", "usage", "--range", "30d", "--site", CORP_ID)

        # ---- procedures / connectors ----
        cli("procedures", "list", "--site", CORP_ID)
        steps_file = os.path.join(home, "steps.md")
        open(steps_file, "w").write("1. 第一步\n2. 第二步")
        proc = cli("procedures", "create", "--name", "CLI全量流程", "--trigger", "CLI触发",
                   "--steps-file", steps_file, "--site", CORP_ID, "--guardrail", "需审核",
                   "--require-auth", "true", "--tools", "order_query")
        pid = proc["item"]["id"]
        cli("procedures", "update", pid, "--name", "CLI全量流程改", "--trigger", "CLI触发改",
            "--steps", "1. 新步骤", "--guardrail", "新护栏", "--require-auth", "false",
            "--enabled", "true", "--sites", CORP_ID)
        cli("procedures", "toggle", pid)
        cli("procedures", "delete", pid)
        cli("connectors", "list", "--site", CORP_ID)
        conn = cli("connectors", "create", "--name", "CLI全量连接器", "--type", "rest",
                   "--endpoint", f"http://127.0.0.1:{MOCK_PORT}/hook", "--auth-config", "API Key",
                   "--desc", "全量连接器", "--timeout", "5000", "--site", CORP_ID)
        cid = conn["item"]["id"]
        cli("connectors", "update", cid, "--name", "CLI全量连接器改",
            "--endpoint", f"http://127.0.0.1:{MOCK_PORT}/hook", "--auth-config", "Bearer",
            "--desc", "改", "--timeout", "6000", "--enabled", "true", "--sites", CORP_ID)
        ctest = cli("connectors", "test", cid)
        assert ctest.get("ok") is True, ctest
        cli("connectors", "delete", cid)

        # ---- QA / jobs / audit ----
        cli("qa", "list", "--site", CORP_ID)
        cli("qa", "summary", "--site", CORP_ID)
        cli("qa", "gaps", "--site", CORP_ID)
        qrun = cli("qa", "run", "--limit", "1", "--site", CORP_ID, "--wait", timeout=180)
        assert qrun.get("status") == "succeeded" or qrun.get("job", {}).get("status") == "succeeded", qrun
        qjob = cli("qa", "run", "--limit", "1")  # enqueue without wait, then jobs watch
        qjob_id = qjob["job"]["id"]
        watched = cli("jobs", "watch", qjob_id, timeout=60)
        assert watched.get("status") == "succeeded", watched
        jobs = cli("jobs", "list")
        assert jobs.get("items")
        cli("jobs", "get", jobs["items"][0]["id"])
        cli("audit", "list", "--limit", "5")

        # ---- users ----
        cli("users", "list")
        user = cli("users", "create", "--username", "clifulluser", "--name", "CLI全量用户",
                   "--password", "Passw0rd!123", "--role", "agent")
        uid = user["item"]["id"]
        cli("users", "update", uid, "--role", "ops", "--name", "CLI全量用户改")
        cli("users", "reset-password", uid, "--password", "NewPassw0rd!123")
        cli("users", "logs", admin_id)
        cli("users", "delete", uid)

        # ---- web releases (console/widget/faq-portal) ----
        cli("web", "releases")
        cli("web", "current")
        bundle_dir = os.path.join(home, "bundle1")
        os.makedirs(bundle_dir, exist_ok=True)
        open(os.path.join(bundle_dir, "index.html"), "w").write("<html><body>CLI full console v1</body></html>")
        bstat = cli("web", "build", "--target", "console", "--dir", bundle_dir)
        assert bstat.get("ok") is True and bstat.get("fileCount") == 1
        dry = cli("web", "deploy", "--target", "console", "--dir", bundle_dir, "--note", "dry", "--dry-run")
        assert dry.get("dryRun") is True
        dep1 = cli("web", "deploy", "--target", "console", "--dir", bundle_dir, "--note", "CLI full v1", timeout=180)
        rel1 = dep1["release"]["releaseNo"]
        assert dep1.get("liveVerified") is False  # API-only test has no Nginx static root
        open(os.path.join(bundle_dir, "assets"), "w")  # not used; keep dir clean
        os.remove(os.path.join(bundle_dir, "assets"))
        os.makedirs(os.path.join(bundle_dir, "assets"), exist_ok=True)
        open(os.path.join(bundle_dir, "assets", "app.js"), "w").write("console.log('v2');")
        open(os.path.join(bundle_dir, "index.html"), "w").write("<html><body>CLI full console v2</body></html>")
        cli("web", "deploy", "--target", "console", "--dir", bundle_dir, "--note", "CLI full v2", timeout=180)
        cli("web", "current")
        cli("web", "rollback", rel1)
        cli("web", "releases", "--target", "console")
        pull_dir = os.path.join(home, "web-pull")
        cli("web", "pull", "--target", "console", "--out", pull_dir)
        assert os.path.exists(os.path.join(pull_dir, "index.html"))
        widget_dir = os.path.join(home, "widget1")
        os.makedirs(widget_dir, exist_ok=True)
        open(os.path.join(widget_dir, "omnidesk.js"), "w").write("window.__CLI_FULL__=1;")
        cli("web", "deploy", "--target", "widget", "--dir", widget_dir, "--note", "CLI widget", timeout=180)
        cli("web", "releases", "--target", "widget")
        cli("web", "pull", "--target", "widget", "--out", os.path.join(home, "widget-pull"))
        faq_theme_src = os.path.join(ROOT, "apps", "faq-portal", "themes", "default")
        cli("web", "deploy", "--target", "faq-portal", "--theme", "default", "--dir", faq_theme_src,
            "--note", "CLI faq theme", timeout=180)
        cli("web", "releases", "--target", "faq-portal", "--theme", "default")
        faq_pull = os.path.join(home, "faq-pull")
        cli("web", "pull", "--target", "faq-portal", "--theme", "default", "--out", faq_pull)
        assert os.path.exists(os.path.join(faq_pull, "layout.hbs"))

        # ---- faq-portal themes / pull / preview (remote + mock) ----
        cli("faq-portal", "themes")
        theme_out = os.path.join(home, "faq-theme")
        cli("faq-portal", "pull", "--theme", "default", "--out", theme_out)
        assert os.path.exists(os.path.join(theme_out, "layout.hbs"))
        for port, extra in ((4176, []), (4177, ["--mock"])):
            prev = subprocess.Popen(
                ["node", CLI, "faq-portal", "preview", "--dir", theme_out, "--theme", "default",
                 "--port", str(port), *extra],
                cwd=ROOT, env=cli_env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            )
            preview_procs.append(prev)
            deadline = time.time() + 20
            body = ""
            while time.time() < deadline:
                try:
                    body = urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=2).read().decode()
                    if "<html" in body.lower():
                        break
                except Exception:
                    time.sleep(0.2)
            assert "<html" in body.lower(), f"faq-portal preview port {port} failed"
            html_list = urllib.request.urlopen(f"http://127.0.0.1:{port}/list", timeout=3).read().decode()
            assert "<html" in html_list.lower()
            prev.terminate()
            prev.wait(timeout=5)

        # ---- system status / pull / deploy / releases / rollback ----
        cli("system", "status")
        cli("system", "releases")
        src_out = os.path.join(home, "sys-src")
        cli("system", "pull", "--out", src_out, timeout=180)
        assert os.path.exists(os.path.join(src_out, "README.md")), os.listdir(src_out)[:10]
        sys_dep = cli("system", "deploy", "--dir", fake_src, "--note", "CLI full system update",
                      "--with-web", "false", "--restart", "false", "--skip-typecheck", timeout=120)
        assert sys_dep.get("ok") is True, sys_dep
        assert sys_dep.get("restarting") is False and sys_dep.get("restartStrategy") == "skipped", sys_dep
        rel_sys = sys_dep["release"]["releaseNo"]
        assert open(BUILD_LOG).read().strip() == "build"
        rels = cli("system", "releases")
        assert any(r.get("releaseNo") == rel_sys for r in rels.get("items", [])), rels
        st_after = cli("system", "status")
        assert st_after["activeSystemRelease"]["releaseNo"] == rel_sys, st_after
        rb = cli("system", "rollback", rel_sys, "--with-web", "false", "--restart", "false", timeout=60)
        assert rb.get("ok") is True and rb.get("activeReleaseNo") == rel_sys, rb
        assert open(BUILD_LOG).read().strip() == "build", "system rollback should reuse installed binary"

        print(f"CLI FULL COMMAND REGRESSION: ALL PASS ({count} CLI invocations)")
    finally:
        for p in preview_procs:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=4)
                except Exception:
                    p.kill()
        for p in (server, worker):
            if p and p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=4)
                except Exception:
                    p.kill()
        for f in (logf, wlogf):
            try:
                f.close()
            except Exception:
                pass
        shutil.rmtree(home, ignore_errors=True)
        shutil.rmtree(fake_repo, ignore_errors=True)
        shutil.rmtree(fake_src, ignore_errors=True)


if __name__ == "__main__":
    main()
