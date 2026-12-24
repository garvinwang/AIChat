#!/usr/bin/env python3
"""E2E test for task 4.3: native WS /ws + Redis Pub/Sub fan-out (dual instances)."""
import asyncio
import base64
import hashlib
import hmac
import json
import os
import shutil
import subprocess
import time
import urllib.error
import urllib.request

import websockets

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
DB = "omnidesk_ws_rust"
REDIS_DB = "15"
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_ID = "22222222-2222-4222-8222-222222222201"
PORT_A = 3141
PORT_B = 3142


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
    return p.stdout.strip()


def sign_jwt(sub, username="admin", role="super_admin", name="超级管理员", iat=None, exp=None):
    now = int(time.time())
    iat = now if iat is None else iat
    exp = now + 3600 if exp is None else exp
    def b64(b):
        return base64.urlsafe_b64encode(b).rstrip(b"=").decode()
    header = b64(b'{"alg":"HS256","typ":"JWT"}')
    payload = b64(json.dumps({
        "sub": sub, "username": username, "name": name, "role": role,
        "tenantId": TENANT, "iat": iat, "exp": exp,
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
    env["STORAGE_DIR"] = f"/tmp/omnidesk-ws-storage-{tag}"
    env["RELEASES_DIR"] = f"/tmp/omnidesk-ws-releases-{tag}"
    env["PUBLIC_API_URL"] = "https://api.example.test"
    env["PUBLIC_WEB_URL"] = "https://console.example.test"
    env["SWAGGER_ENABLED"] = "false"
    env["SEED_DEMO_DATA"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env.pop("AUTH_DEV_BYPASS", None)
    return env


def http_json(port, method, path, body=None, token=None, headers=None):
    h = {"Content-Type": "application/json"}
    if token:
        h["Authorization"] = "Bearer " + token
    h.update(headers or {})
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data, method=method, headers=h)
    try:
        r = urllib.request.urlopen(req, timeout=30)
        return r.status, json.loads(r.read().decode() or "{}")
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, raw


async def recv_event(ws, timeout=4.0):
    raw = await asyncio.wait_for(ws.recv(), timeout)
    msg = json.loads(raw)
    return msg.get("event"), msg.get("payload", {})


async def recv_until(ws, wanted, timeout=5.0):
    events = []
    deadline = time.time() + timeout
    while time.time() < deadline:
        ev, payload = await recv_event(ws, timeout=max(0.05, deadline - time.time()))
        events.append((ev, payload))
        if ev == wanted:
            return payload, events
    raise AssertionError(f"timeout waiting for {wanted}; got {[e for e, _ in events]}")


async def expect_no_event(ws, event_name, timeout=0.5):
    try:
        ev, payload = await recv_event(ws, timeout=timeout)
    except asyncio.TimeoutError:
        return
    raise AssertionError(f"unexpected event {ev}: {payload}")


async def main_async():
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_cli(["FLUSHDB"])
    for tag in ("a", "b"):
        shutil.rmtree(f"/tmp/omnidesk-ws-storage-{tag}", ignore_errors=True)
        shutil.rmtree(f"/tmp/omnidesk-ws-releases-{tag}", ignore_errors=True)
        os.makedirs(f"/tmp/omnidesk-ws-storage-{tag}", exist_ok=True)
        os.makedirs(f"/tmp/omnidesk-ws-releases-{tag}/system", exist_ok=True)
    admin_id = psql("SELECT id FROM admin_users WHERE username='admin'")
    admin_name = psql("SELECT name FROM admin_users WHERE username='admin'")
    token = sign_jwt(admin_id, "admin", "super_admin", admin_name)
    expired = sign_jwt(admin_id, "admin", "super_admin", admin_name,
                       iat=int(time.time()) - 7200, exp=int(time.time()) - 10)
    conv_id = psql(f"SELECT id FROM conversations WHERE site_id='{CORP_ID}' ORDER BY created_at LIMIT 1")

    loga = open("/tmp/ws-a.log", "w")
    logb = open("/tmp/ws-b.log", "w")
    pa = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env_for(PORT_A, "a"),
                          stdout=loga, stderr=subprocess.STDOUT)
    pb = None
    try:
        for _ in range(120):
            try:
                if urllib.request.urlopen(f"http://127.0.0.1:{PORT_A}/api/health", timeout=1).status == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("instance A not ready")
        pb = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env_for(PORT_B, "b"),
                              stdout=logb, stderr=subprocess.STDOUT)
        for _ in range(120):
            try:
                if urllib.request.urlopen(f"http://127.0.0.1:{PORT_B}/api/health", timeout=1).status == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("instance B not ready")
        # allow both Redis subscribers to attach
        await asyncio.sleep(0.7)

        # ---- T1 auth rejection ----
        print("=== T1 WS auth ===")
        for uri, hdr in [
            (f"ws://127.0.0.1:{PORT_A}/ws", None),
            (f"ws://127.0.0.1:{PORT_A}/ws?token=bad.token.here", None),
            (f"ws://127.0.0.1:{PORT_A}/ws?token={expired}", None),
            (f"ws://127.0.0.1:{PORT_A}/ws", {"Authorization": "Bearer bad"}),
        ]:
            try:
                async with websockets.connect(uri, additional_headers=hdr) as ws:
                    raise AssertionError(f"expected auth failure for {uri}")
            except websockets.exceptions.InvalidStatus as e:
                assert e.response.status_code == 401, e
        print("  OK unauthorized / invalid / expired tokens rejected with 401")

        # ---- T2 connect variants (cookie / query / bearer header) ----
        print("=== T2 connect variants + heartbeat + dual-instance fan-out ===")
        ws_a = await websockets.connect(
            f"ws://127.0.0.1:{PORT_A}/ws", additional_headers={"Cookie": f"omnidesk_session={token}"}
        )
        ws_b = await websockets.connect(f"ws://127.0.0.1:{PORT_A}/ws?token={token}")
        ws_c = await websockets.connect(
            f"ws://127.0.0.1:{PORT_B}/ws", additional_headers={"Authorization": f"Bearer {token}"}
        )
        for ws in (ws_a, ws_b, ws_c):
            ev, _ = await recv_event(ws)
            assert ev == "connected", ev
        await ws_a.send(json.dumps({"event": "ping"}))
        ev, _ = await recv_event(ws_a)
        assert ev == "pong", ev
        print("  OK cookie/query/bearer handshakes + ping/pong")

        # join conv on ws_a only
        await ws_a.send(json.dumps({"event": "conversation:join", "conversationId": conv_id}))
        p, _ = await recv_until(ws_a, "conversation:joined")
        assert p.get("ok") is True and p.get("conversationId") == conv_id, p

        # trigger on instance A -> all three clients (A local + B cross-instance) receive
        st, body = http_json(PORT_A, "POST", f"/api/v1/conversations/{conv_id}/takeover",
                             body={"agentName": "测试坐席"}, token=token)
        assert st == 201, (st, body)
        for label, ws in (("A", ws_a), ("B-same", ws_b), ("B-cross", ws_c)):
            payload, _ = await recv_until(ws, "conversation:updated")
            assert payload.get("conversationId") == conv_id, (label, payload)
            assert payload.get("event") == "takeover" and payload.get("status") == "human_active", (label, payload)
            if label == "A":
                msg_new, _ = await recv_until(ws, "message:new")
                assert msg_new.get("conversationId") == conv_id and msg_new.get("event") == "takeover", msg_new
            else:
                await expect_no_event(ws, "message:new", timeout=0.3)
        # no duplicates
        await expect_no_event(ws_a, "conversation:updated", timeout=0.3)
        await expect_no_event(ws_b, "conversation:updated", timeout=0.3)
        print("  OK conversation:updated fanned out across instances; message:new only to joined conn")

        # ---- T3 lead:captured (initial + cleaned) cross-instance ----
        print("=== T3 lead:captured events ===")
        # drain any pending events? none expected; trigger public widget lead on instance A
        st, body = http_json(PORT_A, "POST", "/api/v1/widget/lead", body={
            "siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ws_lead", "phone": "13800138888",
            "captureChannel": "inline_card",
        }, headers={"Origin": "https://www.liekan.ai", "Host": "api.example.test",
                    "X-Forwarded-For": "10.20.0.1"})
        assert st == 201 and body.get("ok") is True, (st, body)
        lead_events = []
        deadline = time.time() + 6
        while time.time() < deadline and not any(e[1].get("cleaned") for e in lead_events):
            ev, payload = await recv_event(ws_c, timeout=max(0.1, deadline - time.time()))
            if ev == "conversation:updated":
                continue
            assert ev == "lead:captured", (ev, payload)
            lead_events.append((ev, payload))
        assert len(lead_events) >= 2, lead_events
        initial = lead_events[0][1]
        assert initial.get("siteId") == CORP_ID and initial.get("phone") == "138****8888", initial
        assert initial.get("captureChannel") == "inline_card" and initial.get("submitCount") == 1, initial
        assert not initial.get("cleaned"), initial
        cleaned = next(pl for _, pl in lead_events if pl.get("cleaned"))
        assert cleaned.get("phone") == "138****8888" and cleaned.get("cleaned") is True, cleaned
        assert cleaned.get("cleanStatus") == "cleaned", cleaned
        # same events reached local instance A client too (ws_b)
        payload, _ = await recv_until(ws_b, "lead:captured")
        assert payload.get("leadId") == initial.get("leadId") or payload.get("cleaned") is True, payload
        print("  OK lead:captured initial + cleaned fanned out across instances:", initial.get("leadId"))

        # ---- T4 admin-created lead emits initial lead:captured ----
        st, body = http_json(PORT_A, "POST", "/api/v1/leads", body={
            "siteId": CORP_ID, "phone": "13900139999", "name": "WS 线索",
            "captureChannel": "manual", "useAiClean": False,
        }, token=token)
        assert st == 201, (st, body)
        payload, _ = await recv_until(ws_c, "lead:captured")
        assert payload.get("leadId") == body["item"]["id"], (payload, body)
        assert payload.get("phone") == "139****9999" and payload.get("name") == "WS 线索", payload
        assert payload.get("cleanStatus") == "cleaned", payload
        print("  OK admin lead create emits lead:captured")

        # ---- T5 close cleanup: trigger after disconnect doesn't break others ----
        await ws_b.close()
        st, body = http_json(PORT_A, "POST", f"/api/v1/conversations/{conv_id}/handback", body={}, token=token)
        assert st == 201, (st, body)
        payload, _ = await recv_until(ws_a, "conversation:updated")
        assert payload.get("event") == "handback" and payload.get("status") == "ai_active", payload
        payload_c, _ = await recv_until(ws_c, "conversation:updated")
        assert payload_c.get("event") == "handback", payload_c
        await ws_a.close()
        await ws_c.close()
        print("  OK handback event delivered after another client disconnected")

        print("REALTIME NATIVE WS + REDIS FANOUT E2E: ALL PASS")
    finally:
        for p in (pa, pb):
            if p:
                p.terminate()
        for p in (pa, pb):
            if p:
                try:
                    p.wait(timeout=5)
                except Exception:
                    p.kill()
        loga.close()
        logb.close()


if __name__ == "__main__":
    asyncio.run(main_async())
