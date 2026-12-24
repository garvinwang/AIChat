#!/usr/bin/env python3
"""E2E test for task 2.4: handoff ticket (od:chat_ticket) + syncToken messages sync.

Covers:
- create handoff ticket (Rust HTTP) == Node WidgetController payload (parity)
- token is one-time (second consume rejected) and site-bound
- cross-language: Node creates -> Rust consumes; Rust creates -> Node consumes
- stateless syncToken == HMAC-SHA256(JWT_SECRET, "sync:{siteKey}:{convId}:{visitorUid}")
- GET /api/v1/widget/conversations/:id/messages: valid, tampered token 403, missing params 400,
  internal_note filtered, after overlap window, invalid after ignored, not found 404,
  origin not allowed 403, ownership-checked conversationId in ticket payload

Requires docker postgres/redis and template DB omnidesk_demo_rust.
"""
import hashlib
import hmac
import json
import os
import subprocess
import time
import urllib.parse
import urllib.request
import urllib.error

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_ticket_rust"
NODE_DB = "omnidesk_ticket_node"
REDIS_DB = "6"
PORT = 3102
BASE = f"http://127.0.0.1:{PORT}"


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
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db, "-At", "-F", "\t", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def redis_cmd(*args):
    p = subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={REDIS_PW}", "omnidesk-redis", "redis-cli", "-n", REDIS_DB, *args],
        capture_output=True, text=True, check=True,
    )
    return p.stdout.strip()


def env_for(which):
    env = os.environ.copy()
    for k in ["NODE_ENV", "APP_MASTER_KEY", "JWT_SECRET", "INTERNAL_API_TOKEN", "ADMIN_INIT_USERNAME",
              "ADMIN_INIT_PASSWORD", "ADMIN_INIT_NAME", "TENANT_NAME", "PUBLIC_CHAT_URL", "CHAT_CNAME_TARGET",
              "FAQ_CNAME_TARGET"]:
        if k in VALS:
            env[k] = VALS[k]
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    redis_base = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + (NODE_DB if which == "node" else RUST_DB)
    env["REDIS_URL"] = redis_base + "/" + REDIS_DB
    env["AI_ENGINE_URL"] = "http://127.0.0.1:9"
    return env


def run_node_probe(payload):
    p = subprocess.run(
        ["npx", "tsx", "--tsconfig", "apps/api/tsconfig.json", "rust/scripts/parity_handoff_ticket.ts"],
        cwd=ROOT, env=env_for("node"), input=json.dumps(payload), capture_output=True, text=True, timeout=120,
    )
    for line in reversed(p.stdout.strip().splitlines()):
        if line.strip().startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"node probe failed: {p.stdout}\n{p.stderr}")


def run_rust_consume(token, site_key, env):
    p = subprocess.run(
        [RUST_BIN, "--mode", "ticket-consume"],
        cwd=ROOT, env=env, input=json.dumps({"token": token, "siteKey": site_key}),
        capture_output=True, text=True, timeout=60,
    )
    for line in reversed(p.stdout.strip().splitlines()):
        if line.strip().startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"rust consume failed: {p.stdout}\n{p.stderr}")


def http_json(method, path, payload=None, headers=None):
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(BASE + path, data=data, method=method,
                                 headers={"Content-Type": "application/json", **(headers or {})})
    try:
        resp = urllib.request.urlopen(req, timeout=30)
        return resp.status, json.loads(resp.read().decode())
    except urllib.error.HTTPError as e:
        body = e.read().decode()
        try:
            return e.code, json.loads(body)
        except Exception:
            return e.code, body


def sse_post(payload, headers):
    req = urllib.request.Request(BASE + "/api/v1/widget/chat/stream", data=json.dumps(payload).encode(),
                                 headers={"Content-Type": "application/json", **headers}, method="POST")
    resp = urllib.request.urlopen(req, timeout=30)
    events, cur_event, cur_data = [], None, []
    while True:
        line = resp.readline()
        if not line:
            break
        text = line.decode().rstrip("\n")
        if text == "":
            if cur_event is not None:
                events.append((cur_event, json.loads("\n".join(cur_data))))
            cur_event, cur_data = None, []
        elif text.startswith("event:"):
            cur_event = text[6:].strip()
        elif text.startswith("data:"):
            cur_data.append(text[5:].strip())
    return events


