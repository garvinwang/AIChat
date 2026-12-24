#!/usr/bin/env python3
"""E2E test for POST /api/v1/widget/chat/stream (P1 2.2 + P2 local AI runtime).

Runs fully without the legacy Python ai-engine:
- T1 streaming happy path with a DB-configured OpenAI-compatible mock provider
- T1b admin preview exposes engineMode/toolCalls/prompt fields
- T2 human_active short-circuit (no LLM call, no ai message)
- T3 LLM provider unreachable -> deterministic fallback stream + persist
- T4 invalid payload -> 400; T5 origin not allowed -> 403
"""
import json
import os
import subprocess
import threading
import time
import urllib.request
import urllib.error
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
DB_NAME = "omnidesk_stream_test"
PORT = 3101
MOCK_PORT = 8123
BASE = f"http://127.0.0.1:{PORT}"
TENANT = "11111111-1111-4111-8111-111111111111"
P_LLM = "ffffffff-ffff-4fff-8fff-000000000001"

ai_calls = {"stream": 0, "respond": 0}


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
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        if self.path == "/v1/chat/completions":
            ai_calls["stream"] += 1
            body = json.loads(raw or b"{}")
            if body.get("stream"):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                for piece in ["支持私有化部署，", "我们提供 Docker / Kubernetes 交付。"]:
                    payload = json.dumps({"choices": [{"delta": {"content": piece}}]}, ensure_ascii=False)
                    self.wfile.write(f"data: {payload}\n\n".encode())
                    self.wfile.flush()
                    time.sleep(0.15)
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            self._send_json(200, {
                "choices": [{"message": {"content": "默认回复"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 20},
            })
        else:
            self._send_json(404, {"error": "not found"})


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


def psql(sql, db=DB_NAME):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db, "-At", "-F", "\t", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def seed_provider():
    psql(f"DELETE FROM ai_providers WHERE tenant_id='{TENANT}'")
    models = json.dumps([{"id": "chat-model", "capabilities": ["chat"]}]).replace("'", "''")
    psql(
        "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
        "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status) VALUES ("
        f"'{P_LLM}', '{TENANT}', 'MockLLM', 'openai_compatible', 'http://127.0.0.1:{MOCK_PORT}/v1', "
        f"'', 'masked', '{models}'::jsonb, NULL, 8000, 0, true, 'healthy')"
    )


def sse_post(payload, extra_headers=None):
    req = urllib.request.Request(
        BASE + "/api/v1/widget/chat/stream",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", **(extra_headers or {})},
        method="POST",
    )
    events = []
    try:
        resp = urllib.request.urlopen(req, timeout=30)
    except urllib.error.HTTPError as e:
        return e.code, [], e.read().decode()
    headers = {k.lower(): v for k, v in resp.headers.items()}
    start = time.time()
    cur_event = None
    cur_data = []
    while True:
        line = resp.readline()
        if not line:
            break
        text = line.decode("utf-8").rstrip("\n")
        if text == "":
            if cur_event is not None:
                events.append({"event": cur_event, "data": json.loads("\n".join(cur_data)), "t": round(time.time() - start, 3)})
            cur_event = None
            cur_data = []
        elif text.startswith("event:"):
            cur_event = text[6:].strip()
        elif text.startswith("data:"):
            cur_data.append(text[5:].strip())
    return resp.status, events, headers


def main():
    subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                    "-c", f"DROP DATABASE IF EXISTS {DB_NAME};", "-c", f"CREATE DATABASE {DB_NAME} TEMPLATE omnidesk_demo_rust;"],
                   check=True, capture_output=True)
    pw = VALS.get("REDIS_PASSWORD", "")
    subprocess.run(["docker", "exec", "-e", f"REDISCLI_AUTH={pw}", "omnidesk-redis", "redis-cli", "-n", "3", "FLUSHDB"],
                   check=True, capture_output=True)

    mock = HTTPServer(("127.0.0.1", MOCK_PORT), MockAi)
    mock_thread = threading.Thread(target=mock.serve_forever, daemon=True)
    mock_thread.start()

    seed_provider()

    env = os.environ.copy()
    db_url = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0] + "/" + DB_NAME
    redis_url = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0] + "/3"
    env.update({
        "DATABASE_URL": db_url,
        "REDIS_URL": redis_url,
        "API_PORT": str(PORT),
        # dead legacy engine URL: must not be used at all
        "AI_ENGINE_URL": "http://127.0.0.1:9",
        "STORAGE_DIR": "/tmp/omnidesk-p0-storage",
        "SEED_DEMO_DATA": "false",
    })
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
            raise RuntimeError("server did not become ready")

        # ---- Test 1: streaming happy path ----
        print("=== T1 streaming happy path (local AI + mock OpenAI provider) ===")
        status, events, headers = sse_post({
            "siteKey": "sk_live_corp_9f2a",
            "message": "你们支持私有化部署吗？",
            "visitorUid": "vu_stream_1",
            "currentUrl": "https://www.liekan.ai/pricing",
            "entryChannel": "widget_embedded",
        }, {"Origin": "https://www.liekan.ai", "Host": "www.liekan.ai", "X-Forwarded-For": "10.0.0.21"})
        names = [e["event"] for e in events]
        print("  status:", status, "| headers:", {k: v for k, v in headers.items() if k in ("content-type", "cache-control", "x-accel-buffering", "connection")})
        print("  events:", names)
        assert status == 200, status
        assert names[0] == "meta" and names[-1] == "done"
        assert names == ["meta", "status", "delta", "delta", "done"], names
        assert headers.get("content-type", "").startswith("text/event-stream")
        assert headers.get("x-accel-buffering") == "no"
        assert headers.get("cache-control") == "no-cache, no-transform"
        meta, done = events[0]["data"], events[-1]["data"]
        assert len(meta["conversationId"]) == 36 and len(meta["syncToken"]) == 64
        assert done["status"] == "ai_active" and done["reply"] == "支持私有化部署，我们提供 Docker / Kubernetes 交付。"
        assert 0.78 <= done["confidence"] <= 0.99 and done["sentiment"] == "高意向"
        assert done["handoff"] is False and done["handoffReason"] is None and done["toolCalls"] == []
        assert done["showLeadCard"] is True and done["leadCaptured"] is False
        assert done["personaName"] and done["personaTitle"]
        assert "engineMode" not in done  # hidden for non-admin preview
        assert isinstance(done["citations"], list)
        assert events[-1]["t"] - events[0]["t"] >= 0.25, [e["t"] for e in events]
        assert ai_calls["stream"] == 1
        conv_id = meta["conversationId"]
        rows = psql(f"SELECT sender_type, content, confidence::text, lead_card_shown FROM messages WHERE conversation_id='{conv_id}' ORDER BY created_at")
        print("  db messages:", rows.splitlines())
        conf3 = f"{done['confidence']:.3f}"
        assert f"ai\t{done['reply']}\t{conf3}\tt" in rows, rows
        conv = psql(f"SELECT status, ai_confidence_avg::text, sentiment, summary, ai_turn_count, lead_card_shown_count, lead_card_first_turn, visitor_turn_count FROM conversations WHERE id='{conv_id}'")
        print("  db conversation:", conv)
        assert conv.split("\t")[:3] == ["ai_active", conf3, "高意向"]
        assert conv.split("\t")[4:] == ["1", "1", "1", "1"]

        # admin preview shows engineMode/toolCalls
        print("=== T1b admin preview exposes engineMode ===")
        status, events, _ = sse_post({
            "siteKey": "sk_live_corp_9f2a",
            "message": "支持私有化部署吗",
            "visitorUid": "vu_stream_1b",
            "entryChannel": "widget_embedded",
        }, {"Origin": "https://www.liekan.ai", "Host": "www.liekan.ai", "X-Forwarded-For": "10.0.0.22",
            "Authorization": "Bearer admin-preview-token-123456"})
        done = events[-1]["data"]
        assert done["engineMode"] == "llm(chat-model)+bm25+trgm-fallback", done
        assert done["toolCalls"] == []
        assert done["promptName"]
        assert isinstance(done["kbHitCount"], int)
        print("  OK admin-preview engineMode:", done["engineMode"])

        # ---- Test 2: human_active short-circuit ----
        print("=== T2 human_active short-circuit (seeded conv c5) ===")
        before_calls = ai_calls["stream"]
        status, events, _ = sse_post({
            "siteKey": "sk_live_saas_4c8b",
            "message": "我再补充一个 PDF 上传的问题",
            "conversationId": "44444444-4444-4444-8444-444444444405",
            "visitorUid": "vu_stream_2",
            "entryChannel": "widget_embedded",
        }, {"Origin": "https://app.liekan.ai", "Host": "app.liekan.ai", "X-Forwarded-For": "10.0.0.23"})
        names = [e["event"] for e in events]
        print("  events:", names, "| done.status:", events[-1]["data"]["status"])
        assert status == 200 and names == ["meta", "delta", "done"], names
        done = events[-1]["data"]
        assert done["status"] == "human_active" and done["confidence"] == 1
        assert done["showLeadCard"] is False and done["citations"] == []
        assert done["reply"] == "您的补充消息已同步给正在跟进您的专属方案顾问，请稍候片刻。"
        assert ai_calls["stream"] == before_calls, "LLM must not be called for human_active"
        c5_ai_msgs = psql("SELECT count(*) FROM messages WHERE conversation_id='44444444-4444-4444-8444-444444444405' AND sender_type='ai'")
        assert c5_ai_msgs == "0", c5_ai_msgs
        print("  OK no AI call, no ai message")

        # ---- Test 3: LLM provider unreachable -> deterministic fallback stream ----
        print("=== T3 LLM provider unreachable -> deterministic fallback ===")
        mock.shutdown()
        mock.server_close()
        status, events, _ = sse_post({
            "siteKey": "sk_live_corp_9f2a",
            "message": "请问报价方案",
            "visitorUid": "vu_stream_3",
            "entryChannel": "widget_embedded",
        }, {"Origin": "https://www.liekan.ai", "Host": "www.liekan.ai", "X-Forwarded-For": "10.0.0.24",
            "Authorization": "Bearer admin-preview-token-123456"})
        names = [e["event"] for e in events]
        print("  events count:", len(names), names[:4], names[-1])
        assert status == 200 and names[0] == "meta" and names[1] == "status" and names[-1] == "done"
        assert names.count("delta") >= 1
        done = events[-1]["data"]
        assert done["engineMode"] == "bm25+trgm-fallback-persona-hybrid", done
        assert done["reply"]
        conv_id3 = events[0]["data"]["conversationId"]
        expected_status = "handoff_pending" if done["handoff"] else "ai_active"
        conv3 = psql(f"SELECT status FROM conversations WHERE id='{conv_id3}'")
        assert conv3 == expected_status, (conv3, expected_status, done["handoff"])
        ai_rows = psql(f"SELECT content FROM messages WHERE conversation_id='{conv_id3}' AND sender_type='ai' ORDER BY created_at")
        assert ai_rows == done["reply"], (ai_rows, done["reply"])
        if done["handoff"]:
            sys_msgs = psql(f"SELECT content, internal_note FROM messages WHERE conversation_id='{conv_id3}' AND sender_type='system'")
            assert "internal_note" not in sys_msgs and sys_msgs.endswith("\tt"), sys_msgs
        print("  OK deterministic fallback persisted; status:", conv3)

        # ---- Test 4: invalid payload ----
        print("=== T4 invalid payload ===")
        status, _, body = sse_post({"siteKey": "sk_live_corp_9f2a", "message": ""})
        assert status == 400 and json.loads(body) == {"message": "Invalid chat payload"}

        # ---- Test 5: origin not allowed ----
        print("=== T5 origin not allowed ===")
        status, _, body = sse_post({
            "siteKey": "sk_live_corp_9f2a", "message": "hi", "visitorUid": "vu_stream_5",
        }, {"Origin": "https://evil.example.com", "Host": "www.liekan.ai", "X-Forwarded-For": "10.0.0.25"})
        b = json.loads(body)
        assert status == 403 and b.get("code") == "ORIGIN_NOT_ALLOWED" and "未在站点「企业官网」的允许嵌入白名单中" in b.get("message", "")

        print("\nWIDGET STREAM E2E: ALL PASS")
    finally:
        proc.terminate()
        try:
            out, _ = proc.communicate(timeout=5)
        except Exception:
            proc.kill()
            out = ""
        if out:
            errs = [l for l in out.splitlines() if "ERROR" in l]
            if errs:
                print("server errors:\n" + "\n".join(errs[-5:]))


if __name__ == "__main__":
    main()
