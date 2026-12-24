#!/usr/bin/env python3
"""E2E test for task 4.4: durable async_jobs queue + SKIP LOCKED worker + heartbeat/stale sweep."""
import base64
import hashlib
import hmac
import json
import os
import shutil
import subprocess
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
DB = "omnidesk_worker_rust"
REDIS_DB = "6"
PORT = 3150
MOCK_PORT = 18202
TENANT = "11111111-1111-4111-8111-111111111111"

VALS = {}
for line in open(os.path.join(ROOT, ".env")):
    line = line.strip()
    if line and not line.startswith("#") and "=" in line:
        k, v = line.split("=", 1)
        VALS[k.strip()] = v.strip()


class MockState:
    def __init__(self):
        self.lock = threading.Lock()
        self.delay = 0.0
        self.chat_requests = []
        self.fail = False


MOCK = MockState()


class MockHandler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, obj):
        data = json.dumps(obj, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        ln = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(ln)
        try:
            body = json.loads(raw or b"{}")
        except Exception:
            body = {}
        if self.path.endswith("/chat/completions"):
            with MOCK.lock:
                MOCK.chat_requests.append({"t": time.time(), "body": body})
                delay = MOCK.delay
                fail = MOCK.fail
            if delay > 0:
                time.sleep(delay)
            if fail:
                self._send(500, {"error": "mock boom"})
                return
            content = json.dumps({"items": [{
                "question": "慢任务生成的 FAQ 问题？",
                "similarQuestions": ["相似问法一"],
                "answer": "慢任务生成的 FAQ 标准答案内容。",
            }]}, ensure_ascii=False)
            self._send(200, {
                "id": "chatcmpl-slow", "object": "chat.completion", "created": 1700000000,
                "model": body.get("model", "slow-chat"),
                "choices": [{"index": 0, "message": {"role": "assistant", "content": content},
                             "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10},
            })
        elif self.path.endswith("/embeddings"):
            inputs = body.get("input", [])
            if isinstance(inputs, str):
                inputs = [inputs]
            self._send(200, {
                "object": "list",
                "data": [{"object": "embedding", "index": i, "embedding": [0.01] * 1536}
                         for i in range(len(inputs))],
                "model": body.get("model", "slow-embed"),
                "usage": {"prompt_tokens": 1, "total_tokens": 1},
            })
        elif self.path.endswith("/models"):
            self._send(200, {"object": "list", "data": [{"id": "slow-chat", "object": "model"}]})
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


def redis_cli(args):
    p = subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={VALS['REDIS_PASSWORD']}", "omnidesk-redis",
         "redis-cli", "-n", REDIS_DB, *args],
        capture_output=True, text=True,
    )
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


def base_env():
    env = os.environ.copy()
    env.update(VALS)
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    rb = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + DB
    env["REDIS_URL"] = rb + "/" + REDIS_DB
    env["STORAGE_DIR"] = "/tmp/omnidesk-worker-storage"
    env["RELEASES_DIR"] = "/tmp/omnidesk-worker-releases"
    env["PUBLIC_API_URL"] = "https://api.example.test"
    env["PUBLIC_WEB_URL"] = "https://console.example.test"
    env["SWAGGER_ENABLED"] = "false"
    env["SEED_DEMO_DATA"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env.pop("AUTH_DEV_BYPASS", None)
    return env


def http_json(method, path, body=None, token=None):
    h = {"Content-Type": "application/json"}
    if token:
        h["Authorization"] = "Bearer " + token
    data = json.dumps(body, ensure_ascii=False).encode() if body is not None else None
    req = urllib.request.Request(f"http://127.0.0.1:{PORT}{path}", data=data, method=method, headers=h)
    try:
        r = urllib.request.urlopen(req, timeout=20)
        return r.status, json.loads(r.read().decode() or "{}")
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, raw


def wait_until(fn, timeout=20.0, interval=0.1, desc="condition"):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        last = fn()
        if last:
            return last
        time.sleep(interval)
    raise AssertionError(f"timeout waiting for {desc} (last={last})")


def start_worker(extra_env, log_name):
    env = base_env()
    env.update({
        "ASYNC_JOB_STALE_SEC": "2",
        "ASYNC_JOB_HEARTBEAT_SEC": "1",
        "ASYNC_JOB_SWEEP_SEC": "1",
        "ASYNC_JOB_POLL_MS": "100",
        "JOB_QUEUE_CONSUMER_ENABLED": "true",
    })
    env.update(extra_env or {})
    log = open(f"/tmp/{log_name}.log", "w")
    p = subprocess.Popen([RUST_BIN, "--mode", "worker"], cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
    return p, log


def stop_proc(p, log):
    if p and p.poll() is None:
        p.terminate()
        try:
            p.wait(timeout=4)
        except Exception:
            p.kill()
    if log:
        log.close()


def main():
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_cli(["FLUSHDB"])
    shutil.rmtree("/tmp/omnidesk-worker-storage", ignore_errors=True)
    shutil.rmtree("/tmp/omnidesk-worker-releases", ignore_errors=True)
    os.makedirs("/tmp/omnidesk-worker-storage", exist_ok=True)
    os.makedirs("/tmp/omnidesk-worker-releases/system", exist_ok=True)

    mock_srv = ThreadingHTTPServer(("127.0.0.1", MOCK_PORT), MockHandler)
    mock_srv.request_queue_size = 64
    threading.Thread(target=mock_srv.serve_forever, daemon=True).start()

    api_env = base_env()
    api_env["API_PORT"] = str(PORT)
    api_env["API_HOST"] = "127.0.0.1"
    apilog = open("/tmp/worker-test-api.log", "w")
    api = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=api_env, stdout=apilog, stderr=subprocess.STDOUT)
    workers = []
    try:
        for _ in range(120):
            try:
                if urllib.request.urlopen(f"http://127.0.0.1:{PORT}/api/health", timeout=1).status == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("api not ready")
        admin_id = psql("SELECT id FROM admin_users WHERE username='admin'")
        admin_name = psql("SELECT name FROM admin_users WHERE username='admin'")
        token = sign_jwt(admin_id, "admin", "super_admin", admin_name)

        # Configure slow chat provider for faq_generation scene
        st, prov = http_json("POST", "/api/v1/ai/providers", body={
            "name": "SlowMock", "providerType": "openai_compatible",
            "baseUrl": f"http://127.0.0.1:{MOCK_PORT}/v1", "apiKey": "sk-slow",
            "models": [{"id": "slow-chat", "capabilities": ["chat"]}],
            "timeoutMs": 20000, "maxRetries": 0, "enabled": True,
        }, token=token)
        assert st == 201, (st, prov)
        prov_id = prov["item"]["id"]
        st, route = http_json("PUT", "/api/v1/ai/routes/faq_generation", body={
            "siteId": None, "primaryProviderId": prov_id, "primaryModel": "slow-chat",
            "temperature": 0, "maxTokens": 512, "timeoutMs": 20000, "enabled": True,
        }, token=token)
        assert st == 200, (st, route)
        seed_src = psql(
            "SELECT source_id FROM knowledge_chunks WHERE source_id IN "
            "(SELECT id FROM knowledge_sources WHERE type != 'faq' ORDER BY created_at LIMIT 3) "
            "GROUP BY source_id ORDER BY count(*) DESC LIMIT 1")

        # ---- T1 enqueue-only (no inline execution in serve) ----
        print("=== T1 enqueue-only in serve mode ===")
        st, res = http_json("POST", "/api/v1/analytics/run-batch", body={"limit": 2}, token=token)
        assert st == 201, (st, res)
        job_id = res["job"]["id"]
        time.sleep(0.6)
        st, job = http_json("GET", f"/api/v1/jobs/{job_id}", token=token)
        assert st == 200 and job["item"]["status"] == "queued", job
        print("  OK job stays queued without worker")

        # ---- T2 FOR UPDATE SKIP LOCKED ----
        print("=== T2 FOR UPDATE SKIP LOCKED claim ===")
        lock_proc = subprocess.Popen(
            ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", DB,
             "-c", f"BEGIN; SELECT id FROM async_jobs WHERE id='{job_id}' FOR UPDATE; SELECT pg_sleep(2.5); COMMIT;"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        time.sleep(0.5)
        w, wl = start_worker({}, "worker-skiplock")
        workers.append((w, wl))
        time.sleep(0.9)
        # row is locked by external txn -> worker must skip it and leave it queued
        assert psql(f"SELECT status FROM async_jobs WHERE id='{job_id}'") == "queued"
        lock_proc.wait(timeout=10)
        # after lock release worker claims + completes it
        wait_until(lambda: json.loads(psql(f"SELECT json_build_object('status',status,'progressPct',progress_pct) FROM async_jobs WHERE id='{job_id}'"))["status"] == "succeeded",
                   timeout=15, desc="locked job completion")
        stop_proc(w, wl)
        workers.pop()
        st, job = http_json("GET", f"/api/v1/jobs/{job_id}", token=token)
        assert job["item"]["status"] == "succeeded" and job["item"]["progressPct"] == 100, job
        print("  OK locked row skipped until release, then claimed and succeeded")

        # ---- T3 heartbeat keeps long-running job alive (second worker sweeper must not steal) ----
        print("=== T3 heartbeat prevents stale takeover ===")
        with MOCK.lock:
            MOCK.chat_requests.clear()
            MOCK.delay = 4.0
        base_cands = int(psql("SELECT COUNT(*) FROM faq_candidates"))
        w1, wl1 = start_worker({}, "worker-heartbeat-1")
        workers.append((w1, wl1))
        time.sleep(0.3)
        st, res = http_json("POST", "/api/v1/faq/generate-from-source", body={"sourceId": seed_src, "count": 1}, token=token)
        assert st == 201, (st, res)
        job2 = res["job"]["id"]
        wait_until(lambda: len(MOCK.chat_requests) >= 1, timeout=8, desc="first slow chat request")
        w2, wl2 = start_worker({}, "worker-heartbeat-2")
        workers.append((w2, wl2))
        wait_until(lambda: psql(f"SELECT status FROM async_jobs WHERE id='{job2}'") == "succeeded",
                   timeout=15, desc="heartbeat job success")
        time.sleep(0.5)
        assert len(MOCK.chat_requests) == 1, f"job was stolen/requeued: {len(MOCK.chat_requests)} chat calls"
        cands_after = int(psql("SELECT COUNT(*) FROM faq_candidates"))
        assert cands_after == base_cands + 1, (base_cands, cands_after)
        job2row = json.loads(psql(f"SELECT json_build_object('status',status,'progressPct',progress_pct,'createdCount',(result_json->>'createdCount')::int) FROM async_jobs WHERE id='{job2}'"))
        assert job2row == {"status": "succeeded", "progressPct": 100, "createdCount": 1}, job2row
        stop_proc(w1, wl1)
        stop_proc(w2, wl2)
        workers = [x for x in workers if x[0] not in (w1, w2)]
        print("  OK heartbeat prevented takeover; one execution / one candidate")

        # ---- T4 worker crash -> stale requeue -> single retry completes ----
        print("=== T4 worker crash + stale requeue ===")
        with MOCK.lock:
            MOCK.chat_requests.clear()
            MOCK.delay = 4.0
        base_cands = int(psql("SELECT COUNT(*) FROM faq_candidates"))
        w3, wl3 = start_worker({}, "worker-crash-1")
        workers.append((w3, wl3))
        time.sleep(0.3)
        st, res = http_json("POST", "/api/v1/faq/generate-from-source", body={"sourceId": seed_src, "count": 1}, token=token)
        assert st == 201, (st, res)
        job3 = res["job"]["id"]
        wait_until(lambda: len(MOCK.chat_requests) >= 1, timeout=8, desc="crash worker claimed job")
        assert psql(f"SELECT status FROM async_jobs WHERE id='{job3}'") == "running"
        w3.kill()  # SIGKILL: simulate hard crash mid-job
        w3.wait(timeout=5)
        wl3.close()
        workers = [x for x in workers if x[0] != w3]
        # job remains running with stale heartbeat; wait past stale timeout then start new worker
        time.sleep(2.6)
        assert psql(f"SELECT status FROM async_jobs WHERE id='{job3}'") == "running"
        w4, wl4 = start_worker({}, "worker-crash-2")
        workers.append((w4, wl4))
        wait_until(lambda: psql(f"SELECT status FROM async_jobs WHERE id='{job3}'") == "succeeded",
                   timeout=15, desc="requeued job success")
        time.sleep(0.4)
        assert len(MOCK.chat_requests) == 2, f"expected original killed attempt + one retry, got {len(MOCK.chat_requests)}"
        cands_after = int(psql("SELECT COUNT(*) FROM faq_candidates"))
        assert cands_after == base_cands + 1, (base_cands, cands_after)
        job3row = json.loads(psql(f"SELECT json_build_object('status',status,'progressPct',progress_pct,'createdCount',(result_json->>'createdCount')::int) FROM async_jobs WHERE id='{job3}'"))
        assert job3row == {"status": "succeeded", "progressPct": 100, "createdCount": 1}, job3row
        st, job3api = http_json("GET", f"/api/v1/jobs/{job3}", token=token)
        assert job3api["item"]["status"] == "succeeded" and job3api["item"]["progressPct"] == 100, job3api
        stop_proc(w4, wl4)
        workers = [x for x in workers if x[0] != w4]
        print("  OK crashed worker job reclaimed once after stale timeout; no duplicate candidates")

        print("DURABLE ASYNC_JOB QUEUE WORKER E2E: ALL PASS")
    finally:
        for p, log in workers:
            stop_proc(p, log)
        stop_proc(api, apilog)
        mock_srv.shutdown()
        mock_srv.server_close()


if __name__ == "__main__":
    main()