def main():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                        "-c", f"DROP DATABASE IF EXISTS {db};", "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
                       check=True, capture_output=True)
    redis_cmd("FLUSHDB")

    env = env_for("rust")
    env["API_PORT"] = str(PORT)
    env["STORAGE_DIR"] = "/tmp/omnidesk-p0-storage"
    env["SEED_DEMO_DATA"] = "false"
    proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(60):
            try:
                urllib.request.urlopen(BASE + "/api/health", timeout=1)
                break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("server not ready")

        origin_headers = {"Origin": "https://www.liekan.ai", "Host": "www.liekan.ai", "X-Forwarded-For": "10.0.0.31"}

        # ---- T1: create handoff ticket + parity with Node payload ----
        print("=== T1 create handoff-ticket (Rust) vs Node parity ===")
        body = {
            "siteKey": "sk_live_corp_9f2a",
            "visitorUid": "vu_ticket_1",
            "conversationId": "44444444-4444-4444-8444-444444444404",  # visitor has no visitor_uid -> dropped
            "fromUrl": "https://www.liekan.ai/pricing?a=1",
            "fromTitle": "企业版报价 · " + "很长的标题" * 30,
            "prefill": "你好，我想了解私有化部署",
            "entryChannel": "widget_embedded",
        }
        st, res = http_json("POST", "/api/v1/widget/handoff-ticket", body, origin_headers)
        print("  rust:", st, res)
        assert st == 200 and res["ok"] is True and res["expiresIn"] == 60
        token = res["ticket"]
        assert token.startswith("ct_") and len(token) == 39, token
        rust_payload_raw = redis_cmd("GET", f"od:chat_ticket:{token}")
        rust_payload = json.loads(rust_payload_raw)
        ttl = int(redis_cmd("TTL", f"od:chat_ticket:{token}"))
        assert 0 < ttl <= 60, ttl
        assert rust_payload["siteKey"] == "sk_live_corp_9f2a"
        assert rust_payload["visitorUid"] == "vu_ticket_1"
        assert "conversationId" not in rust_payload
        assert rust_payload["fromUrl"] == "https://www.liekan.ai/pricing?a=1"
        assert len(rust_payload["fromTitle"]) == 120
        assert rust_payload["entryChannel"] == "widget_embedded"
        assert rust_payload["hmacVerified"] is False

        node_res = run_node_probe({"action": "create", "body": body, "request": {
            "origin": "https://www.liekan.ai", "host": "www.liekan.ai", "xForwardedFor": "10.0.0.32"}})
        assert "ok" in node_res, node_res
        node_token = node_res["ok"]["ticket"]
        node_payload = json.loads(redis_cmd("GET", f"od:chat_ticket:{node_token}"))
        assert node_res["ok"]["expiresIn"] == 60 and node_token.startswith("ct_")
        assert json.dumps(node_payload, sort_keys=True, ensure_ascii=False) == \
               json.dumps(rust_payload, sort_keys=True, ensure_ascii=False), (node_payload, rust_payload)
        print("  OK payload parity; TTL:", ttl, "keys:", sorted(rust_payload.keys()))

        # ---- T2: one-time consume + cross-language ----
        print("=== T2 one-time consume + Node<->Rust cross-language ===")
        # Rust consumes Node-created ticket
        out = run_rust_consume(node_token, "sk_live_corp_9f2a", env)
        assert out["payload"] == node_payload, out
        out2 = run_rust_consume(node_token, "sk_live_corp_9f2a", env)
        assert out2["payload"] is None, out2
        print("  OK Rust consumed Node ticket once; second -> null")

        # Node consumes Rust-created ticket
        n1 = run_node_probe({"action": "consume", "token": token, "siteKey": "sk_live_corp_9f2a"})
        assert n1["payload"] == rust_payload, n1
        n2 = run_node_probe({"action": "consume", "token": token, "siteKey": "sk_live_corp_9f2a"})
        assert n2["payload"] is None, n2
        print("  OK Node consumed Rust ticket once; second -> null")

        # site-bound: wrong siteKey consumes & returns null
        st, res = http_json("POST", "/api/v1/widget/handoff-ticket", {
            "siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_1b",
        }, {**origin_headers, "X-Forwarded-For": "10.0.0.33"})
        t2 = res["ticket"]
        wrong = run_rust_consume(t2, "sk_other_site", env)
        assert wrong["payload"] is None
        again = run_rust_consume(t2, "sk_live_corp_9f2a", env)
        assert again["payload"] is None
        # default entryChannel -> widget_popout; fromUrl "" included
        p2 = json.loads(redis_cmd("GET", f"od:chat_ticket:{t2}")) if False else None
        print("  OK site mismatch -> null and ticket deleted; default entryChannel tested below")
        # create again to inspect default entryChannel + empty fromUrl
        st, res = http_json("POST", "/api/v1/widget/handoff-ticket", {
            "siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_1c",
        }, {**origin_headers, "X-Forwarded-For": "10.0.0.34"})
        p3 = json.loads(redis_cmd("GET", f"od:chat_ticket:{res['ticket']}"))
        assert p3["entryChannel"] == "widget_popout" and p3["fromUrl"] == "", p3

        # ---- T3: conversation flow + syncToken + messages sync ----
        print("=== T3 conversation + syncToken + messages sync ===")
        events = sse_post({
            "siteKey": "sk_live_corp_9f2a",
            "message": "我想了解私有化部署报价",
            "visitorUid": "vu_ticket_conv",
            "currentUrl": "https://www.liekan.ai/pricing",
            "entryChannel": "widget_embedded",
        }, {**origin_headers, "X-Forwarded-For": "10.0.0.35",
            "Authorization": "Bearer admin-preview-token-123456"})
        meta = events[0][1]
        done = events[-1][1]
        conv_id = meta["conversationId"]
        sync_token = meta["syncToken"]
        assert events[0][0] == "meta" and events[-1][0] == "done"
        assert done["engineMode"] == "bm25+trgm-fallback-persona-hybrid", done
        expected_status = "handoff_pending" if done["handoff"] else "ai_active"
        # stateless HMAC formula cross-check
        expected_token = hmac.new(VALS["JWT_SECRET"].encode(),
                                  f"sync:sk_live_corp_9f2a:{conv_id}:vu_ticket_conv".encode(),
                                  hashlib.sha256).hexdigest()
        assert sync_token == expected_token, (sync_token, expected_token)
        print("  OK syncToken matches HMAC-SHA256(JWT_SECRET, sync:siteKey:conv:visitorUid)")

        qs = urllib.parse.urlencode({"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_conv", "syncToken": sync_token})
        st, body_msgs = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?{qs}", None, origin_headers)
        assert st == 200, (st, body_msgs)
        assert body_msgs["conversationId"] == conv_id
        assert body_msgs["status"] == expected_status, (body_msgs["status"], expected_status)
        assert body_msgs["assigneeAgentName"] is None
        assert body_msgs["leadCaptured"] is False
        types = [m["senderType"] for m in body_msgs["messages"]]
        assert types == ["visitor", "ai"], types  # internal_note system message filtered
        assert body_msgs["messages"][0]["content"] == "我想了解私有化部署报价"
        assert body_msgs["messages"][1]["content"] == done["reply"]
        assert all(isinstance(m["citations"], list) for m in body_msgs["messages"])
        assert body_msgs["messages"][0]["createdAt"].endswith("Z")
        print("  OK messages:", types, "| status:", body_msgs["status"])

        # tampered token -> 403
        bad_token = sync_token[:-1] + ("0" if sync_token[-1] != "0" else "1")
        qs_bad = urllib.parse.urlencode({"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_conv", "syncToken": bad_token})
        st, er = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?{qs_bad}", None, origin_headers)
        assert st == 403 and er.get("message") == "Invalid conversation sync token", (st, er)
        print("  OK tampered syncToken -> 403")

        # missing params -> 400
        st, er = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?siteKey=sk_live_corp_9f2a", None, origin_headers)
        assert st == 400 and er.get("message") == "siteKey, visitorUid and syncToken are required", (st, er)
        print("  OK missing params -> 400")

        # after overlap window
        last_created = body_msgs["messages"][-1]["createdAt"]
        qs_after = urllib.parse.urlencode({"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_conv",
                                           "syncToken": sync_token, "after": last_created})
        st, after_res = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?{qs_after}", None, origin_headers)
        assert st == 200 and len(after_res["messages"]) >= 1, after_res
        assert after_res["messages"][-1]["id"] == body_msgs["messages"][-1]["id"]
        qs_future = urllib.parse.urlencode({"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_conv",
                                            "syncToken": sync_token, "after": "2099-01-01T00:00:00.000Z"})
        st, future_res = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?{qs_future}", None, origin_headers)
        assert st == 200 and future_res["messages"] == [], future_res
        qs_invalid = urllib.parse.urlencode({"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_conv",
                                             "syncToken": sync_token, "after": "not-a-date"})
        st, invalid_after_res = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?{qs_invalid}", None, origin_headers)
        assert st == 200 and len(invalid_after_res["messages"]) == 2, invalid_after_res
        print("  OK after overlap / future empty / invalid ignored")

        # not found (valid token for a random conversation uuid)
        fake_id = "99999999-9999-4999-8999-999999999999"
        fake_token = hmac.new(VALS["JWT_SECRET"].encode(),
                              f"sync:sk_live_corp_9f2a:{fake_id}:vu_ticket_conv".encode(),
                              hashlib.sha256).hexdigest()
        qs_fake = urllib.parse.urlencode({"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_ticket_conv", "syncToken": fake_token})
        st, er = http_json("GET", f"/api/v1/widget/conversations/{fake_id}/messages?{qs_fake}", None, origin_headers)
        assert st == 404 and er.get("message") == "Conversation not found", (st, er)
        print("  OK unknown conversation -> 404")

        # origin denied -> 403 coded
        st, er = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?{qs}", None,
                           {**origin_headers, "Origin": "https://evil.example.com"})
        assert st == 403 and er.get("code") == "ORIGIN_NOT_ALLOWED", (st, er)
        print("  OK origin denied -> 403")

        # ---- T4: ownership-checked conversationId in ticket payload ----
        print("=== T4 handoff-ticket ownership check ===")
        st, res = http_json("POST", "/api/v1/widget/handoff-ticket", {
            "siteKey": "sk_live_corp_9f2a",
            "visitorUid": "vu_ticket_conv",
            "conversationId": conv_id,
            "fromUrl": "https://www.liekan.ai/chat",
        }, {**origin_headers, "X-Forwarded-For": "10.0.0.36"})
        assert st == 200, res
        p4 = json.loads(redis_cmd("GET", f"od:chat_ticket:{res['ticket']}"))
        assert p4.get("conversationId") == conv_id, p4
        # not owned (wrong visitorUid) -> conversationId omitted
        st, res = http_json("POST", "/api/v1/widget/handoff-ticket", {
            "siteKey": "sk_live_corp_9f2a",
            "visitorUid": "vu_other_visitor",
            "conversationId": conv_id,
        }, {**origin_headers, "X-Forwarded-For": "10.0.0.37"})
        p5 = json.loads(redis_cmd("GET", f"od:chat_ticket:{res['ticket']}"))
        assert "conversationId" not in p5, p5
        print("  OK owned conversation kept; unowned dropped")

        print("\nHANDOFF TICKET + SYNC E2E: ALL PASS")
    finally:
        proc.terminate()
        try:
            out, _ = proc.communicate(timeout=5)
        except Exception:
            proc.kill()
            out = ""
        errs = [l for l in (out or "").splitlines() if "ERROR" in l]
        if errs:
            print("server errors:\n" + "\n".join(errs[-5:]))


if __name__ == "__main__":
    main()
