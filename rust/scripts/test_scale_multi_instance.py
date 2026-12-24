#!/usr/bin/env python3
"""Task 5.1: 1 -> N horizontal scaling stress test.

Verifies across 3 Rust serve instances + 2 durable queue workers sharing PG/Redis:
- 1->N scale-up (single instance baseline, then add instances/workers)
- WebSocket broadcast fan-out across instances (conversation:updated, joined-only
  message:new, lead:captured, worker job:updated)
- Durable queue: many jobs enqueued on different instances, consumed exactly once by
  multiple workers (LLM call count + candidate count)
- Cross-instance Redis rate limit (login 12/5min split across instances -> 13th 429)
- One-time handoff ticket: concurrent consumption across instances yields exactly one winner
"""
import asyncio
import base64
import concurrent.futures
import hashlib
import hmac
import json
import os
import re
import shutil
import subprocess
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import websockets

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
DB = "omnidesk_scale_rust"
REDIS_DB = "11"
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_ID = "22222222-2222-4222-8222-222222222201"
DOCS_SITE = "22222222-2222-4222-8222-222222222203"
PORTS = [3190, 3191, 3192]
MOCK_PORT = 18240

VALS = {}
for line in open(os.path.join(ROOT, ".env")):
    line = line.strip()
    if line and not line.startswith("#") and "=" in line:
        k, v = line.split("=", 1)
        VALS[k.strip()] = v.strip()


class MockState:
    def __init__(self):
        self.lock = threading.Lock()
        self.chat_calls = 0
        self.titles = []


MOCK = MockState()


