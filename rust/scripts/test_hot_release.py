#!/usr/bin/env python3
"""E2E test for task 4.5: zero-downtime hot release.

Covers:
- Frontend static hot release (console/widget/faq-portal) shared by two live Rust
  instances + a cold third instance that materializes active releases from storage
- FAQ portal SSR picks up the newly released Handlebars theme on every instance
- Fast rollback to a previous release on all instances
- Supervisor blue/green system deploy (build new binary -> SO_REUSEPORT slot switch)
  with an in-flight SSE chat stream and an in-flight async worker job surviving
- Second deploy + instant binary rollback (no rebuild) with slot/pid switch
"""
import base64
import hashlib
import hmac
import http.client
import json
import os
import shutil
import signal
import subprocess
import tarfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
DB = "omnidesk_hot_release_rust"
REDIS_DB = "7"
TENANT = "11111111-1111-4111-8111-111111111111"
PORT_A, PORT_B, PORT_C = 3160, 3161, 3162
SUP_PORT, SUP_CTRL = 3170, 3171
MOCK_PORT = 18235

FAKE_REPO = "/tmp/omnidesk-hot-repo"
REL_DIR = "/tmp/omnidesk-hot-releases"
REL_COLD = "/tmp/omnidesk-hot-releases-cold"
STORE_DIR = "/tmp/omnidesk-hot-storage"
BUILD_LOG = "/tmp/omnidesk-hot-build.log"

VALS = {}
for line in open(os.path.join(ROOT, ".env")):
    line = line.strip()
    if line and not line.startswith("#") and "=" in line:
        k, v = line.split("=", 1)
        VALS[k.strip()] = v.strip()


class MockState:
    def __init__(self):
        self.lock = threading.Lock()
        self.stream_calls = 0
        self.nonstream_calls = 0
        self.stream_delay = 4.0
        self.nonstream_delay = 3.0


MOCK = MockState()


