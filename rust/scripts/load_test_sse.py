#!/usr/bin/env python3
"""1k-concurrent SSE load test: Rust server vs legacy Node API (task 2.10).

Usage: python3 rust/scripts/load_test_sse.py --target rust|node [--concurrency 1000] [--hold 2.5]
Prints a JSON summary line at the end. Uses a local asyncio mock AI engine that holds each
upstream SSE stream open for `hold` seconds.
"""
import argparse
import asyncio
import json
import os
import subprocess
import sys
import threading
import time

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
MOCK_PORT = 18250
RUST_PORT = 3110
NODE_PORT = 3111


def load_dotenv():
    vals = {}
    with open(os.path.join(ROOT, ".env")) as f:
        for line in f:
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, v = line.split("=", 1)
                vals[k.strip()] = v.strip()
    return vals


class MockAi:
    """Asyncio HTTP server: streams SSE with hold duration per request."""

    def __init__(self, hold_secs: float, chunks: int = 10):
        self.hold_secs = hold_secs
        self.chunks = chunks
        self.requests = 0
        self.loop = None
        self.thread = None
        self.server = None
        self.ready = threading.Event()

    def start(self):
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()
        self.ready.wait(10)

    def _run(self):
        self.loop = asyncio.new_event_loop()
        asyncio.set_event_loop(self.loop)
        self.loop.run_until_complete(self._serve())

    async def _serve(self):
        self.server = await asyncio.start_server(self._handle, "127.0.0.1", MOCK_PORT, backlog=2048)
        self.ready.set()
        async with self.server:
            await self.server.serve_forever()

    async def _handle(self, reader, writer):
        try:
            header = await reader.readuntil(b"\r\n\r\n")
            if header.startswith(b"GET /health"):
                body = b'{"status":"ok","mode":"mock"}'
                writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
                await writer.drain()
                writer.close()
                return
            clen = 0
            for line in header.decode(errors="replace").split("\r\n"):
                if line.lower().startswith("content-length:"):
                    clen = int(line.split(":", 1)[1].strip())
            if clen:
                await reader.readexactly(clen)
        except Exception:
            writer.close()
            return
        self.requests += 1
        try:
            writer.write(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
            )
            writer.write(b'event: status\ndata: {"text":"mock typing"}\n\n')
            await writer.drain()
            per = self.hold_secs / self.chunks
            for i in range(self.chunks):
                await asyncio.sleep(per)
                chunk = f"分片{i} "
                payload = json.dumps({"text": chunk}, ensure_ascii=False)
                writer.write(f"event: delta\ndata: {payload}\n\n".encode())
                await writer.drain()
            done = {
                "reply": "mock reply " + "x" * 80,
                "confidence": 0.9,
                "sentiment": "平和",
                "handoff": False,
                "handoffReason": None,
                "summary": "mock summary",
                "copilotSuggestion": "mock copilot",
                "citations": [],
                "toolCalls": [],
                "engineMode": "llm(mock)",
                "followups": [],
                "showLeadCard": False,
                "detectedLead": None,
            }
            writer.write(f"event: done\ndata: {json.dumps(done, ensure_ascii=False)}\n\n".encode())
            await writer.drain()
        except Exception:
            pass
        finally:
            try:
                writer.close()
                await writer.wait_closed()
            except Exception:
                pass


