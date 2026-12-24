#!/usr/bin/env python3
"""E2E + Python parity test for task 3.3 (persona / conversation state machine).

Compares Rust `gateway-probe` (ai_chat module) and Python apps/ai-engine/app/main.py for:
- scrub_pii, lead detection (phone/Chinese digits/wechat), frontstage jargon stripping
- prompt profile + marketing config normalization, system prompt construction, history handling
- deterministic reply branches (detected lead, handoff, billing guardrail, order, objection,
  KB hit, no-hit marketing/service/captured) and lead-card/followup timing
- live LLM respond (scrub PII, jargon cleaning, engineMode/model, temperature override, failure)
- streaming event sequence (status/delta/done) for LLM / empty stream / failure / deterministic
- Rust HTTP endpoints POST /v1/chat/respond and POST /v1/chat/stream
"""
import base64
import hashlib
import http.client
import json
import os
import subprocess
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_chat_rust"
NODE_DB = "omnidesk_chat_py"
MOCK_PORT = 18330
RUST_PORT = 3114
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_SITE = "22222222-2222-4222-8222-222222222201"
DOCS_SITE = "22222222-2222-4222-8222-222222222203"
EMPTY_SITE = "33333333-3333-4333-8333-333333333333"
INTERNAL_TOKEN = "test-internal-token-3-3"

P_LLM = "cccccccc-cccc-4ccc-8ccc-000000000001"
P_EMB = "cccccccc-cccc-4ccc-8ccc-000000000002"

LLM_RAW_REPLY = (
    "您好，防幻觉护栏与Hybrid RAG显示置信度85%，请联系 13812345678 或 test@example.com，"
    "订单 ORD-20261204 顺丰 SF1234567890"
)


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
AES_KEY = hashlib.sha256(VALS.get("APP_MASTER_KEY", "").encode("utf-8")).digest()
HOST_DB_PASS = urllib.parse.urlparse(VALS["DATABASE_URL"]).password or ""
PY_DB_URL = f"postgresql://omnidesk:{HOST_DB_PASS}@postgres:5432/{NODE_DB}"

with open(os.path.join(ROOT, "rust", "scripts", "parity_ai_gateway.py")) as f:
    PY_PROBE_SCRIPT = f.read()


def enc_secret(plain: str) -> str:
    if not plain:
        return ""
    iv = os.urandom(12)
    ct = AESGCM(AES_KEY).encrypt(iv, plain.encode("utf-8"), None)
    data, tag = ct[:-16], ct[-16:]
    b64 = lambda b: base64.b64encode(b).decode("ascii")
    return f"v1:{b64(iv)}:{b64(tag)}:{b64(data)}"


def psql(sql, db):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db, "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:300]}")
    return p.stdout.strip()


def exec_both(sql):
    psql(sql, RUST_DB)
    psql(sql, NODE_DB)


def base_for(target, scenario):
    host = "127.0.0.1" if target == "rust" else "host.docker.internal"
    return f"http://{host}:{MOCK_PORT}/mock/{scenario}"


def seed_target(db, target):
    psql("DELETE FROM ai_usage_logs; DELETE FROM ai_scene_routes; DELETE FROM ai_providers;", db)
    providers = [
        (P_LLM, "MockLLM", "llm", "sk-llm-secret",
         [{"id": "chat-model", "capabilities": ["chat"]}], {"X-LLM": "llm-extra"}),
        (P_EMB, "EmbedProvider", "emb", "sk-emb-secret",
         [{"id": "small-embed", "capabilities": ["embedding"]}], {}),
    ]
    for i, (pid_, name, scenario, key, models, extra) in enumerate(providers):
        models_json = json.dumps(models, ensure_ascii=False).replace("'", "''")
        extra_sql = "NULL" if not extra else "'" + enc_secret(json.dumps(extra)) + "'"
        psql(
            "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
            "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status, created_at) VALUES ("
            f"'{pid_}', '{TENANT}', '{name}', 'openai_compatible', '{base_for(target, scenario)}', "
            f"'{enc_secret(key)}', 'masked', '{models_json}'::jsonb, {extra_sql}, 8000, 1, true, 'healthy', "
            f"NOW() - interval '{60 - i} minutes')",
            db,
        )

    def route(scene, primary, model, enabled=True):
        p_sql = f"'{primary}'" if primary else "NULL"
        m_sql = f"'{model}'" if model else "NULL"
        psql(
            "INSERT INTO ai_scene_routes (tenant_id, site_id, scene, primary_provider_id, primary_model, "
            "fallback_provider_id, fallback_model, temperature, max_tokens, timeout_ms, daily_token_limit, enabled) VALUES ("
            f"'{TENANT}', NULL, '{scene}', {p_sql}, {m_sql}, NULL, NULL, 0.2, 1024, 20000, NULL, {str(enabled).lower()})",
            db,
        )

    route("chat_reply", P_LLM, "chat-model", enabled=True)
    route("embedding", P_EMB, "small-embed", enabled=False)
    route("rerank", None, None, enabled=False)


def set_chat_route(enabled):
    for db in (RUST_DB, NODE_DB):
        psql(
            "UPDATE ai_scene_routes SET enabled=" + ("true" if enabled else "false")
            + f" WHERE tenant_id='{TENANT}' AND site_id IS NULL AND scene='chat_reply'",
            db,
        )


# ---------------- mock LLM ----------------

class MockState:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests = []

    def reset(self):
        with self.lock:
            self.requests = []

    def snapshot(self):
        with self.lock:
            return list(self.requests)

    def record(self, method, path, headers, body):
        h = {k.lower(): v for k, v in headers.items()}
        with self.lock:
            self.requests.append({"method": method, "path": path, "headers": h, "body": body})


MOCK = MockState()


class MockHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send_json(self, code, obj):
        raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)
        self.close_connection = True

    def _send_text(self, code, text):
        raw = text.encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)
        self.close_connection = True

    def _send_sse(self, chunks):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        for piece in chunks:
            payload = json.dumps({"choices": [{"delta": {"content": piece}}]}, ensure_ascii=False)
            self.wfile.write(f"data: {payload}\n\n".encode("utf-8"))
            self.wfile.flush()
            time.sleep(0.005)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def _handle(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        raw = self.rfile.read(length) if length else b""
        try:
            body = json.loads(raw.decode("utf-8")) if raw else None
        except Exception:
            body = raw.decode("utf-8", "replace")
        MOCK.record(self.command, self.path, self.headers, body)
        path = urllib.parse.urlsplit(self.path).path
        auth = self.headers.get("Authorization", "")

        if path == "/mock/emb/embeddings":
            self._send_json(200, {"data": [{"index": 0, "embedding": [3, 4, 0]}], "usage": {"prompt_tokens": 4}})
            return

        if path == "/mock/llm/chat/completions":
            if auth != "Bearer sk-llm-secret":
                self._send_text(401, "bad llm auth")
                return
            messages = (body or {}).get("messages") or []
            last_user = ""
            for m in messages:
                if m.get("role") == "user":
                    last_user = m.get("content") or ""
            if body.get("stream"):
                if "stream-fail" in last_user:
                    self._send_text(500, "llm stream boom")
                    return
                if "empty-stream" in last_user:
                    self._send_sse([])
                    return
                self._send_sse(["LLM ", "流式", "回复"])
                return
            if "llm-fail" in last_user:
                self._send_text(500, "llm boom")
                return
            self._send_json(200, {
                "choices": [{"message": {"content": LLM_RAW_REPLY}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 20},
            })
            return
        self._send_json(404, {"error": "not found"})

    do_GET = _handle
    do_POST = _handle


def start_mock():
    srv = ThreadingHTTPServer(("0.0.0.0", MOCK_PORT), MockHandler)
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


# ---------------- probes & comparisons ----------------

def rust_env(env_extra=None, db=RUST_DB):
    base_db = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    env = os.environ.copy()
    for k in ["LLM_API_KEY", "LLM_BASE_URL", "LLM_MODEL", "OPENAI_API_KEY"]:
        env.pop(k, None)
    env["DATABASE_URL"] = f"{base_db}/{db}"
    env["APP_MASTER_KEY"] = VALS.get("APP_MASTER_KEY", "")
    env["NODE_ENV"] = "development"
    if env_extra:
        env.update(env_extra)
    return env


def run_rust_probe(payload):
    p = subprocess.run(
        [RUST_BIN, "--mode", "gateway-probe"], cwd=ROOT, env=rust_env(),
        input=json.dumps(payload, ensure_ascii=False), capture_output=True, text=True, timeout=180,
    )
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    for line in reversed(lines):
        try:
            return json.loads(line)
        except Exception:
            continue
    raise RuntimeError(f"rust probe failed: rc={p.returncode}\nstdout={p.stdout[-1500:]}\nstderr={p.stderr[-1000:]}")


def run_py_probe(payload):
    envs = {"LLM_API_KEY": "", "OPENAI_API_KEY": "", "LLM_BASE_URL": "", "LLM_MODEL": ""}
    cmd = ["docker", "exec", "-i", "-e", f"DATABASE_URL={PY_DB_URL}",
           "-e", f"APP_MASTER_KEY={VALS.get('APP_MASTER_KEY', '')}"]
    for k, v in envs.items():
        cmd += ["-e", f"{k}={v}"]
    cmd += ["omnidesk-ai-engine", "python", "-c", PY_PROBE_SCRIPT]
    p = subprocess.run(
        cmd, input=json.dumps(payload, ensure_ascii=False), capture_output=True, text=True, timeout=180,
    )
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    for line in reversed(lines):
        try:
            return json.loads(line)
        except Exception:
            continue
    raise RuntimeError(f"py probe failed: rc={p.returncode}\nstdout={p.stdout[-1500:]}\nstderr={p.stderr[-1500:]}")


def strip_latency(v):
    if isinstance(v, dict):
        return {k: strip_latency(val) for k, val in v.items() if k != "latencyMs"}
    if isinstance(v, list):
        return [strip_latency(x) for x in v]
    return v


def assert_close_json(name, a, b, tol=1e-9, path="$"):
    if isinstance(a, bool) or isinstance(b, bool):
        if a != b or type(a) is not type(b):
            raise AssertionError(f"{name} mismatch at {path}: {a!r} != {b!r}")
        return
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        if abs(float(a) - float(b)) > tol * max(1.0, abs(float(a)), abs(float(b))):
            raise AssertionError(f"{name} number mismatch at {path}: {a!r} != {b!r}")
        return
    if isinstance(a, dict) and isinstance(b, dict):
        if set(a.keys()) != set(b.keys()):
            raise AssertionError(f"{name} key mismatch at {path}: {sorted(a.keys())} != {sorted(b.keys())}")
        for k in a:
            assert_close_json(name, a[k], b[k], tol, f"{path}.{k}")
        return
    if isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            raise AssertionError(f"{name} length mismatch at {path}: {len(a)} != {len(b)}\n rust={a!r}\n py={b!r}")
        for i, (x, y) in enumerate(zip(a, b)):
            assert_close_json(name, x, y, tol, f"{path}[{i}]")
        return
    if a != b:
        raise AssertionError(f"{name} mismatch at {path}:\n  rust={a!r}\n  py  ={b!r}")


def norm_req(req):
    hdr = req["headers"]
    keep = {}
    for k in ["authorization", "content-type", "x-llm"]:
        if hdr.get(k) is not None:
            keep[k] = hdr[k]
    return {"method": req["method"], "path": req["path"], "headers": keep, "body": req["body"]}


USAGE_SQL = """SELECT COALESCE(json_agg(json_build_object(
 'scene', scene, 'providerId', provider_id::text, 'providerName', provider_name, 'model', model,
 'promptTokens', prompt_tokens, 'completionTokens', completion_tokens, 'totalTokens', total_tokens,
 'status', status, 'errorCode', left(COALESCE(error_code,''), 80), 'siteId', site_id::text)
 ORDER BY scene, status, model, COALESCE(provider_name,''), prompt_tokens, completion_tokens, provider_id::text), '[]'::json)
 FROM ai_usage_logs"""


def usage_rows(db):
    rows = json.loads(psql(USAGE_SQL, db))
    for r in rows:
        ec = r.get("errorCode") or ""
        r["errorCode"] = ec.split(":")[0].strip()
    rows.sort(key=lambda r: json.dumps(r, sort_keys=True, ensure_ascii=False))
    return rows


def run_pair(name, action, check_requests=True, check_usage=True, expect_requests=None,
             check_result=True, clear_usage=True):
    if clear_usage:
        exec_both("DELETE FROM ai_usage_logs")
    MOCK.reset()
    r = run_rust_probe(action)
    r_reqs = MOCK.snapshot()
    MOCK.reset()
    p = run_py_probe(action)
    p_reqs = MOCK.snapshot()
    if check_result:
        assert_close_json(name + " result", strip_latency(r), strip_latency(p))
    if check_requests:
        assert_close_json(name + " requests", [norm_req(x) for x in r_reqs], [norm_req(x) for x in p_reqs])
    if expect_requests is not None:
        assert len(r_reqs) == expect_requests, f"{name}: expected {expect_requests} requests, got {len(r_reqs)}"
    if check_usage:
        assert_close_json(name + " usage", usage_rows(RUST_DB), usage_rows(NODE_DB))
    print(f"  OK   {name} (requests={len(r_reqs)})")
    return r, p, r_reqs


def make_req(**over):
    r = {
        "tenantId": TENANT,
        "siteId": CORP_SITE,
        "siteName": "示例官网",
        "conversationId": "conv-test-1",
        "message": "私有化部署怎么收费",
        "hmacVerified": False,
        "currentUrl": "https://example.com/pricing",
        "history": [],
        "procedures": [],
        "policy": {
            "routerModel": "fast-router",
            "reasonerModel": "reasoner",
            "confidenceThreshold": 72,
            "refundCapCny": 500,
            "supervisorEnabled": True,
        },
        "chatMode": "hybrid",
        "marketingConfig": {},
        "promptProfile": None,
        "leadCaptured": False,
        "detectedLeadNow": None,
        "turnCount": 1,
    }
    r.update(over)
    return r


def chat_action(action, req):
    return {"action": action, "request": req}


def http_req(method, path, headers=None, payload=None, port=RUST_PORT):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    body = json.dumps(payload).encode() if payload is not None else None
    h = dict(headers or {})
    if payload is not None:
        h["Content-Type"] = "application/json"
    conn.request(method, path, body=body, headers=h)
    resp = conn.getresponse()
    data = resp.read().decode("utf-8")
    hdrs = {k.lower(): v for k, v in resp.getheaders()}
    conn.close()
    try:
        parsed = json.loads(data)
    except Exception:
        parsed = data
    return resp.status, hdrs, parsed


def parse_sse(raw):
    events = []
    for block in raw.split("\n\n"):
        if not block.strip():
            continue
        ev = None
        data_lines = []
        for line in block.splitlines():
            if line.startswith("event:"):
                ev = line[6:].strip()
            elif line.startswith("data:"):
                data_lines.append(line[5:].strip())
        if ev is not None and data_lines:
            events.append((ev, json.loads("\n".join(data_lines))))
    return events


def main():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                        "-c", f"DROP DATABASE IF EXISTS {db};", "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
                       check=True, capture_output=True)
    seed_target(RUST_DB, "rust")
    seed_target(NODE_DB, "py")
    mock_srv = start_mock()
    server = None
    try:
        # ---------------- T1 scrub / detect / jargon ----------------
        print("=== T1 scrub_pii / detect_lead / strip_jargon ===")
        scrub_texts = [
            "密钥 sk_abcdef123456 与 omd_dev_token123456 以及 whsec_abcdef 和 pk_123456",
            "电话 138-1234-5678 或 +86 139 1234 5678",
            "邮箱 test.user+tag@example.com.cn",
            "身份证 110105199001011234",
            "订单 ord-ABCD1234 运单 sf1234567890",
            "银行卡 6222021234567890123",
            "普通文本没有问题 1234",
        ]
        r, _, _ = run_pair("scrub_pii cases", [{"action": "scrub_pii", "text": t} for t in scrub_texts],
                           check_requests=False, check_usage=False)
        assert "[密钥已脱敏]" in r[0] and "omd_dev_" not in r[0]
        assert r[1] == "电话 [手机号] 或 +86 [手机号]", r[1]
        assert r[2] == "邮箱 [邮箱]"
        assert r[3] == "身份证 [身份证号]"
        assert r[4] == "订单 [订单号] 运单 [运单号]"
        assert r[5] == "银行卡 [卡号]"
        assert r[6] == "普通文本没有问题 1234"

        jargon_texts = [
            "防幻觉护栏 Hybrid RAG 置信度85% 已处理",
            "（检索置信度：72%）内容",
            "知识库置信度偏低 内容",
            "（置信度不高）测试 hybrid  rag 混合",
        ]
        r, _, _ = run_pair("strip_jargon cases", [{"action": "strip_jargon", "text": t} for t in jargon_texts],
                           check_requests=False, check_usage=False)
        assert r[0] == "专属顾问核实机制 资料库 已处理", r[0]
        assert r[1] == "内容", r[1]
        assert r[2] == "内容", r[2]
        assert r[3] == "测试 资料库 混合", r[3]

        lead_texts = [
            "我的电话 138-1234-5678",
            "电话是幺三八幺二三四五六七八哦",
            "+86 139 1234 5678 联系",
            "139.1234.5678",
            "微信：abc_12345",
            "vx: 13812345678",
            "13812345678 微信同号",
            "WX: hello123 电话 13900001111",
            "加我 wechat: zhang_san-1",
            "你好，没有联系方式",
        ]
        r, _, _ = run_pair("detect_lead cases", [{"action": "detect_lead", "text": t} for t in lead_texts],
                           check_requests=False, check_usage=False)
        assert r[0] == {"phone": "13812345678"}, r[0]
        assert r[1] == {"phone": "13812345678"}, r[1]
        assert r[2] == {"phone": "13912345678"}, r[2]
        assert r[3] == {"phone": "13912345678"}, r[3]
        assert r[4] == {"wechat": "abc_12345"}, r[4]
        assert r[5] == {"phone": "13812345678", "wechat": "13812345678"}, r[5]
        assert r[6] == {"phone": "13812345678", "wechat": "13812345678"}, r[6]
        assert r[7] == {"phone": "13900001111", "wechat": "hello123"}, r[7]
        assert r[8] == {"wechat": "zhang_san-1"}, r[8]
        assert r[9] is None
        print("  OK scrub / detect / jargon parity")

        # ---------------- T2 prompt building / config normalization ----------------
        print("=== T2 build_prompt + config normalization ===")
        # a. default hybrid
        r, _, _ = run_pair("prompt default hybrid", chat_action("persona_prompt", make_req()),
                           check_requests=True, check_usage=True, expect_requests=0)
        assert r["hasLiveLlm"] is True and r["chatMode"] == "hybrid"
        assert r["cfg"]["personaName"] == "示例官网顾问" and r["cfg"]["personaTitle"] == "专属顾问"
        assert r["cfg"]["leadTriggerTiming"] == "intent_or_turn2"
        assert r["cfg"]["phoneGuideEnabled"] is True and r["cfg"]["showCitations"] is True
        assert r["cfg"]["leadFormEnabled"] is True
        assert r["promptProfile"] is None
        assert "【参考业务资料（知识库与 FAQ）】" in r["systemPrompt"]
        assert r["messages"][0]["role"] == "system" and r["messages"][-1]["content"] == "私有化部署怎么收费"
        assert r["citations"] and r["citations"][0]["title"].startswith("《")

        # b. marketing with rich config / procedures / history / policy
        long_steps = "1. 收集需求\n2. 远程演示\n" + ("详细说明" * 80)
        hist = []
        for i in range(12):
            hist.append({"sender": "visitor" if i % 2 == 0 else "ai", "content": f"历史消息{i}"})
        hist.append({"sender": "", "senderType": "agent", "content": "  agent 消息  "})
        hist.append({"sender": "visitor", "content": "   "})
        req_mkt = make_req(
            chatMode="marketing",
            currentUrl=None,
            siteName="增长官网",
            message="想了解私有化部署和报价",
            history=hist,
            procedures=[
                {"name": "预约演示", "triggerDesc": "客户想预约", "stepsMd": long_steps, "requireAuth": True,
                 "guardrailSummary": "无", "toolNames": ["a"]},
                {"name": "申请试用", "triggerDesc": "试用申请", "stepsMd": "步骤一", "requireAuth": False},
                {"name": "P3", "triggerDesc": "t3", "stepsMd": "s3"},
                {"name": "P4", "triggerDesc": "t4", "stepsMd": "s4"},
                {"name": "P5", "triggerDesc": "t5", "stepsMd": "s5"},
                {"name": "P6", "triggerDesc": "t6", "stepsMd": "s6"},
                {"name": "P7", "triggerDesc": "t7", "stepsMd": "s7"},
            ],
            policy={"routerModel": "fast-router", "reasonerModel": "reasoner",
                    "confidenceThreshold": 80.5, "refundCapCny": 800.9, "supervisorEnabled": False},
            marketingConfig={
                "personaName": " 小海 ",
                "personaTitle": "首席增长顾问",
                "personaTone": "热情专业",
                "valueHook": "免费增长诊断",
                "slaText": "5 分钟内回电",
                "leadTriggerTiming": "first_turn",
                "highIntentKeywords": ["价格", "  ", "定制"],
                "customSystemPrompt": "你好 {{personaName}}，来自{{siteName}}，页面{{currentUrl}}，钩子{{valueHook}}，未知{{missingKey}}",
                "showCitations": True,
                "quickActions": [
                    {"enabled": False, "phoneNumber": "111"},
                    {"phoneNumber": " 400-888-9999 "},
                    {"phoneNumber": "123"},
                ],
                "leadFormConfig": {"enabled": True},
                "objectionHandling": "尊重客户，{{personaTitle}}在线解答",
            },
        )
        r, _, _ = run_pair("prompt marketing rich", chat_action("persona_prompt", req_mkt),
                           expect_requests=0)
        cfg = r["cfg"]
        assert cfg["personaName"] == "小海" and cfg["hotline"] == "400-888-9999"
        assert cfg["highIntentKeywords"] == ["价格", "定制"], cfg["highIntentKeywords"]
        assert cfg["leadFormEnabled"] is True and cfg["showCitations"] is True
        assert cfg["phoneGuideLevel"] == "proactive"
        assert cfg["leadTriggerTiming"] == "first_turn"
        assert "5 分钟内回电" in r["systemPrompt"] and cfg["hotline"] == "400-888-9999"
        assert "【可参考的业务办理流程】" in r["systemPrompt"]
        assert "P6" in r["systemPrompt"] and "P7" not in r["systemPrompt"]
        assert "[需身份认证]" in r["systemPrompt"]
        assert "页面官网页面" in r["systemPrompt"]
        assert len([m for m in r["messages"] if m["role"] != "system"]) <= 11

        # c. service + prompt profile overrides everything
        req_profile = make_req(
            chatMode="service",
            message="私有化部署怎么收费",
            promptProfile={
                "id": "pp-1",
                "name": "服务提示词",
                "slug": " svc ",
                "category": "marketing",
                "version": 3,
                "rolePrompt": "你是{{personaName}}服务{{siteName}}",
                "knowledgePrompt": "知识规范{{chatMode}}",
                "leadGuidePrompt": "留电引导{{maxReplyChars}}",
                "guardrailPrompt": "红线{{hotline}}",
                "outputStylePrompt": "风格{{personaTone}}",
                "variables": {
                    "phoneGuideEnabled": True,
                    "phoneGuideLevel": "gentle",
                    "leadTriggerTiming": "after_answer",
                    "maxReplyChars": 400,
                    "objectionHandling": "异议处理{{personaName}}",
                    "valueHookOverride": "覆盖钩子",
                    "slaTextOverride": "覆盖SLA",
                    "temperature": 0.65,
                },
            },
            marketingConfig={
                "personaName": "顾问甲",
                "customSystemPrompt": "补充{{valueHook}}与{{slaText}}",
                "highIntentKeywords": ["定制", "方案"],
                "quickActions": [{"phoneNumber": "021-12345678"}],
            },
        )
        r, _, _ = run_pair("prompt service profile", chat_action("persona_prompt", req_profile),
                           expect_requests=0)
        pp = r["promptProfile"]
        assert pp["id"] == "pp-1" and pp["slug"] == "svc" and pp["category"] == "marketing" and pp["version"] == 3
        assert pp["variables"]["temperature"] == 0.65
        assert r["cfg"]["valueHook"] == "覆盖钩子" and r["cfg"]["slaText"] == "覆盖SLA"
        assert r["cfg"]["temperatureOverride"] == 0.65
        assert r["cfg"]["phoneGuideEnabled"] is True and r["cfg"]["phoneGuideLevel"] == "gentle"
        assert r["cfg"]["leadTriggerTiming"] == "after_answer"
        assert r["cfg"]["maxReplyChars"] == 400
        assert "【当前站点服务策略】" in r["systemPrompt"]
        assert "【手机号引导与转化策略】" not in r["systemPrompt"]
        assert "【知识库问答规范】\n知识规范service" in r["systemPrompt"]
        assert "补充覆盖钩子与覆盖SLA" in r["systemPrompt"]

        # d. invalid values + empty prompt fields + phone objection
        req_invalid = make_req(
            chatMode="hybrid",
            message="我不想留电话，先在线问私有化部署",
            promptProfile={
                "id": 0,
                "name": "",
                "slug": " x ",
                "category": "custom",
                "version": "2",
                "rolePrompt": "   ",
                "knowledgePrompt": "",
                "leadGuidePrompt": "",
                "guardrailPrompt": "",
                "outputStylePrompt": "  ",
                "variables": {
                    "phoneGuideEnabled": False,
                    "phoneGuideLevel": "bad",
                    "leadTriggerTiming": "bad",
                    "maxReplyChars": "9999",
                    "objectionHandling": "",
                    "valueHookOverride": "",
                    "slaTextOverride": "",
                    "temperature": "abc",
                },
            },
            marketingConfig={
                "leadTriggerTiming": "weird",
                "showCitations": "yes",
                "leadFormConfig": {"enabled": False},
                "quickActions": "not-array",
                "highIntentKeywords": [],
            },
        )
        r, _, _ = run_pair("prompt invalid profile + objection", chat_action("persona_prompt", req_invalid),
                           expect_requests=0)
        pp = r["promptProfile"]
        assert pp["id"] is None and pp["name"] == "默认提示词" and pp["slug"] == "x" and pp["version"] == 2
        assert pp["category"] == "custom" and pp["variables"]["phoneGuideLevel"] == "balanced"
        assert pp["variables"]["leadTriggerTiming"] == "inherit"
        assert pp["variables"]["maxReplyChars"] == 1500 and pp["variables"]["temperature"] is None
        assert r["cfg"]["leadFormEnabled"] is False and r["cfg"]["showCitations"] is True
        assert r["cfg"]["phoneGuideEnabled"] is False and r["cfg"]["leadTriggerTiming"] == "intent_or_turn2"
        assert r["cfg"]["highIntentKeywords"][0] == "价格"
        assert "【实时留电状态：客户暂不方便留电】" in r["systemPrompt"]

        # e. detected lead / already captured / show lead card branches
        req_det = make_req(detectedLeadNow={"phone": "13812345678"},
                           marketingConfig={"personaTitle": "顾问乙"})
        r, _, _ = run_pair("prompt detected lead", chat_action("persona_prompt", req_det), expect_requests=0)
        assert "客户刚刚留下了 手机号 138****5678" in r["systemPrompt"]
        assert r["detectedNow"] == {"phone": "13812345678"} and r["showLeadCard"] is False
        assert r["cfg"]["personaTitle"] == "顾问乙"

        req_det_wx = make_req(detectedLeadNow={"wechat": "wx_user_1"}, message="想咨询")
        r, _, _ = run_pair("prompt detected wechat", chat_action("persona_prompt", req_det_wx), expect_requests=0)
        assert "客户刚刚留下了 微信号 wx_user_1" in r["systemPrompt"]

        req_captured = make_req(leadCaptured=True, message="私有化部署")
        r, _, _ = run_pair("prompt already captured", chat_action("persona_prompt", req_captured), expect_requests=0)
        assert "【实时留电状态：客户本会话已留电】" in r["systemPrompt"]
        assert r["showLeadCard"] is False and r["alreadyCaptured"] is True

        req_gentle = make_req(chatMode="hybrid", marketingConfig={}, promptProfile={
            "name": "p", "variables": {"phoneGuideEnabled": True, "phoneGuideLevel": "gentle",
                                       "leadTriggerTiming": "intent_or_turn2", "maxReplyChars": 300}})
        r, _, _ = run_pair("prompt gentle lead card", chat_action("persona_prompt", req_gentle), expect_requests=0)
        assert r["showLeadCard"] is True and "【温和】" in r["systemPrompt"]

        req_mkt_auto = make_req(chatMode="marketing", message="随便聊聊", turnCount=2)
        r, _, _ = run_pair("prompt marketing proactive turn2", chat_action("persona_prompt", req_mkt_auto), expect_requests=0)
        assert r["cfg"]["phoneGuideLevel"] == "proactive" and r["showLeadCard"] is True
        assert "【积极】" in r["systemPrompt"]

        # f. empty chunks -> default context
        req_empty = make_req(siteId=EMPTY_SITE, message="你们有什么服务")
        r, _, _ = run_pair("prompt empty chunks", chat_action("persona_prompt", req_empty), expect_requests=0)
        assert r["chunks"] == [] and r["topScore"] == 0.42 and r["citations"] == []
        assert "（暂无直接对应的知识片段" in r["systemPrompt"]

        # g. history dedupe / sender variants
        req_hist = make_req(
            message="当前问题",
            history=[
                {"sender": "visitor", "content": "旧问题"},
                {"sender": "ai", "content": "旧回答"},
                {"sender": "agent", "content": "人工回答"},
                {"sender": "system", "content": "忽略"},
                {"sender": "", "senderType": "visitor", "content": "senderType问题"},
                {"sender": "visitor", "content": "   "},
            ],
        )
        r, _, _ = run_pair("prompt history mapping", chat_action("persona_prompt", req_hist), expect_requests=0)
        non_sys = r["messages"][1:]
        assert non_sys == [
            {"role": "user", "content": "旧问题"},
            {"role": "assistant", "content": "旧回答"},
            {"role": "assistant", "content": "人工回答"},
            {"role": "user", "content": "senderType问题"},
            {"role": "user", "content": "当前问题"},
        ], non_sys

        req_dedupe = make_req(message="重复问题", history=[{"sender": "visitor", "content": "重复问题"}])
        r, _, _ = run_pair("prompt history dedupe last user", chat_action("persona_prompt", req_dedupe), expect_requests=0)
        assert [m["content"] for m in r["messages"][1:]] == ["重复问题"]
        print("  OK prompt building / config normalization matrix")

        # ---------------- T3 deterministic chat_respond ----------------
        print("=== T3 deterministic chat_respond branches ===")
        set_chat_route(False)
        cases = [
            ("detected phone cn digits", make_req(message="我的电话 幺三八幺二三四五六七八，想了解私有化部署")),
            ("detected wechat", make_req(message="微信 abc_12345 想问报价")),
            ("explicit handoff hybrid", make_req(message="我要转人工，私有化部署问题")),
            ("explicit handoff service", make_req(message="我要转人工", chatMode="service")),
            ("billing over cap", make_req(message="你们账单多扣了 2000 元要退款")),
            ("billing under cap", make_req(message="账单多扣了 300 元，申请退款")),
            ("billing supervisor off", make_req(message="账单多扣了 2000 元要退款",
                                                policy={"refundCapCny": 500, "supervisorEnabled": False,
                                                        "confidenceThreshold": 72})),
            ("billing default amount", make_req(message="我要退款")),
            ("order explicit id", make_req(message="ORD-abc123 物流到哪了")),
            ("order default id", make_req(message="教材什么时候发货")),
            ("phone objection", make_req(message="我不想留电话，先在线问私有化部署")),
            ("knowledge hit hybrid", make_req(message="私有化部署怎么收费")),
            ("knowledge hit marketing", make_req(message="私有化部署怎么收费", chatMode="marketing")),
            ("knowledge hit service", make_req(message="私有化部署怎么报价", chatMode="service")),
            ("no chunk hybrid", make_req(siteId=EMPTY_SITE, message="了解一下你们")),
            ("no chunk service", make_req(siteId=EMPTY_SITE, message="了解一下你们", chatMode="service")),
            ("no chunk already captured", make_req(siteId=EMPTY_SITE, message="还有别的问题", leadCaptured=True)),
            ("no chunk explicit callback request", make_req(siteId=EMPTY_SITE, message="请给我回电")),
            ("detectedLeadNow wechat", make_req(message="想了解方案", detectedLeadNow={"wechat": "wx_user_1"})),
            ("invalid chatMode", make_req(chatMode="weird", message="私有化部署怎么收费")),
            ("policy threshold", make_req(siteId=EMPTY_SITE, message="你好", chatMode="service",
                                          policy={"confidenceThreshold": 80.5, "refundCapCny": 500,
                                                  "supervisorEnabled": True})),
            ("marketing first_turn lead card", make_req(message="私有化部署怎么收费", chatMode="marketing",
                                                         marketingConfig={"leadTriggerTiming": "first_turn"})),
            ("service showCitations false", make_req(message="私有化部署", chatMode="service",
                                                     marketingConfig={"showCitations": False})),
        ]
        results = {}
        for name, req in cases:
            r, _, reqs = run_pair("respond " + name, chat_action("persona_respond", req), expect_requests=0)
            results[name] = r
            assert r["engineMode"] == f"bm25+trgm-fallback-persona-{r['engineMode'].rsplit('-persona-', 1)[1]}"
            assert isinstance(r["reply"], str) and r["reply"]
            assert isinstance(r["followups"], list) and 1 <= len(r["followups"]) <= 3, (name, r["followups"])

        r = results["detected phone cn digits"]
        assert r["sentiment"] == "高意向" and r["confidence"] == 0.94 and r["detectedLead"] == {"phone": "13812345678"}
        assert r["showLeadCard"] is False and r["handoff"] is False and len(r["toolCalls"]) == 1
        assert r["toolCalls"][0]["name"] == "lead_capture_upsert"
        assert "手机号 138****5678" in r["reply"] and "（已留电）" in r["summary"]
        assert r["followups"] == ["多久能接到顾问回电？", "我可以提前准备哪些资料？"]
        assert r["engineMode"] == "bm25+trgm-fallback-persona-hybrid"

        r = results["detected wechat"]
        assert r["detectedLead"] == {"wechat": "abc_12345"} and "微信号 abc_12345" in r["reply"]

        r = results["explicit handoff hybrid"]
        assert r["handoff"] is True and r["sentiment"] == "急迫"
        assert r["handoffReason"] == "访客主动请求转接人工坐席 · 已携带页面与对话上下文入队"
        assert "留下手机号" in r["reply"] and r["showLeadCard"] is True
        r = results["explicit handoff service"]
        assert r["handoff"] is True and "留下手机号" not in r["reply"] and r["showLeadCard"] is False

        r = results["billing over cap"]
        assert r["handoff"] is True and r["sentiment"] == "焦虑" and r["confidence"] == 0.68
        assert r["toolCalls"][0]["result"] == "overage_cny=2000, peak_source='api_key_usage'"
        assert "命中金额护栏（涉及金额 2000 元 > 自动审批上限 500 元）" in r["handoffReason"]
        r = results["billing under cap"]
        assert r["handoff"] is False and r["confidence"] == 0.91
        assert r["toolCalls"][0]["result"] == "overage_cny=300, peak_source='api_key_usage'"
        r = results["billing supervisor off"]
        assert r["handoff"] is False and r["confidence"] == 0.91
        r = results["billing default amount"]
        assert r["handoff"] is True and "涉及金额约 1280 元" in r["reply"]

        r = results["order explicit id"]
        assert r["toolCalls"][0]["args"] == "order_id='ORD-ABC123'"
        assert "**ORD-ABC123**" in r["reply"] and r["confidence"] == 0.94
        r = results["order default id"]
        assert r["toolCalls"][0]["args"] == "order_id='ORD-20261204'"

        r = results["phone objection"]
        assert r["reply"].startswith("完全理解，没关系的！") and "先供您参考一段相关说明：" in r["reply"]
        assert r["showLeadCard"] is False

        r = results["knowledge hit hybrid"]
        assert r["sentiment"] == "高意向" and r["showLeadCard"] is True
        assert "可以把手机号发给我" in r["reply"]
        assert r["citations"] and r["kbHitCount"] == len(r["citations"])
        assert r["followups"][0] == "不同版本核心区别是什么？"
        r = results["knowledge hit marketing"]
        assert r["citations"] == [] and "可以把手机号发给我" in r["reply"]
        r = results["knowledge hit service"]
        assert r["showLeadCard"] is False and "可以把手机号发给我" not in r["reply"]

        r = results["no chunk hybrid"]
        assert r["handoff"] is False and r["showLeadCard"] is False
        assert r["handoffReason"] == "后台备注：当前知识库未覆盖该细分问题，已由 AI 顾问自然承接并引导留电"
        assert "方便留个您的手机号吗" in r["reply"]
        assert r["followups"] == ["具体服务流程和周期是怎样的？", "费用大概在什么范围？", "预约专属顾问免费沟通"], r["followups"]
        r = results["no chunk service"]
        assert r["handoff"] is True and r["handoffReason"].startswith("后台备注：知识匹配分 42% 低于阈值 72%")
        r = results["no chunk already captured"]
        assert "同步备注给正在对接您的" in r["reply"] and r["followups"][0] == "多久能接到顾问回电？"
        r = results["no chunk explicit callback request"]
        assert r["showLeadCard"] is True and r["followups"] == ["具体服务流程和周期是怎样的？", "费用大概在什么范围？"]
        r = results["policy threshold"]
        assert "低于阈值 80%" in r["handoffReason"]
        print("  OK deterministic branches / lead card / followups")

        # ---------------- T4 live LLM respond ----------------
        print("=== T4 live LLM respond ===")
        set_chat_route(True)
        r, _, reqs = run_pair("respond llm default", chat_action("persona_respond", make_req()), expect_requests=1)
        expected_reply = "您好，专属顾问核实机制与资料库显示，请联系 [手机号] 或 [邮箱]，订单 [订单号] 顺丰 [运单号]"
        assert r["reply"] == expected_reply, r["reply"]
        assert r["engineMode"] == "llm(chat-model)+bm25+trgm-fallback"
        assert r["handoff"] is False and r["handoffReason"] is None
        assert r["sentiment"] == "高意向" and r["toolCalls"] == []
        assert r["showLeadCard"] is True and r["citations"]
        body = reqs[0]["body"]
        assert body["model"] == "chat-model" and body["temperature"] == 0.2 and body["max_tokens"] == 1024
        assert body["messages"][0]["role"] == "system" and "你是「示例官网」的示例官网顾问" in body["messages"][0]["content"]
        assert body["messages"][-1] == {"role": "user", "content": "私有化部署怎么收费"}
        assert reqs[0]["headers"]["authorization"] == "Bearer sk-llm-secret"
        assert reqs[0]["headers"]["x-llm"] == "llm-extra"
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["providerId"] == P_LLM and rows[0]["promptTokens"] == 10
        assert rows[0]["completionTokens"] == 20 and rows[0]["totalTokens"] == 30

        req_profile = make_req(
            message="私有化部署怎么收费",
            promptProfile={
                "id": "pp-9", "name": "专属提示词", "version": 5,
                "variables": {"phoneGuideEnabled": True, "phoneGuideLevel": "gentle",
                              "leadTriggerTiming": "after_answer", "maxReplyChars": 320,
                              "objectionHandling": "异议", "valueHookOverride": "VIP诊断",
                              "slaTextOverride": "3 分钟回电", "temperature": 0.7},
            },
            marketingConfig={"personaName": "顾问丙", "customSystemPrompt": "补充{{valueHook}}"},
        )
        r, _, reqs = run_pair("respond llm with profile", chat_action("persona_respond", req_profile), expect_requests=1)
        assert reqs[0]["body"]["temperature"] == 0.7
        assert r["promptId"] == "pp-9" and r["promptName"] == "专属提示词" and r["promptVersion"] == 5
        assert r["personaName"] == "顾问丙"
        assert "【客户婉拒留电异议处理】\n异议" in reqs[0]["body"]["messages"][0]["content"]
        assert "补充VIP诊断" in reqs[0]["body"]["messages"][0]["content"]

        req_nosup = make_req(message="私有化部署怎么收费",
                             policy={"refundCapCny": 500, "confidenceThreshold": 72, "supervisorEnabled": False})
        r, _, _ = run_pair("respond llm supervisor off", chat_action("persona_respond", req_nosup), expect_requests=1)
        assert "[手机号]" not in r["reply"] and "13812345678" in r["reply"]
        assert "专属顾问核实机制" in r["reply"] and "Hybrid RAG" not in r["reply"]

        req_det = make_req(message="电话 13812345678 私有化部署")
        r, _, _ = run_pair("respond llm detected lead", chat_action("persona_respond", req_det), expect_requests=1)
        assert r["confidence"] == 0.94 and r["showLeadCard"] is False
        assert len(r["toolCalls"]) == 1 and r["toolCalls"][0]["name"] == "lead_capture_upsert"
        assert r["detectedLead"] == {"phone": "13812345678"}
        assert "（已留电）" in r["summary"]

        req_fail = make_req(message="llm-fail 私有化部署")
        r, _, reqs = run_pair("respond llm failure fallback", chat_action("persona_respond", req_fail), expect_requests=2)
        assert r["engineMode"] == "bm25+trgm-fallback-persona-hybrid-fallback"
        assert r["reply"] and r["handoff"] is False
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["status"] == "error" and rows[0]["errorCode"] == "HTTPStatusError"

        req_ho = make_req(message="转人工，私有化部署问题")
        r, _, reqs = run_pair("respond llm explicit handoff skips llm", chat_action("persona_respond", req_ho), expect_requests=0)
        assert r["engineMode"] == "bm25+trgm-fallback-persona-hybrid" and r["handoff"] is True
        print("  OK live LLM reply / scrub / profile / failure / explicit handoff")

        # ---------------- T5 stream event parity ----------------
        print("=== T5 streaming event sequence ===")
        r, _, reqs = run_pair("stream llm", chat_action("persona_stream", make_req()), expect_requests=1)
        assert r[0] == ["status", {"text": "示例官网顾问正在输入…"}], r[0]
        assert [e[0] for e in r] == ["status", "delta", "delta", "delta", "done"]
        assert [e[1]["text"] for e in r[1:4]] == ["LLM ", "流式", "回复"]
        done = r[-1][1]
        assert done["reply"] == "LLM 流式回复" and done["engineMode"] == "llm(chat-model)+bm25+trgm-fallback"
        assert done["showLeadCard"] is True
        assert reqs[0]["body"]["stream"] is True
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["completionTokens"] == 4 and rows[0]["totalTokens"] == 4

        r, _, reqs = run_pair("stream llm empty deltas fallback", chat_action(
            "persona_stream", make_req(message="empty-stream 私有化部署")), expect_requests=1)
        assert r[0][0] == "status" and r[-1][0] == "done"
        done = r[-1][1]
        assert done["engineMode"] == "bm25+trgm-fallback-persona-hybrid"
        delta_text = "".join(e[1]["text"] for e in r if e[0] == "delta")
        assert delta_text == done["reply"]
        rows = usage_rows(RUST_DB)
        assert rows == []

        r, _, reqs = run_pair("stream llm failure fallback", chat_action(
            "persona_stream", make_req(message="stream-fail 私有化部署")), expect_requests=1)
        assert r[0][0] == "status" and r[-1][0] == "done"
        done = r[-1][1]
        assert done["engineMode"] == "bm25+trgm-fallback-persona-hybrid"
        delta_text = "".join(e[1]["text"] for e in r if e[0] == "delta")
        assert delta_text == done["reply"]
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["status"] == "error"

        set_chat_route(False)
        r, _, reqs = run_pair("stream deterministic", chat_action(
            "persona_stream", make_req(message="私有化部署怎么收费")), expect_requests=0)
        assert r[0][0] == "status" and r[-1][0] == "done"
        done = r[-1][1]
        assert done["engineMode"] == "bm25+trgm-fallback-persona-hybrid"
        deltas = [e[1]["text"] for e in r if e[0] == "delta"]
        assert len(deltas) == (len(done["reply"]) + 9) // 10
        assert "".join(deltas) == done["reply"]

        r, _, _ = run_pair("stream detected lead deterministic", chat_action(
            "persona_stream", make_req(message="电话 13812345678 怎么处理")), expect_requests=0)
        done = r[-1][1]
        assert done["detectedLead"] == {"phone": "13812345678"}
        assert done["toolCalls"][0]["name"] == "lead_capture_upsert"
        assert done["showLeadCard"] is False

        r, _, _ = run_pair("stream prompt preview personaName", chat_action(
            "persona_stream", make_req(message="私有化部署怎么收费",
                                    marketingConfig={"personaName": "预览顾问", "personaTitle": "顾问"})),
            expect_requests=0)
        assert r[0] == ["status", {"text": "预览顾问正在输入…"}]
        assert r[-1][1]["personaName"] == "预览顾问"
        print("  OK stream status/delta/done for LLM / empty / fail / deterministic")

        # ---------------- T6 HTTP endpoints ----------------
        print("=== T6 Rust /v1/chat/respond + /v1/chat/stream endpoints ===")
        set_chat_route(True)
        base_db = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
        redis_base = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
        senv = rust_env()
        senv.update({
            "DATABASE_URL": f"{base_db}/{RUST_DB}",
            "REDIS_URL": f"{redis_base}/12",
            "API_PORT": str(RUST_PORT),
            "API_HOST": "127.0.0.1",
            "INTERNAL_API_TOKEN": INTERNAL_TOKEN,
            "AI_ENGINE_URL": "http://127.0.0.1:9",
            "SEED_DEMO_DATA": "false",
        })
        logf = open("/tmp/omnidesk-ai-chat-http.log", "w")
        server = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=senv, stdout=logf, stderr=subprocess.STDOUT)
        for _ in range(120):
            try:
                st, _, _ = http_req("GET", "/api/health")
                if st == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("rust server not ready (see /tmp/omnidesk-ai-chat-http.log)")
        IH = {"X-Internal-Token": INTERNAL_TOKEN}

        st, _, body = http_req("POST", "/v1/chat/respond", {"Content-Type": "application/json"}, make_req())
        assert st == 401 and body == {"detail": "Invalid X-Internal-Token"}, (st, body)
        st, _, _ = http_req("POST", "/v1/chat/stream", {"Content-Type": "application/json"}, make_req())
        assert st == 401

        # respond live LLM parity
        req_http = make_req(message="私有化部署怎么收费")
        MOCK.reset()
        st, _, body = http_req("POST", "/v1/chat/respond", {**IH, "Content-Type": "application/json"}, req_http)
        srv_reqs = MOCK.snapshot()
        MOCK.reset()
        py_body = run_py_probe(chat_action("persona_respond", req_http))
        py_reqs = MOCK.snapshot()
        assert st == 200
        assert_close_json("http chat respond", strip_latency(body), strip_latency(py_body))
        assert_close_json("http chat respond requests", [norm_req(x) for x in srv_reqs], [norm_req(x) for x in py_reqs])

        # stream live LLM parity + headers
        MOCK.reset()
        conn = http.client.HTTPConnection("127.0.0.1", RUST_PORT, timeout=30)
        conn.request("POST", "/v1/chat/stream", body=json.dumps(req_http).encode(),
                     headers={**IH, "Content-Type": "application/json"})
        resp = conn.getresponse()
        raw_sse = resp.read().decode("utf-8")
        st_stream = resp.status
        stream_hdrs = {k.lower(): v for k, v in resp.getheaders()}
        conn.close()
        srv_reqs = MOCK.snapshot()
        MOCK.reset()
        py_events = run_py_probe(chat_action("persona_stream", req_http))
        py_reqs = MOCK.snapshot()
        assert st_stream == 200, (st_stream, raw_sse[:300])
        assert stream_hdrs.get("content-type") == "text/event-stream; charset=utf-8", stream_hdrs
        assert stream_hdrs.get("cache-control") == "no-cache"
        assert stream_hdrs.get("connection") == "keep-alive"
        assert stream_hdrs.get("x-accel-buffering") == "no"
        events = [[ev, payload] for ev, payload in parse_sse(raw_sse)]
        assert_close_json("http chat stream events", events, py_events)
        assert_close_json("http chat stream requests", [norm_req(x) for x in srv_reqs], [norm_req(x) for x in py_reqs])

        # deterministic HTTP after disabling route + cache invalidate
        set_chat_route(False)
        st, _, body = http_req("POST", "/v1/runtime/cache/invalidate", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT})
        assert st == 200
        req_det_http = make_req(message="私有化部署怎么收费")
        st, _, body = http_req("POST", "/v1/chat/respond", {**IH, "Content-Type": "application/json"}, req_det_http)
        py_body = run_py_probe(chat_action("persona_respond", req_det_http))
        assert st == 200
        assert_close_json("http chat respond deterministic", strip_latency(body), strip_latency(py_body))

        conn = http.client.HTTPConnection("127.0.0.1", RUST_PORT, timeout=30)
        conn.request("POST", "/v1/chat/stream", body=json.dumps(req_det_http).encode(),
                     headers={**IH, "Content-Type": "application/json"})
        resp = conn.getresponse()
        raw_sse = resp.read().decode("utf-8")
        assert resp.status == 200
        conn.close()
        events = [[ev, payload] for ev, payload in parse_sse(raw_sse)]
        py_events = run_py_probe(chat_action("persona_stream", req_det_http))
        assert_close_json("http chat stream deterministic", events, py_events)

        server.terminate()
        try:
            server.wait(timeout=5)
        except Exception:
            server.kill()
        server = None
        logf.close()
        print("  OK HTTP respond/stream parity + headers + token guard")

        print("\nAI CHAT STATE MACHINE PARITY E2E: ALL PASS")
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except Exception:
                server.kill()
        mock_srv.shutdown()


if __name__ == "__main__":
    main()