class MockAi(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _send_json(self, code, obj):
        raw = json.dumps(obj, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)
        self.close_connection = True

    def do_POST(self):
        ln = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(ln)
        body = json.loads(raw or b"{}")
        if self.path.endswith("/chat/completions"):
            if body.get("stream"):
                with MOCK.lock:
                    MOCK.stream_calls += 1
                    delay = MOCK.stream_delay
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                pieces = ["支持私有化部署，", "我们提供 Docker / Kubernetes 交付。"]
                for i, piece in enumerate(pieces):
                    payload = json.dumps({"choices": [{"delta": {"content": piece}}]}, ensure_ascii=False)
                    self.wfile.write(f"data: {payload}\n\n".encode())
                    self.wfile.flush()
                    if i < len(pieces) - 1:
                        time.sleep(delay)
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            with MOCK.lock:
                MOCK.nonstream_calls += 1
                ndelay = MOCK.nonstream_delay
            time.sleep(ndelay)
            content = json.dumps({"items": [{
                "question": "热发布期间生成的 FAQ ？",
                "similarQuestions": ["热发布任务问题"],
                "answer": "热发布升级期间异步任务完整执行且仅执行一次。",
            }]}, ensure_ascii=False)
            self._send_json(200, {
                "id": "chatcmpl-hot", "object": "chat.completion", "created": 1700000000,
                "model": body.get("model", "mock-chat"),
                "choices": [{"index": 0, "message": {"role": "assistant", "content": content},
                             "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10},
            })
        elif self.path.endswith("/models"):
            self._send_json(200, {"object": "list", "data": [{"id": "mock-chat", "object": "model"}]})
        elif self.path.endswith("/embeddings"):
            inputs = body.get("input", [])
            if isinstance(inputs, str):
                inputs = [inputs]
            self._send_json(200, {
                "object": "list",
                "data": [{"object": "embedding", "index": i, "embedding": [0.01] * 1536}
                         for i in range(len(inputs))],
                "model": "mock-embed",
                "usage": {"prompt_tokens": 1, "total_tokens": 1},
            })
        else:
            self._send_json(404, {"error": "not found"})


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


def base_env():
    env = os.environ.copy()
    env.update(VALS)
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    rb = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + DB
    env["REDIS_URL"] = rb + "/" + REDIS_DB
    env["STORAGE_DIR"] = STORE_DIR
    env["RELEASES_DIR"] = REL_DIR
    env["API_HOST"] = "127.0.0.1"
    env["PUBLIC_API_URL"] = "https://api.example.test"
    env["PUBLIC_WEB_URL"] = "https://console.example.test"
    env["SWAGGER_ENABLED"] = "false"
    env["SEED_DEMO_DATA"] = "false"
    env["AI_ENGINE_URL"] = "http://127.0.0.1:9"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env.pop("AUTH_DEV_BYPASS", None)
    return env


def http_req(port, method, path, body=None, headers=None, timeout=60):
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
        raw = r.read()
        hdrs = {k.lower(): v for k, v in r.headers.items()}
        try:
            parsed = json.loads(raw.decode() or "{}")
        except Exception:
            parsed = raw.decode(errors="replace")
        return r.status, parsed, hdrs
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            parsed = json.loads(raw.decode() or "{}")
        except Exception:
            parsed = raw.decode(errors="replace")
        return e.code, parsed, {k.lower(): v for k, v in e.headers.items()}


def multipart_body(fields, file_field, filename, file_bytes, content_type="application/gzip"):
    boundary = "----omnidesk-hot-" + hashlib.md5(str(time.time()).encode()).hexdigest()
    parts = []
    for k, v in fields.items():
        parts.append(f"--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n".encode())
    parts.append(
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{filename}\"\r\n"
        f"Content-Type: {content_type}\r\n\r\n".encode()
    )
    parts.append(file_bytes)
    parts.append(f"\r\n--{boundary}--\r\n".encode())
    return b"".join(parts), f"multipart/form-data; boundary={boundary}"


def make_tar_gz(files, mode=0o644):
    import io
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for name, content in files.items():
            data = content.encode() if isinstance(content, str) else content
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = mode
            info.mtime = int(time.time())
            tf.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def deploy_release(port, token, target, files, note, theme_key=None):
    bundle = make_tar_gz(files)
    sha = hashlib.sha256(bundle).hexdigest()
    fields = {"target": target, "note": note, "sha256": sha}
    if theme_key:
        fields["themeKey"] = theme_key
    body, ctype = multipart_body(fields, "bundle", f"{target}.tar.gz", bundle)
    st, res, _ = http_req(port, "POST", "/api/v1/releases/deploy", body=body,
                          headers={"Authorization": f"Bearer {token}", "Content-Type": ctype})
    assert st in (200, 201), (st, res)
    assert res.get("ok") is True, res
    return res["release"]["releaseNo"], res["release"]


def wait_health(port, timeout=30.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            st, _, _ = http_req(port, "GET", "/api/health", timeout=2)
            if st == 200:
                return
        except Exception:
            pass
        time.sleep(0.15)
    raise RuntimeError(f"port {port} not healthy")


def wait_until(fn, timeout=25.0, interval=0.1, desc="condition"):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = fn()
            if last:
                return last
        except Exception as exc:
            last = exc
        time.sleep(interval)
    raise AssertionError(f"timeout waiting for {desc} (last={last})")


def multipart_source_tar():
    return make_tar_gz({
        "package.json": json.dumps({"name": "omnidesk"}),
        "apps/api/package.json": json.dumps({"name": "@omnidesk/api"}),
        "rust/Cargo.toml": "[workspace]\nmembers = []\n",
    })


def deploy_system(port, token, note):
    bundle = multipart_source_tar()
    sha = hashlib.sha256(bundle).hexdigest()
    body, ctype = multipart_body(
        {"note": note, "sha256": sha, "withWeb": "false", "restart": "true"},
        "bundle", "system.tar.gz", bundle,
    )
    t0 = time.time()
    st, res, _ = http_req(port, "POST", "/api/v1/system/deploy", body=body,
                          headers={"Authorization": f"Bearer {token}", "Content-Type": ctype}, timeout=90)
    return st, res, time.time() - t0


def build_faq_theme_tar(marker):
    src = os.path.join(ROOT, "apps", "faq-portal", "themes", "default")
    files = {}
    for base, _, names in os.walk(src):
        for name in names:
            abs_path = os.path.join(base, name)
            rel = os.path.relpath(abs_path, src).replace(os.sep, "/")
            if rel == "release-meta.json":
                continue
            data = open(abs_path, "rb").read()
            if rel == "layout.hbs":
                data += f"\n<!-- {marker} -->\n".encode()
            files[rel] = data
    return files


def read_slots():
    p = os.path.join(REL_DIR, "system", "slots.json")
    for _ in range(50):
        if os.path.exists(p):
            try:
                return json.load(open(p))
            except Exception:
                pass
        time.sleep(0.1)
    raise RuntimeError("slots.json missing")


def main():
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_flush()
    for d in (FAKE_REPO, REL_DIR, REL_COLD, STORE_DIR):
        shutil.rmtree(d, ignore_errors=True)
    os.makedirs(os.path.join(FAKE_REPO, "apps", "api"), exist_ok=True)
    open(os.path.join(FAKE_REPO, "package.json"), "w").write('{"name":"fake-repo"}\n')
    open(os.path.join(FAKE_REPO, "apps", "api", "package.json"), "w").write('{"name":"@fake/api"}\n')
    open(os.path.join(FAKE_REPO, "docker-compose.yml"), "w").write("services: {}\n")
    os.makedirs(REL_DIR, exist_ok=True)
    os.makedirs(STORE_DIR, exist_ok=True)
    if os.path.exists(BUILD_LOG):
        os.remove(BUILD_LOG)

    mock_srv = ThreadingHTTPServer(("127.0.0.1", MOCK_PORT), MockAi)
    mock_srv.request_queue_size = 64
    threading.Thread(target=mock_srv.serve_forever, daemon=True).start()

    admin_id = psql("SELECT id FROM admin_users WHERE username='admin'")
    admin_name = psql("SELECT name FROM admin_users WHERE username='admin'")
    token = sign_jwt(admin_id, "admin", "super_admin", admin_name)

    procs = []
    logs = []

    def start(name, args, env, cwd=FAKE_REPO):
        log = open(f"/tmp/omnidesk-hot-{name}.log", "w")
        p = subprocess.Popen([RUST_BIN, *args], cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT)
        procs.append(p)
        logs.append(log)
        return p

    try:
        env_a = base_env(); env_a["API_PORT"] = str(PORT_A)
        env_b = base_env(); env_b["API_PORT"] = str(PORT_B)
        start("serve-a", ["--mode", "serve"], env_a)
        start("serve-b", ["--mode", "serve"], env_b)
        wait_health(PORT_A)
        wait_health(PORT_B)
        HOST_HDR = {"Host": "127.0.0.1:8788"}
        auth = {"Authorization": f"Bearer {token}"}

        print("=== T1 static hot release: console/widget/faq-portal shared across two instances ===")
        console_v1, _ = deploy_release(PORT_A, token, "console", {
            "index.html": "<html><body>console-v1</body></html>",
            "assets/app.js": "console.log('console-v1');",
        }, "console v1")
        widget_v1, _ = deploy_release(PORT_A, token, "widget", {
            "omnidesk.js": "window.__OMNIDESK_RELEASE__='widget-v1';",
            "chat-page.js": "console.log('chat-page-v1');",
            "chat-page.css": "body{color:#111}",
        }, "widget v1")
        faq_v1, _ = deploy_release(PORT_A, token, "faq-portal", build_faq_theme_tar("HOT-FAQ-V1"),
                                   "faq v1", theme_key="default")
        for port in (PORT_A, PORT_B):
            st, cur, _ = http_req(port, "GET", "/api/v1/releases/current", headers=auth)
            assert st == 200, (st, cur)
            active = cur["active"]
            assert active["console"]["releaseNo"] == console_v1, active
            assert active["widget"]["releaseNo"] == widget_v1, active
            assert active["faq-portal"]["default"]["releaseNo"] == faq_v1, active
            st, html, _ = http_req(port, "GET", "/faq", headers=HOST_HDR)
            assert st == 200 and "HOT-FAQ-V1" in html, (port, st, html[:200])
        st, html_a, _ = http_req(PORT_A, "GET", "/chat/sk_live_corp_9f2a", headers={"Host": "www.liekan.ai"})
        st_b, html_b, _ = http_req(PORT_B, "GET", "/chat/sk_live_corp_9f2a", headers={"Host": "www.liekan.ai"})
        assert st == st_b == 200 and html_a == html_b, (st, st_b)
        assert "widget-v1" in open(os.path.join(REL_DIR, "widget", "current", "omnidesk.js")).read()
        assert "console-v1" in open(os.path.join(REL_DIR, "console", "current", "index.html")).read()
        for port in (PORT_A, PORT_B):
            st, exp, _ = http_req(port, "GET", "/api/v1/releases/export?target=widget", headers=auth)
            assert st == 200 and len(exp) > 0
        print("  OK console/widget/faq-portal hot-deployed and visible on both instances")

        print("=== T2 cold instance materializes active releases from shared storage + SSR ===")
        env_c = base_env(); env_c["API_PORT"] = str(PORT_C); env_c["RELEASES_DIR"] = REL_COLD
        start("serve-c", ["--mode", "serve"], env_c)
        wait_health(PORT_C)
        st, cur, _ = http_req(PORT_C, "GET", "/api/v1/releases/current", headers=auth)
        assert st == 200 and cur["active"]["faq-portal"]["default"]["releaseNo"] == faq_v1, cur
        st, html, _ = http_req(PORT_C, "GET", "/faq", headers=HOST_HDR)
        assert st == 200 and "HOT-FAQ-V1" in html
        assert "widget-v1" in open(os.path.join(REL_COLD, "widget", "current", "omnidesk.js")).read()
        assert "console-v1" in open(os.path.join(REL_COLD, "console", "current", "index.html")).read()
        print("  OK cold instance synced console/widget/faq-portal from storage and rendered SSR")

        print("=== T3 release v2 + fast rollback to v1 on all instances ===")
        console_v2, _ = deploy_release(PORT_B, token, "console", {
            "index.html": "<html><body>console-v2</body></html>",
            "assets/app.js": "console.log('console-v2');",
        }, "console v2")
        widget_v2, _ = deploy_release(PORT_B, token, "widget", {
            "omnidesk.js": "window.__OMNIDESK_RELEASE__='widget-v2';",
            "chat-page.js": "console.log('chat-page-v2');",
            "chat-page.css": "body{color:#222}",
        }, "widget v2")
        faq_v2, _ = deploy_release(PORT_B, token, "faq-portal", build_faq_theme_tar("HOT-FAQ-V2"),
                                   "faq v2", theme_key="default")
        for port in (PORT_A, PORT_B, PORT_C):
            wait_until(lambda p=port: (
                http_req(p, "GET", "/faq", headers=HOST_HDR)[1].find("HOT-FAQ-V2") >= 0
                and "HOT-FAQ-V1" not in http_req(p, "GET", "/faq", headers=HOST_HDR)[1]
            ), timeout=8, desc=f"instance {port} converges to faq v2")
            st, cur, _ = http_req(port, "GET", "/api/v1/releases/current", headers=auth)
            assert cur["active"]["console"]["releaseNo"] == console_v2
            assert cur["active"]["widget"]["releaseNo"] == widget_v2
            assert cur["active"]["faq-portal"]["default"]["releaseNo"] == faq_v2
        for rel in (console_v1, widget_v1, faq_v1):
            t0 = time.time()
            st, res, _ = http_req(PORT_A, "POST", f"/api/v1/releases/{rel}/rollback", body={}, headers=auth)
            assert st in (200, 201) and res.get("ok") is True, (st, res)
            dt = time.time() - t0
            assert dt < 5.0, f"rollback too slow: {dt:.2f}s"
        for port in (PORT_A, PORT_B, PORT_C):
            wait_until(lambda p=port: (
                http_req(p, "GET", "/faq", headers=HOST_HDR)[1].find("HOT-FAQ-V1") >= 0
                and "HOT-FAQ-V2" not in http_req(p, "GET", "/faq", headers=HOST_HDR)[1]
            ), timeout=8, desc=f"instance {port} converges to faq v1")
            st, cur, _ = http_req(port, "GET", "/api/v1/releases/current", headers=auth)
            assert cur["active"]["console"]["releaseNo"] == console_v1
            assert cur["active"]["widget"]["releaseNo"] == widget_v1
            assert cur["active"]["faq-portal"]["default"]["releaseNo"] == faq_v1
        assert "widget-v1" in open(os.path.join(REL_DIR, "widget", "current", "omnidesk.js")).read()
        assert "console-v1" in open(os.path.join(REL_DIR, "console", "current", "index.html")).read()
        print("  OK all three targets rolled back to v1 in <5s and consistent on all instances")

        print("=== T4 supervisor blue/green deploy with in-flight SSE + async job ===")
        sup_env = base_env()
        sup_env["API_PORT"] = str(SUP_PORT)
        sup_env["OMNIDESK_SUPERVISOR_PORT"] = str(SUP_CTRL)
        sup_env["OMNIDESK_ROLLOUT_TIMEOUT_SEC"] = "25"
        sup_env["OMNIDESK_DRAIN_TIMEOUT_SEC"] = "30"
        sup_env["OMNIDESK_BUILT_BINARY_PATH"] = "rust/target/release/omnidesk-server"
        sup_env["OMNIDESK_SYSTEM_BUILD_CMD"] = (
            f"echo build >> {BUILD_LOG}; mkdir -p rust/target/release; cp '{RUST_BIN}' rust/target/release/omnidesk-server"
        )
        sup = start("supervisor", ["--mode", "supervisor"], sup_env)
        wait_health(SUP_PORT)
        wait_until(lambda: os.path.exists(os.path.join(REL_DIR, "system", "slots.json")), desc="slots state")
        slots0 = read_slots()
        old_pid = slots0["active"]["pid"]
        old_slot = slots0["active"]["slot"]
        st, sys0, _ = http_req(SUP_PORT, "GET", "/api/v1/system/status", headers=auth)
        assert st == 200 and sys0["restartStrategy"] == "supervisor_blue_green", sys0
        assert sys0["pid"] == old_pid

        # Configure mock provider + routes (chat_reply streaming, faq_generation job)
        st, prov, _ = http_req(SUP_PORT, "POST", "/api/v1/ai/providers", body={
            "name": "HotMock", "providerType": "openai_compatible",
            "baseUrl": f"http://127.0.0.1:{MOCK_PORT}/v1", "apiKey": "sk-hot",
            "models": [{"id": "mock-chat", "capabilities": ["chat"]}],
            "timeoutMs": 30000, "maxRetries": 0, "enabled": True,
        }, headers=auth)
        assert st in (200, 201), (st, prov)
        prov_id = prov["item"]["id"]
        for scene in ("chat_reply", "faq_generation"):
            st, route, _ = http_req(SUP_PORT, "PUT", f"/api/v1/ai/routes/{scene}", body={
                "siteId": None, "primaryProviderId": prov_id, "primaryModel": "mock-chat",
                "temperature": 0, "maxTokens": 512, "timeoutMs": 30000, "enabled": True,
            }, headers=auth)
            assert st == 200, (scene, st, route)

        # Start async worker on the same durable queue
        worker_env = base_env()
        worker_env.update({
            "ASYNC_JOB_STALE_SEC": "5", "ASYNC_JOB_HEARTBEAT_SEC": "1",
            "ASYNC_JOB_SWEEP_SEC": "1", "ASYNC_JOB_POLL_MS": "100",
            "JOB_QUEUE_CONSUMER_ENABLED": "true",
        })
        start("worker", ["--mode", "worker"], worker_env)

        seed_src = psql(
            "SELECT source_id FROM knowledge_chunks WHERE source_id IN "
            "(SELECT id FROM knowledge_sources WHERE type != 'faq' ORDER BY created_at LIMIT 3) "
            "GROUP BY source_id ORDER BY count(*) DESC LIMIT 1")
        base_cands = int(psql("SELECT COUNT(*) FROM faq_candidates"))
        with MOCK.lock:
            MOCK.stream_calls = 0
            MOCK.nonstream_calls = 0

        # Enqueue an async FAQ generation job (mock LLM non-stream delay 3s)
        st, job_res, _ = http_req(SUP_PORT, "POST", "/api/v1/faq/generate-from-source", body={
            "sourceId": seed_src, "count": 1,
        }, headers=auth)
        assert st in (200, 201), (st, job_res)
        job_id = job_res["job"]["id"]
        wait_until(lambda: MOCK.nonstream_calls >= 1, timeout=10, desc="worker calling LLM")

        # Start SSE chat stream on old child, trigger deploy after first delta
        sse = {"events": [], "status": None, "headers": None, "error": None}
        first_delta = threading.Event()

        def run_sse():
            try:
                body = json.dumps({
                    "siteKey": "sk_live_corp_9f2a",
                    "message": "你们支持私有化部署吗？",
                    "visitorUid": f"vu_hot_{int(time.time()*1000)}",
                    "currentUrl": "https://www.liekan.ai/pricing",
                    "entryChannel": "widget_embedded",
                }).encode()
                req = urllib.request.Request(
                    f"http://127.0.0.1:{SUP_PORT}/api/v1/widget/chat/stream", data=body, method="POST",
                    headers={"Content-Type": "application/json", "Origin": "https://www.liekan.ai",
                             "Host": "www.liekan.ai", "X-Forwarded-For": "10.0.0.31"},
                )
                resp = urllib.request.urlopen(req, timeout=40)
                sse["status"] = resp.status
                sse["headers"] = {k.lower(): v for k, v in resp.headers.items()}
                cur_event = None
                cur_data = []
                while True:
                    line = resp.readline()
                    if not line:
                        break
                    text = line.decode("utf-8").rstrip("\n")
                    if text == "":
                        if cur_event is not None:
                            ev = {"event": cur_event, "data": json.loads("\n".join(cur_data))}
                            sse["events"].append(ev)
                            if cur_event == "delta":
                                first_delta.set()
                        cur_event = None
                        cur_data = []
                    elif text.startswith("event:"):
                        cur_event = text[6:].strip()
                    elif text.startswith("data:"):
                        cur_data.append(text[5:].strip())
            except Exception as exc:
                sse["error"] = repr(exc)
                first_delta.set()

        sse_thread = threading.Thread(target=run_sse, daemon=True)
        sse_thread.start()
        assert first_delta.wait(timeout=10), "SSE stream did not emit first delta"
        assert sse["error"] is None, sse["error"]

        st, dep1, dt1 = deploy_system(SUP_PORT, token, "hot release blue/green v1")
        assert st in (200, 201) and dep1.get("ok") is True, (st, dep1)
        rel1 = dep1["release"]["releaseNo"]
        assert dep1["restarting"] is True and dep1["restartStrategy"] == "supervisor_blue_green", dep1
        assert open(BUILD_LOG).read().strip().splitlines() == ["build"]

        sse_thread.join(timeout=20)
        assert not sse_thread.is_alive(), "in-flight SSE did not finish"
        assert sse["error"] is None, sse["error"]
        assert sse["status"] == 200, sse["status"]
        names = [e["event"] for e in sse["events"]]
        assert names[0] == "meta" and names[-1] == "done" and names.count("delta") == 2, names
        done = sse["events"][-1]["data"]
        assert done["reply"] == "支持私有化部署，我们提供 Docker / Kubernetes 交付。", done
        print("  OK in-flight SSE finished intact across blue/green switch")

        # New active slot/pid and DB release consistent
        slots1 = read_slots()
        assert slots1["active"]["releaseNo"] == rel1, slots1
        assert slots1["active"]["slot"] != old_slot, slots1
        new_pid = slots1["active"]["pid"]
        assert new_pid != old_pid
        wait_until(lambda: subprocess.run(["kill", "-0", str(old_pid)], capture_output=True).returncode != 0,
                   timeout=15, desc="old slot drained/exited")
        st, sys1, _ = http_req(SUP_PORT, "GET", "/api/v1/system/status", headers=auth)
        assert st == 200 and sys1["activeSystemRelease"]["releaseNo"] == rel1, sys1
        assert sys1["pid"] == new_pid, (sys1.get("pid"), new_pid)
        print(f"  OK supervisor switched slot {old_slot}->{slots1['active']['slot']} pid {old_pid}->{new_pid}")

        # The async task survives and completes exactly once
        wait_until(lambda: psql(f"SELECT status FROM async_jobs WHERE id='{job_id}'") == "succeeded",
                   timeout=15, desc="in-flight async job success")
        cands_after = int(psql("SELECT COUNT(*) FROM faq_candidates"))
        assert cands_after == base_cands + 1, (base_cands, cands_after)
        assert MOCK.nonstream_calls == 1, MOCK.nonstream_calls
        print("  OK in-flight async job survived and completed once")

        print("=== T5 second deploy + instant rollback (no rebuild) ===")
        st, dep2, _ = deploy_system(SUP_PORT, token, "hot release blue/green v2")
        assert st in (200, 201) and dep2.get("ok") is True, (st, dep2)
        rel2 = dep2["release"]["releaseNo"]
        assert rel2 != rel1
        assert len(open(BUILD_LOG).read().strip().splitlines()) == 2
        slots2 = read_slots()
        assert slots2["active"]["releaseNo"] == rel2
        pid2 = slots2["active"]["pid"]
        slot2 = slots2["active"]["slot"]
        st, sys2, _ = http_req(SUP_PORT, "GET", "/api/v1/system/status", headers=auth)
        assert sys2["activeSystemRelease"]["releaseNo"] == rel2 and sys2["pid"] == pid2

        t0 = time.time()
        st, rb, _ = http_req(SUP_PORT, "POST", f"/api/v1/system/{rel1}/rollback",
                             body={"withWeb": False, "restart": True}, headers=auth, timeout=30)
        dt_rb = time.time() - t0
        assert st in (200, 201) and rb.get("ok") is True, (st, rb)
        assert rb["activeReleaseNo"] == rel1 and rb["restartStrategy"] == "supervisor_blue_green", rb
        assert dt_rb < 3.0, f"binary rollback took {dt_rb:.2f}s"
        assert len(open(BUILD_LOG).read().strip().splitlines()) == 2, "rollback must not rebuild"
        slots3 = read_slots()
        assert slots3["active"]["releaseNo"] == rel1 and slots3["active"]["pid"] != pid2
        assert slots3["active"]["slot"] != slot2
        st, sys3, _ = http_req(SUP_PORT, "GET", "/api/v1/system/status", headers=auth)
        assert st == 200 and sys3["activeSystemRelease"]["releaseNo"] == rel1, sys3
        assert sys3["pid"] == slots3["active"]["pid"]
        wait_until(lambda: subprocess.run(["kill", "-0", str(pid2)], capture_output=True).returncode != 0,
                   timeout=15, desc="rolled-back slot exited")
        print(f"  OK instant rollback to {rel1} in {dt_rb:.2f}s (no rebuild), slot {slot2}->{slots3['active']['slot']}")

        print("ALL HOT RELEASE TESTS PASSED")
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=4)
                except Exception:
                    p.kill()
        for log in logs:
            try:
                log.close()
            except Exception:
                pass
        for p in procs:
            if p.poll() is None:
                try:
                    p.kill()
                except Exception:
                    pass


if __name__ == "__main__":
    main()