class MockAi(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def _send(self, code, obj):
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
            msgs = body.get("messages", [])
            user = ""
            for m in msgs:
                if m.get("role") == "user":
                    user = m.get("content", "")
            m = re.search(r"文档标题：《(.+?)》", user)
            title = m.group(1) if m else "scale"
            with MOCK.lock:
                MOCK.chat_calls += 1
                MOCK.titles.append(title)
            time.sleep(0.35)
            content = json.dumps({"items": [{
                "question": f"{title} 的标准问答？",
                "similarQuestions": [f"{title} 怎么处理"],
                "answer": f"{title} 的跨实例测试答案内容。",
            }]}, ensure_ascii=False)
            self._send(200, {
                "id": "chatcmpl-scale", "object": "chat.completion", "created": 1700000000,
                "model": body.get("model", "mock-chat"),
                "choices": [{"index": 0, "message": {"role": "assistant", "content": content},
                             "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10},
            })
        elif self.path.endswith("/embeddings"):
            self._send(200, {"object": "list", "data": [], "model": "mock-embed", "usage": {"prompt_tokens": 1, "total_tokens": 1}})
        elif self.path.endswith("/models"):
            self._send(200, {"object": "list", "data": [{"id": "mock-chat", "object": "model"}]})
        else:
            self._send(404, {"error": "not found"})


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


def redis_cli(args):
    p = subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={VALS['REDIS_PASSWORD']}", "omnidesk-redis",
         "redis-cli", "-n", REDIS_DB, *args],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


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


def env_for(port, tag):
    env = os.environ.copy()
    env.update(VALS)
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    rb = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + DB
    env["REDIS_URL"] = rb + "/" + REDIS_DB
    env["API_PORT"] = str(port)
    env["API_HOST"] = "127.0.0.1"
    env["STORAGE_DIR"] = "/tmp/omnidesk-scale-storage"
    env["RELEASES_DIR"] = "/tmp/omnidesk-scale-releases"
    env["PUBLIC_API_URL"] = "https://api.example.test"
    env["PUBLIC_WEB_URL"] = "https://console.example.test"
    env["SWAGGER_ENABLED"] = "false"
    env["SEED_DEMO_DATA"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env["JOB_QUEUE_CONSUMER_ENABLED"] = "true"
    env["ASYNC_JOB_STALE_SEC"] = "12"
    env["ASYNC_JOB_HEARTBEAT_SEC"] = "1"
    env["ASYNC_JOB_SWEEP_SEC"] = "1"
    env["ASYNC_JOB_POLL_MS"] = "80"
    env.pop("AUTH_DEV_BYPASS", None)
    return env


def http_json(port, method, path, body=None, token=None, headers=None, timeout=30):
    h = {"Content-Type": "application/json"}
    if token:
        h["Authorization"] = "Bearer " + token
    h.update(headers or {})
    data = json.dumps(body, ensure_ascii=False).encode() if body is not None else None
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data, method=method, headers=h)
    try:
        r = urllib.request.urlopen(req, timeout=timeout)
        raw = r.read().decode()
        try:
            return r.status, json.loads(raw or "{}"), r.headers
        except Exception:
            return r.status, raw, r.headers
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        try:
            return e.code, json.loads(raw or "{}"), e.headers
        except Exception:
            return e.code, raw, e.headers


def http_raw(port, method, path, headers=None, timeout=30):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method, headers=headers or {})
    r = urllib.request.urlopen(req, timeout=timeout)
    return r.status, r.read().decode("utf-8", errors="replace")


def wait_health(port):
    deadline = time.time() + 30
    while time.time() < deadline:
        try:
            st, _, _ = http_json(port, "GET", "/api/health", timeout=2)
            if st == 200:
                return
        except Exception:
            pass
        time.sleep(0.15)
    raise RuntimeError(f"instance on {port} not ready")


async def wait_until_async(fn, timeout=25, interval=0.1, desc="condition"):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            last = fn()
            if last:
                return last
        except Exception as exc:
            last = exc
        await asyncio.sleep(interval)
    raise AssertionError(f"timeout waiting for {desc} (last={last})")


class WSCollector:
    def __init__(self, url, token):
        self.url = url
        self.token = token
        self.events = []
        self.task = None

    async def connect(self):
        self.ws = await websockets.connect(f"{self.url}?token={self.token}")
        raw = await asyncio.wait_for(self.ws.recv(), 5)
        msg = json.loads(raw)
        assert msg.get("event") == "connected", msg
        self.events.append(msg)
        self.task = asyncio.create_task(self._run())

    async def _run(self):
        try:
            while True:
                raw = await self.ws.recv()
                self.events.append(json.loads(raw))
        except Exception:
            pass

    async def send(self, obj):
        await self.ws.send(json.dumps(obj))

    def clear(self):
        self.events.clear()

    def has(self, event, pred=None):
        for msg in self.events:
            if msg.get("event") == event:
                if pred is None or pred(msg.get("payload", {})):
                    return msg.get("payload", {})
        return None

    async def close(self):
        if self.task:
            self.task.cancel()
        await self.ws.close()


async def main_async():
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_cli(["FLUSHDB"])
    shutil.rmtree("/tmp/omnidesk-scale-storage", ignore_errors=True)
    shutil.rmtree("/tmp/omnidesk-scale-releases", ignore_errors=True)
    os.makedirs("/tmp/omnidesk-scale-storage", exist_ok=True)
    os.makedirs("/tmp/omnidesk-scale-releases/system", exist_ok=True)

    mock_srv = ThreadingHTTPServer(("127.0.0.1", MOCK_PORT), MockAi)
    mock_srv.request_queue_size = 128
    threading.Thread(target=mock_srv.serve_forever, daemon=True).start()

    admin_id = psql("SELECT id FROM admin_users WHERE username='admin'")
    admin_name = psql("SELECT name FROM admin_users WHERE username='admin'")
    token = sign_jwt(admin_id, "admin", "super_admin", admin_name)
    conv_id = psql(f"SELECT id FROM conversations WHERE site_id='{CORP_ID}' ORDER BY created_at LIMIT 1")
    seed_src = psql(
        "SELECT source_id FROM knowledge_chunks WHERE source_id IN "
        "(SELECT id FROM knowledge_sources WHERE type != 'faq' ORDER BY created_at LIMIT 3) "
        "GROUP BY source_id ORDER BY count(*) DESC LIMIT 1")

    def make_source(idx):
        title = f"ScaleSource-{idx:02d}"
        src = psql_id(
            "INSERT INTO knowledge_sources (tenant_id, type, title, raw_content, site_ids, audience) VALUES "
            f"('{TENANT}', 'file', '{title}', 'scale source content {idx}', ARRAY['{CORP_ID}'::uuid], 'public') "
            "RETURNING id")
        psql(
            "INSERT INTO knowledge_chunks (tenant_id, source_id, site_ids, content) VALUES "
            f"('{TENANT}', '{src}', ARRAY['{CORP_ID}'::uuid], 'Scale chunk content {idx}: {title}')")
        return src, title

    procs = []
    logs = []
    ws_clients = []

    def start(name, args, port):
        log = open(f"/tmp/omnidesk-scale-{name}.log", "w")
        logs.append(log)
        p = subprocess.Popen([RUST_BIN, *args], cwd=ROOT, env=env_for(port, name),
                             stdout=log, stderr=subprocess.STDOUT)
        procs.append(p)
        return p

    try:
        # ---- Phase 0: 1 instance + 1 worker baseline ----
        print("=== T0 single instance baseline (1 serve + 1 worker) ===")
        start("serve-a", ["--mode", "serve"], PORTS[0])
        wait_health(PORTS[0])
        w1 = start("worker-1", ["--mode", "worker"], 0)
        time.sleep(0.3)
        st, prov, _ = http_json(PORTS[0], "POST", "/api/v1/ai/providers", body={
            "name": "ScaleMock", "providerType": "openai_compatible",
            "baseUrl": f"http://127.0.0.1:{MOCK_PORT}/v1", "apiKey": "sk-scale",
            "models": [{"id": "mock-chat", "capabilities": ["chat"]}],
            "timeoutMs": 30000, "maxRetries": 0, "enabled": True,
        }, token=token)
        assert st in (200, 201), (st, prov)
        prov_id = prov["item"]["id"]
        st, route, _ = http_json(PORTS[0], "PUT", "/api/v1/ai/routes/faq_generation", body={
            "siteId": None, "primaryProviderId": prov_id, "primaryModel": "mock-chat",
            "temperature": 0, "maxTokens": 512, "timeoutMs": 30000, "enabled": True,
        }, token=token)
        assert st == 200, (st, route)

        base_cands = int(psql("SELECT COUNT(*) FROM faq_candidates"))
        src0, _ = make_source(0)
        st, res, _ = http_json(PORTS[0], "POST", "/api/v1/faq/generate-from-source",
                               body={"sourceId": src0, "count": 1}, token=token)
        assert st in (200, 201), (st, res)
        job0 = res["job"]["id"]
        await wait_until_async(
            lambda: psql(f"SELECT status FROM async_jobs WHERE id='{job0}'") == "succeeded",
            timeout=20, desc="baseline job success")
        assert MOCK.chat_calls == 1, MOCK.chat_calls
        assert int(psql("SELECT COUNT(*) FROM faq_candidates")) == base_cands + 1
        print("  OK baseline single-node job + candidate exactly once")

        # ---- Scale 1 -> 3 serve instances + 2 workers ----
        print("=== T1 scale 1 -> 3 serve + 2 workers ===")
        start("serve-b", ["--mode", "serve"], PORTS[1])
        start("serve-c", ["--mode", "serve"], PORTS[2])
        start("worker-2", ["--mode", "worker"], 0)
        for p in PORTS[1:]:
            wait_health(p)
        await asyncio.sleep(0.8)

        # ---- Broadcast fan-out across all instances ----
        print("=== T2 cross-instance WebSocket broadcast + joined-only message:new ===")
        for idx, port in enumerate(PORTS):
            c = WSCollector(f"ws://127.0.0.1:{port}/ws", token)
            await c.connect()
            ws_clients.append(c)
        ws_a, ws_b, ws_c = ws_clients
        # join conversation on A and C only
        for ws in (ws_a, ws_c):
            await ws.send({"event": "conversation:join", "conversationId": conv_id})
        await wait_until_async(
            lambda: ws_a.has("conversation:joined") and ws_c.has("conversation:joined"),
            timeout=5, desc="conversation joined")
        for c in ws_clients:
            c.clear()
        # trigger takeover on instance B
        st, body, _ = http_json(PORTS[1], "POST", f"/api/v1/conversations/{conv_id}/takeover",
                                body={"agentName": "ScaleAgent"}, token=token)
        assert st == 201, (st, body)
        await wait_until_async(
            lambda: all(c.has("conversation:updated", lambda p: p.get("conversationId") == conv_id) for c in ws_clients),
            timeout=6, desc="conversation:updated fanout")
        for c in ws_clients:
            p = c.has("conversation:updated")
            assert p.get("event") == "takeover" and p.get("status") == "human_active", p
        # joined clients across instances get message:new; unjoined does not
        await wait_until_async(
            lambda: ws_a.has("message:new", lambda p: p.get("conversationId") == conv_id)
            and ws_c.has("message:new", lambda p: p.get("conversationId") == conv_id),
            timeout=5, desc="message:new to joined A/C")
        await asyncio.sleep(0.4)
        assert ws_b.has("message:new", lambda p: p.get("conversationId") == conv_id) is None, ws_b.events
        # lead captured on instance A -> broadcast to all 3 instances
        for c in ws_clients:
            c.clear()
        st, body, _ = http_json(PORTS[0], "POST", "/api/v1/leads", body={
            "siteId": CORP_ID, "phone": "13900132222", "name": "Scale Lead",
            "captureChannel": "manual", "useAiClean": False,
        }, token=token)
        assert st == 201, (st, body)
        lead_id = body["item"]["id"]
        await wait_until_async(
            lambda: all(c.has("lead:captured", lambda p: p.get("leadId") == lead_id) for c in ws_clients),
            timeout=6, desc="lead:captured fanout")
        print("  OK conversation:updated/message:new(joined-only)/lead:captured fanned out to 3 instances")

        # ---- Durable queue: 8 jobs via 3 instances consumed exactly once by 2 workers ----
        print("=== T3 multi-instance queue: 8 jobs / 3 producers / 2 workers, exactly once ===")
        for c in ws_clients:
            c.clear()
        with MOCK.lock:
            calls_before = MOCK.chat_calls
        job_ids = []
        sources = [make_source(i) for i in range(1, 9)]
        for i, (src, _) in enumerate(sources):
            port = PORTS[i % len(PORTS)]
            st, res, _ = http_json(port, "POST", "/api/v1/faq/generate-from-source",
                                   body={"sourceId": src, "count": 1}, token=token)
            assert st in (200, 201), (port, st, res)
            job_ids.append(res["job"]["id"])
        await wait_until_async(
            lambda: psql(f"SELECT COUNT(*) FROM async_jobs WHERE id IN ({','.join(repr(j) for j in job_ids)}) AND status='succeeded'") == str(len(job_ids)),
            timeout=35, desc="all scale jobs succeeded")
        with MOCK.lock:
            assert MOCK.chat_calls == calls_before + len(job_ids), (
                "duplicate/lost job execution", calls_before, MOCK.chat_calls)
        expected_cands = base_cands + 1 + len(job_ids)
        await wait_until_async(
            lambda: int(psql("SELECT COUNT(*) FROM faq_candidates")) == expected_cands,
            timeout=10, desc="candidate count exact")
        # each WS instance received job:updated succeeded event for every job
        await wait_until_async(
            lambda: all(
                all(c.has("job:updated", lambda p, jid=jid: p.get("jobId") == jid and p.get("status") == "succeeded")
                    for jid in job_ids)
                for c in ws_clients
            ),
            timeout=10, desc="job:updated fanout for every job")
        print(f"  OK {len(job_ids)} jobs executed exactly once across 2 workers; job:updated fanned out")

        # ---- Cross-instance Redis rate limit ----
        print("=== T4 cross-instance login rate limit (12/5min in Redis) ===")
        rl_user = "scale_ratelimit_user"
        rl_headers = {"X-Forwarded-For": "10.99.88.77", "User-Agent": "ScaleTest/1.0"}
        statuses = []
        for i in range(12):
            port = PORTS[i % 2]  # split across A/B
            st, body, _ = http_json(port, "POST", "/api/v1/auth/login",
                                    body={"username": rl_user, "password": "WrongPass!1"},
                                    headers=rl_headers)
            statuses.append(st)
        st, body, _ = http_json(PORTS[2], "POST", "/api/v1/auth/login",
                                body={"username": rl_user, "password": "WrongPass!1"},
                                headers=rl_headers)
        assert statuses == [401] * 12, statuses
        assert st == 429, (st, body)
        key_val = redis_cli(["GET", f"ratelimit:login:10.99.88.77:{rl_user}"])
        assert key_val == "13", key_val
        print("  OK 12 attempts split across instances then 13th on third instance -> 429 (Redis counter=13)")

        # ---- One-time handoff ticket atomic across instances ----
        print("=== T5 one-time handoff ticket concurrent consume across 3 instances ===")
        marker = f"TICKET-MARKER-{int(time.time()*1000)}"
        st, res, _ = http_json(PORTS[0], "POST", "/api/v1/widget/handoff-ticket", body={
            "siteKey": "sk_live_docs_7e1d",
            "visitorUid": "vu_scale_ticket",
            "fromUrl": "https://docs.liekan.ai/sdk/quickstart",
            "fromTitle": "跨实例一次性票据",
            "prefill": marker,
            "entryChannel": "widget_popout",
        }, headers={"Host": "docs.liekan.ai", "Origin": "https://docs.liekan.ai",
                    "X-Forwarded-For": "10.99.88.78"})
        assert st == 201 and res.get("ticket"), (st, res)
        ticket = res["ticket"]
        assert redis_cli(["EXISTS", f"od:chat_ticket:{ticket}"]) == "1"

        def consume(idx):
            port = PORTS[idx % len(PORTS)]
            try:
                st, html = http_raw(port, "GET", f"/chat/sk_live_docs_7e1d?ticket={ticket}",
                                    headers={"Host": "127.0.0.1:8788"})
                return idx, port, st, marker in html
            except Exception as exc:
                return idx, port, -1, repr(exc)

        with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
            results = list(pool.map(consume, range(12)))
        assert all(r[2] == 200 for r in results), results
        winners = [r for r in results if r[3] is True]
        assert len(winners) == 1, f"expected exactly 1 ticket winner, got {len(winners)}: {winners}"
        assert redis_cli(["EXISTS", f"od:chat_ticket:{ticket}"]) == "0"
        # sequential second consume on another instance also rejected
        st, html = http_raw(PORTS[2], "GET", f"/chat/sk_live_docs_7e1d?ticket={ticket}",
                            headers={"Host": "127.0.0.1:8788"})
        assert st == 200 and marker not in html
        print(f"  OK 12 concurrent consumes across 3 instances -> exactly 1 winner on port {winners[0][1]}")

        for c in ws_clients:
            await c.close()
        ws_clients = []
        print("MULTI-INSTANCE SCALE STRESS (1->3 serve, 2 workers): ALL PASS")
    finally:
        for c in ws_clients:
            try:
                await c.close()
            except Exception:
                pass
        for p in procs:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except Exception:
                    p.kill()
        for log in logs:
            try:
                log.close()
            except Exception:
                pass


if __name__ == "__main__":
    asyncio.run(main_async())