def ps_sample(pid):
    try:
        out = subprocess.run(["ps", "-o", "rss=,pcpu=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
        if not out:
            return None, None
        parts = out.split()
        return int(parts[0]) / 1024.0, float(parts[1])
    except Exception:
        return None, None


async def client_task(port, idx, results):
    body = json.dumps({
        "siteKey": "sk_live_corp_9f2a",
        "message": f"并发压测消息 {idx}",
        "visitorUid": f"vu_load_{idx:05d}",
        "entryChannel": "widget_embedded",
    }, ensure_ascii=False).encode()
    req = (
        f"POST /api/v1/widget/chat/stream HTTP/1.1\r\n"
        f"Host: 127.0.0.1:{port}\r\n"
        f"Origin: https://www.liekan.ai\r\n"
        f"X-Forwarded-For: 10.66.{idx // 250}.{idx % 250}\r\n"
        f"Content-Type: application/json\r\n"
        f"Content-Length: {len(body)}\r\n"
        f"Connection: close\r\n\r\n"
    ).encode() + body
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        writer.write(req)
        await writer.drain()
        data = await asyncio.wait_for(reader.read(), timeout=60)
        writer.close()
        try:
            await writer.wait_closed()
        except Exception:
            pass
        ok = b"event: meta" in data and b"event: done" in data
        results["ok" if ok else "bad"] += 1
        results["bytes"] += len(data)
    except Exception:
        results["err"] += 1


async def run_clients(port, concurrency):
    results = {"ok": 0, "bad": 0, "err": 0, "bytes": 0}
    tasks = [asyncio.create_task(client_task(port, i, results)) for i in range(concurrency)]
    await asyncio.gather(*tasks)
    return results


async def monitor(pid, stop_event, samples):
    while not stop_event.is_set():
        rss, cpu = ps_sample(pid)
        if rss is not None:
            samples.append((rss, cpu))
        await asyncio.sleep(0.1)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--target", choices=["rust", "node"], required=True)
    ap.add_argument("--concurrency", type=int, default=1000)
    ap.add_argument("--hold", type=float, default=2.5)
    args = ap.parse_args()

    vals = load_dotenv()
    target = args.target
    db_name = "omnidesk_load_rust" if target == "rust" else "omnidesk_load_node"
    redis_db = "14" if target == "rust" else "15"
    port = RUST_PORT if target == "rust" else NODE_PORT

    subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                    "-c", f"DROP DATABASE IF EXISTS {db_name};", "-c", f"CREATE DATABASE {db_name} TEMPLATE omnidesk_demo_rust;"],
                   check=True, capture_output=True)
    pw = vals.get("REDIS_PASSWORD", "")
    subprocess.run(["docker", "exec", "-e", f"REDISCLI_AUTH={pw}", "omnidesk-redis",
                    "redis-cli", "-n", redis_db, "FLUSHDB"], check=True, capture_output=True)

    mock = MockAi(args.hold)
    mock.start()

    env = os.environ.copy()
    for k in ["NODE_ENV", "APP_MASTER_KEY", "JWT_SECRET", "INTERNAL_API_TOKEN", "ADMIN_INIT_USERNAME",
              "ADMIN_INIT_PASSWORD", "ADMIN_INIT_NAME", "TENANT_NAME", "PUBLIC_CHAT_URL", "CHAT_CNAME_TARGET",
              "FAQ_CNAME_TARGET", "PUBLIC_WEB_URL", "CONSOLE_HOST_REGEX"]:
        if k in vals:
            env[k] = vals[k]
    db_base = vals["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    redis_base = vals["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = f"{db_base}/{db_name}"
    env["REDIS_URL"] = f"{redis_base}/{redis_db}"
    env["API_HOST"] = "127.0.0.1"
    env["API_PORT"] = str(port)
    env["AI_ENGINE_URL"] = f"http://127.0.0.1:{MOCK_PORT}"
    env["STORAGE_DIR"] = "/tmp/omnidesk-load-storage"
    env["RELEASES_DIR"] = "/tmp/nonexistent-releases-for-parity"
    env["SEED_DEMO_DATA"] = "false"
    env["AUTH_DEV_BYPASS"] = "false"

    if target == "rust":
        cmd = [RUST_BIN, "--mode", "serve"]
    else:
        cmd = ["node", os.path.join(ROOT, "apps/api/dist/main.js")]
    log_path = f"/tmp/omnidesk-load-{target}.log"
    logf = open(log_path, "w")
    proc = subprocess.Popen(cmd, cwd=ROOT, env=env, stdout=logf, stderr=subprocess.STDOUT)
    summary = {"target": target, "concurrency": args.concurrency, "hold": args.hold}
    try:
        # wait ready
        import http.client
        ready = False
        for _ in range(240):
            try:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
                conn.request("GET", "/api/health")
                r = conn.getresponse()
                r.read()
                conn.close()
                if r.status == 200:
                    ready = True
                    break
            except Exception:
                time.sleep(0.25)
        if not ready:
            logf.flush()
            raise RuntimeError(f"{target} not ready; see {log_path}")
        time.sleep(0.5)
        base_rss, base_cpu = ps_sample(proc.pid)
        summary["baseline_rss_mb"] = round(base_rss or 0, 1)

        async def main_async():
            results = asyncio.create_task(run_clients(port, args.concurrency))
            samples = []
            stop = asyncio.Event()
            mon = asyncio.create_task(monitor(proc.pid, stop, samples))
            t0 = time.time()
            res = await results
            elapsed = time.time() - t0
            stop.set()
            await mon
            return res, elapsed, samples

        res, elapsed, samples = asyncio.run(main_async())
        summary.update(res)
        summary["elapsed_sec"] = round(elapsed, 2)
        summary["peak_rss_mb"] = round(max([s[0] for s in samples], default=0), 1)
        summary["max_cpu_pct"] = round(max([s[1] for s in samples], default=0), 1)
        summary["mock_upstream_requests"] = mock.requests
        summary["log"] = log_path
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=8)
        except Exception:
            proc.kill()
        logf.close()
        try:
            if mock.server and mock.loop:
                mock.loop.call_soon_threadsafe(mock.server.close)
        except Exception:
            pass
    print("LOAD_RESULT " + json.dumps(summary, ensure_ascii=False))


if __name__ == "__main__":
    main()
