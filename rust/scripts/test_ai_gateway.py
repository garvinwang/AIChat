#!/usr/bin/env python3
"""E2E + Python parity test for task 3.1 (multi-provider LLM gateway).

Runs the same mocked-provider scenarios through:
  - Rust: `omnidesk-server --mode gateway-probe` (real RuntimeResolver/ProviderGateway)
  - Python: apps/ai-engine/app/gateway.py inside the omnidesk-ai-engine container
and compares outputs, outbound HTTP requests (method/path/headers/body) and ai_usage_logs rows.
Also exercises the Rust /v1/runtime/* + /v1/embeddings HTTP endpoints.
"""
import base64
import hashlib
import http.client
import json
import os
import socket
import subprocess
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_ai_rust"
NODE_DB = "omnidesk_ai_py"
MOCK_PORT = 18310
RUST_PORT = 3112
TENANT = "11111111-1111-4111-8111-111111111111"
DOCS_SITE = "22222222-2222-4222-8222-222222222203"
SHOP_SITE = "22222222-2222-4222-8222-222222222204"
CORP_SITE = "22222222-2222-4222-8222-222222222201"
INTERNAL_TOKEN = "test-internal-token-3-1"


def pid(n):
    return f"aaaaaaaa-aaaa-4aaa-8aaa-{n:012d}"


P_A, P_B, P_C, P_D, P_E, P_F = pid(1), pid(2), pid(3), pid(4), pid(5), pid(6)
P_G, P_H, P_I, P_K = pid(7), pid(8), pid(9), pid(11)
P_FAIL, P_CUT = pid(12), pid(13)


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
        # id, name, provider_type, scenario, key, models, extra, timeout, retries, enabled, health, created_mins, api_key_override
        (P_A, "主供应商A", "openai_compatible", "primary", "sk-keyA-secret",
         [{"id": "primary-model", "capabilities": ["chat"]}, {"id": "embed-not-chat", "capabilities": ["embedding"]}],
         {"X-Extra": "extra-val"}, 8000, 1, True, "healthy", 100, None),
        (P_K, "无密钥Anthropic", "anthropic", "anthropic", "", [{"id": "claude-3", "capabilities": ["chat"]}],
         {}, 8000, 1, True, "healthy", 90, None),
        (P_B, "备用供应商B", "openai_compatible", "fallback", "sk-keyB-secret",
         [{"id": "fallback-model", "capabilities": ["chat"]}, {"id": "fallback-text-embed", "capabilities": ["embedding"]}],
         {}, 8000, 1, True, "untested", 80, None),
        (P_C, "AnthropicC", "anthropic", "anthropic", "sk-ant-secret",
         [{"id": "claude-3", "capabilities": ["chat"]}], {"X-Extra": "anthropic-extra"}, 8000, 1, True, "untested", 70, None),
        (P_D, "GeminiD", "gemini", "gemini", "gemini-key-secret",
         [{"id": "gemini-embed", "capabilities": ["embedding"]}, {"id": "gemini-pro", "capabilities": ["chat"]}],
         {}, 8000, 1, True, "untested", 60, None),
        (P_E, "EmbedOpenAI", "openai_compatible", "embed-ok", "sk-embed-secret",
         [{"id": "test-embedding-3-small", "capabilities": ["embedding"]}, {"id": "small-embed", "capabilities": ["embedding"]}],
         {}, 8000, 1, True, "untested", 50, None),
        (P_F, "EmbedFail", "openai_compatible", "embed-fail", "sk-embedfail-secret",
         [{"id": "fail-embed", "capabilities": ["embedding"]}], {}, 8000, 1, True, "untested", 40, None),
        (P_G, "DisabledProvider", "openai_compatible", "primary", "sk-disabled",
         [{"id": "disabled-model", "capabilities": ["chat"]}], {}, 8000, 1, False, "error", 30, None),
        (P_H, "RerankProvider", "openai_compatible", "primary", "sk-rerank-secret",
         [{"id": "rerank-model", "capabilities": ["rerank"]}], {}, 8000, 1, True, "untested", 20, None),
        (P_I, "OnlyEmbed", "openai_compatible", "embed-ok", "sk-onlyembed-secret",
         [{"id": "only-embed", "capabilities": ["embedding"]}], {}, 8000, 1, True, "untested", 10, None),
        (P_FAIL, "失败主供应商", "openai_compatible", "primary-fail", "sk-fail-secret",
         [{"id": "fail-model", "capabilities": ["chat"]}], {}, 8000, 1, True, "untested", 5, None),
        (P_CUT, "断流供应商", "openai_compatible", "stream-cut", "sk-cut-secret",
         [{"id": "cut-model", "capabilities": ["chat"]}], {}, 8000, 1, True, "untested", 4, None),
    ]
    for (pid_, name, ptype, scenario, key, models, extra, timeout, retries, enabled, health, mins, _ov) in providers:
        enc_key = enc_secret(key)
        extra_sql = "NULL"
        if extra:
            extra_sql = "'" + enc_secret(json.dumps(extra)) + "'"
        models_json = json.dumps(models, ensure_ascii=False).replace("'", "''")
        sql = (
            "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
            "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status, created_at) VALUES ("
            f"'{pid_}', '{TENANT}', '{name}', '{ptype}', '{base_for(target, scenario)}', '{enc_key}', 'masked', "
            f"'{models_json}'::jsonb, {extra_sql}, {timeout}, {retries}, {str(enabled).lower()}, '{health}', "
            f"NOW() - interval '{mins} minutes')"
        )
        psql(sql, db)

    def route(scene, site_id, primary, pmodel, fallback, fmodel, temp=0.2, max_tokens=1024, timeout=20000, daily=None, enabled=True):
        site_sql = f"'{site_id}'" if site_id else "NULL"
        p_sql = f"'{primary}'" if primary else "NULL"
        pm_sql = f"'{pmodel}'" if pmodel else "NULL"
        f_sql = f"'{fallback}'" if fallback else "NULL"
        fm_sql = f"'{fmodel}'" if fmodel else "NULL"
        d_sql = str(daily) if daily is not None else "NULL"
        psql(
            "INSERT INTO ai_scene_routes (tenant_id, site_id, scene, primary_provider_id, primary_model, "
            "fallback_provider_id, fallback_model, temperature, max_tokens, timeout_ms, daily_token_limit, enabled) VALUES ("
            f"'{TENANT}', {site_sql}, '{scene}', {p_sql}, {pm_sql}, {f_sql}, {fm_sql}, {temp}, {max_tokens}, "
            f"{timeout}, {d_sql}, {str(enabled).lower()})",
            db,
        )

    route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")
    route("embedding", None, P_E, "small-embed", None, None, temp=0.0, max_tokens=512, timeout=15000)
    route("rerank", None, P_H, "rerank-model", None, None, temp=0.0, max_tokens=256, timeout=10000)
    route("intent_router", None, P_A, "primary-model", None, None, temp=0.1, max_tokens=512, timeout=8000, enabled=False)
    route("agent_copilot", None, None, None, None, None, temp=0.3, max_tokens=800, timeout=15000)
    route("chat_reply", DOCS_SITE, P_B, "fallback-model", None, None, temp=0.5, max_tokens=300, timeout=12000)
    route("chat_reply", SHOP_SITE, None, None, None, None, temp=0.2, max_tokens=1024, timeout=20000)
    route("chat_reply", CORP_SITE, None, None, None, None, temp=0.2, max_tokens=1024, timeout=20000, enabled=False)


def update_route(scene, site_id, primary, pmodel, fallback=None, fmodel=None, extra_set=""):
    site_sql = f"'{site_id}'" if site_id else "NULL"
    p_sql = f"'{primary}'" if primary else "NULL"
    pm_sql = f"'{pmodel}'" if pmodel else "NULL"
    f_sql = f"'{fallback}'" if fallback else "NULL"
    fm_sql = f"'{fmodel}'" if fmodel else "NULL"
    extra = f", {extra_set}" if extra_set else ""
    exec_both(
        f"UPDATE ai_scene_routes SET primary_provider_id={p_sql}, primary_model={pm_sql}, "
        f"fallback_provider_id={f_sql}, fallback_model={fm_sql}{extra} "
        f"WHERE tenant_id='{TENANT}' AND site_id {('= ' + site_sql) if site_id else 'IS NULL'} AND scene='{scene}'"
    )


# ---------------- mock provider server ----------------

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
            time.sleep(0.008)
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
        parsed = urllib.parse.urlsplit(self.path)
        p = parsed.path
        auth = self.headers.get("Authorization", "")

        if p.startswith("/mock/gemini/"):
            if p.endswith(":generateContent"):
                self._send_json(200, {
                    "candidates": [{"content": {"parts": [{"text": "Gemini "}, {"text": "Reply"}]}}],
                    "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 6},
                })
                return
            if p.endswith(":embedContent"):
                self._send_json(200, {"embedding": {"values": [1, 2, 2]}})
                return
            if p == "/mock/gemini/models" and self.command == "GET":
                self._send_json(200, {"models": [
                    {"name": "models/gemini-pro", "displayName": "Gemini Pro"},
                    {"name": "models/text-embedding-004"},
                    {"name": ""},
                ]})
                return
            self._send_json(404, {"error": "not found"})
            return

        if p.startswith("/mock/anthropic/"):
            if p.endswith("/v1/messages"):
                self._send_json(200, {
                    "content": [
                        {"type": "text", "text": " Anthropic "},
                        {"type": "tool_use", "text": "ignored"},
                        {"type": "text", "text": "OK "},
                    ],
                    "usage": {"input_tokens": 5, "output_tokens": 9},
                })
                return
            if p.endswith("/models") and self.command == "GET":
                self._send_json(200, {"data": [
                    {"id": "claude-3", "display_name": "Claude 3"},
                    {"id": "claude-2"},
                ]})
                return
            self._send_json(404, {"error": "not found"})
            return

        if p.startswith("/mock/"):
            parts = p.split("/")
            scenario = parts[2]
            rest = "/" + "/".join(parts[3:])

            if rest == "/chat/completions":
                if scenario == "primary":
                    if auth != "Bearer sk-keyA-secret":
                        self._send_text(401, "bad auth")
                        return
                    if body.get("stream"):
                        self._send_sse(["主模型", "流式", "回复"])
                    else:
                        self._send_json(200, {
                            "choices": [{"message": {"content": " 主模型回复 OK  "}}],
                            "usage": {"prompt_tokens": 11, "completion_tokens": 7},
                        })
                    return
                if scenario == "fallback":
                    if auth != "Bearer sk-keyB-secret":
                        self._send_text(401, "bad auth")
                        return
                    if body.get("stream"):
                        self._send_sse(["备用", "回复"])
                    else:
                        self._send_json(200, {
                            "choices": [{"message": {"content": "备用模型回复"}}],
                            "usage": {"prompt_tokens": 3, "completion_tokens": 4},
                        })
                    return
                if scenario == "env":
                    self._send_json(200, {
                        "choices": [{"message": {"content": "Env 回复"}}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 2},
                    })
                    return
                if scenario == "primary-fail":
                    self._send_text(500, "primary boom")
                    return
                if scenario == "fallback-fail":
                    self._send_text(502, "fallback boom")
                    return
                if scenario == "stream-cut":
                    if body.get("stream"):
                        self.send_response(200)
                        self.send_header("Content-Type", "text/event-stream")
                        self.send_header("Content-Length", "100000")
                        self.send_header("Connection", "close")
                        self.end_headers()
                        payload = json.dumps({"choices": [{"delta": {"content": "部分"}}]}, ensure_ascii=False)
                        self.wfile.write(f"data: {payload}\n\n".encode("utf-8"))
                        self.wfile.flush()
                        time.sleep(0.05)
                        try:
                            self.connection.shutdown(socket.SHUT_WR)
                        except Exception:
                            pass
                        self.close_connection = True
                        return
                    self._send_text(500, "cut")
                    return
                self._send_json(404, {"error": "unknown chat scenario"})
                return

            if rest == "/embeddings":
                if scenario == "primary":
                    if auth != "Bearer sk-keyA-secret":
                        self._send_text(401, "bad auth")
                        return
                    self._send_json(200, {
                        "data": [{"index": 0, "embedding": [3, 4]}],
                        "usage": {"prompt_tokens": 9},
                    })
                    return
                if scenario == "fallback":
                    if auth != "Bearer sk-keyB-secret":
                        self._send_text(401, "bad auth")
                        return
                    self._send_json(200, {
                        "data": [{"index": 0, "embedding": [3, 4]}],
                        "usage": {"prompt_tokens": 5},
                    })
                    return
                if scenario == "embed-fail":
                    self._send_text(401, " invalid key \n")
                    return
                if scenario == "embed-ok":
                    if auth != "Bearer sk-embed-secret":
                        self._send_text(401, "bad embed auth")
                        return
                    model = body.get("model", "")
                    if model == "text-embedding-3-dims":
                        if "dimensions" in body:
                            self._send_json(400, {"error": "dimensions unsupported"})
                            return
                        self._send_json(200, {"data": [{"index": 0, "embedding": [0, 5]}], "usage": {"prompt_tokens": 7}})
                        return
                    if model == "big-embed":
                        self._send_json(200, {"data": [{"index": 0, "embedding": [1.0] * 1538}], "usage": {"prompt_tokens": 3}})
                        return
                    if model == "small-embed":
                        self._send_json(200, {"data": [{"index": 0, "embedding": [3.0, 4.0, 0.0]}], "usage": {"prompt_tokens": 1}})
                        return
                    inputs = body.get("input", [])
                    items = [{"index": i, "embedding": [float(i + 1), float(i + 2)]} for i in range(len(inputs))]
                    items.reverse()
                    self._send_json(200, {"data": items, "usage": {"prompt_tokens": len(inputs) * 2}})
                    return
                self._send_json(404, {"error": "unknown embed scenario"})
                return

            if rest == "/models" and self.command == "GET":
                if scenario == "primary":
                    if auth != "Bearer sk-keyA-secret":
                        self._send_text(401, "bad auth")
                        return
                    self._send_json(200, {"data": [
                        {"id": "gpt-4o"}, {"id": "bge-m3"}, {"id": "text-embedding-3-small"}, {"id": "rerank-v1"},
                    ]})
                    return
                self._send_json(404, {"error": "unknown models scenario"})
                return

            if rest == "/rerank" and scenario == "primary":
                if auth != "Bearer sk-rerank-secret":
                    self._send_text(401, "bad auth")
                    return
                self._send_json(200, {"results": [
                    {"index": 2, "relevance_score": 0.9},
                    {"index": 0, "score": 0.4},
                    {"index": 1},
                ]})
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


def run_rust_probe(payload, env_extra=None):
    p = subprocess.run(
        [RUST_BIN, "--mode", "gateway-probe"], cwd=ROOT, env=rust_env(env_extra),
        input=json.dumps(payload, ensure_ascii=False), capture_output=True, text=True, timeout=180,
    )
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    for line in reversed(lines):
        try:
            return json.loads(line)
        except Exception:
            continue
    raise RuntimeError(f"rust probe failed: rc={p.returncode}\nstdout={p.stdout[-1500:]}\nstderr={p.stderr[-1000:]}")


def run_py_probe(payload, env_extra=None):
    envs = {"LLM_API_KEY": "", "OPENAI_API_KEY": "", "LLM_BASE_URL": "", "LLM_MODEL": ""}
    if env_extra:
        envs.update(env_extra)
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
        raise AssertionError(f"{name} mismatch at {path}: {a!r} != {b!r}")


def norm_req(req):
    hdr = req["headers"]
    keep = {}
    for k in ["authorization", "x-api-key", "anthropic-version", "x-extra", "content-type"]:
        if hdr.get(k) is not None:
            keep[k] = hdr[k]
    return {"method": req["method"], "path": req["path"], "headers": keep, "body": req["body"]}


USAGE_SQL = """SELECT COALESCE(json_agg(json_build_object(
 'scene', scene, 'providerId', provider_id::text, 'providerName', provider_name, 'model', model,
 'promptTokens', prompt_tokens, 'completionTokens', completion_tokens, 'totalTokens', total_tokens,
 'status', status, 'errorCode', left(COALESCE(error_code,''), 80), 'siteId', site_id::text)
 ORDER BY scene, status, model, COALESCE(provider_name,''), prompt_tokens, completion_tokens, provider_id::text), '[]'::json)
 FROM ai_usage_logs"""


def usage_rows(db, error_prefix=True):
    rows = json.loads(psql(USAGE_SQL, db))
    for r in rows:
        ec = r.get("errorCode") or ""
        r["errorCode"] = ec.split(":")[0].strip() if error_prefix else ("<err>" if ec else "")
    rows.sort(key=lambda r: json.dumps(r, sort_keys=True, ensure_ascii=False))
    return rows


def run_pair(name, payload, env_extra=None, check_requests=True, check_usage=True, error_prefix=True,
             expect_requests=None):
    exec_both("DELETE FROM ai_usage_logs")
    MOCK.reset()
    r = run_rust_probe(payload, env_extra)
    r_reqs = MOCK.snapshot()
    MOCK.reset()
    p = run_py_probe(payload, env_extra)
    p_reqs = MOCK.snapshot()

    assert_close_json(name + " result", strip_latency(r), strip_latency(p))
    if check_requests:
        assert_close_json(name + " requests", [norm_req(x) for x in r_reqs], [norm_req(x) for x in p_reqs])
    if expect_requests is not None:
        assert len(r_reqs) == expect_requests, f"{name}: expected {expect_requests} requests, got {len(r_reqs)}"
    if check_usage:
        assert_close_json(name + " usage", usage_rows(RUST_DB, error_prefix), usage_rows(NODE_DB, error_prefix))
    print(f"  OK   {name} (requests={len(r_reqs)})")
    return r, p, r_reqs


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
    st = resp.status
    try:
        parsed = json.loads(data)
    except Exception:
        parsed = data
    return st, hdrs, parsed


MSGS = [{"role": "system", "content": "system prompt"}, {"role": "user", "content": "你好"}]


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
        # ---------------- T1 chat completion primary ----------------
        print("=== T1 chat completion primary (openai protocol + AES decrypt + extra headers) ===")
        r, _, reqs = run_pair("chat primary", {
            "action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS,
        }, expect_requests=1)
        assert r["text"] == "主模型回复 OK" and r["model"] == "primary-model"
        assert r["providerName"] == "主供应商A" and r["fallbackUsed"] is False
        assert r["promptTokens"] == 11 and r["completionTokens"] == 7
        req = reqs[0]
        assert req["body"]["model"] == "primary-model" and req["body"]["temperature"] == 0.2
        assert req["body"]["max_tokens"] == 1024 and "response_format" not in req["body"]
        assert req["headers"].get("authorization") == "Bearer sk-keyA-secret"
        assert req["headers"].get("x-extra") == "extra-val"
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["providerId"] == P_A and rows[0]["status"] == "ok"
        assert rows[0]["totalTokens"] == 18 and rows[0]["errorCode"] == ""
        print("  OK primary fields / protocol / usage log")

        # ---------------- T2 json mode + overrides ----------------
        print("=== T2 json_mode + temperature/max_tokens overrides ===")
        r, _, reqs = run_pair("chat json mode", {
            "action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS,
            "jsonMode": True, "temperatureOverride": 0.7, "maxTokensOverride": 123,
        }, expect_requests=1)
        body = reqs[0]["body"]
        assert body["response_format"] == {"type": "json_object"}
        assert body["temperature"] == 0.7 and body["max_tokens"] == 123

        # ---------------- T3 primary retries then fallback ----------------
        print("=== T3 primary failure -> retry -> fallback provider ===")
        update_route("chat_reply", None, P_FAIL, "fail-model", P_B, "fallback-model")
        r, _, reqs = run_pair("chat fallback", {
            "action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS,
        }, expect_requests=3)
        assert r["text"] == "备用模型回复" and r["model"] == "fallback-model"
        assert r["providerName"] == "备用供应商B" and r["fallbackUsed"] is True
        assert r["promptTokens"] == 3 and r["completionTokens"] == 4
        assert [x["path"] for x in reqs] == [
            "/mock/primary-fail/chat/completions", "/mock/primary-fail/chat/completions",
            "/mock/fallback/chat/completions",
        ]
        rows = usage_rows(RUST_DB)
        assert len(rows) == 2, rows
        statuses = sorted(x["status"] for x in rows)
        assert statuses == ["error", "fallback_ok"], statuses
        err_row = next(x for x in rows if x["status"] == "error")
        assert err_row["errorCode"] == "HTTPStatusError" and err_row["providerId"] == P_FAIL
        print("  OK retry count=2 + fallback ok log + error log")
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")

        # ---------------- T4 streaming primary ----------------
        print("=== T4 streaming primary success ===")
        r, _, reqs = run_pair("chat stream primary", {
            "action": "chat_stream", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS,
        }, expect_requests=1)
        assert reqs[0]["body"].get("stream") is True
        assert [e[0] for e in r] == ["delta", "delta", "delta", "meta"]
        assert [e[1] for e in r[:-1]] == ["主模型", "流式", "回复"]
        meta = r[-1][1]
        assert meta["text"] == "主模型流式回复" and meta["model"] == "primary-model"
        assert meta["providerName"] == "主供应商A" and meta["fallbackUsed"] is False
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["completionTokens"] == 3 and rows[0]["totalTokens"] == 3
        print("  OK delta sequence + meta + est_ct usage")

        # ---------------- T5 streaming fallback ----------------
        print("=== T5 streaming primary fails -> fallback stream ===")
        update_route("chat_reply", None, P_FAIL, "fail-model", P_B, "fallback-model")
        r, _, reqs = run_pair("chat stream fallback", {
            "action": "chat_stream", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS,
        }, expect_requests=2)
        assert reqs[0]["path"] == "/mock/primary-fail/chat/completions"
        assert reqs[1]["path"] == "/mock/fallback/chat/completions"
        assert [e[0] for e in r] == ["delta", "delta", "meta"]
        assert [e[1] for e in r[:-1]] == ["备用", "回复"]
        assert r[-1][1]["text"] == "备用回复" and r[-1][1]["fallbackUsed"] is True
        rows = usage_rows(RUST_DB)
        assert sorted(x["status"] for x in rows) == ["error", "fallback_ok"]
        print("  OK stream fallback")
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")

        # ---------------- T6 stream cut mid-flight ----------------
        print("=== T6 streaming error after partial deltas ===")
        update_route("chat_reply", None, P_CUT, "cut-model", None, None)
        r, _, reqs = run_pair("chat stream partial cut", {
            "action": "chat_stream", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS,
        }, expect_requests=1, error_prefix=False)
        assert [e[0] for e in r] == ["delta", "meta"], r
        assert r[0][1] == "部分"
        assert r[-1][1]["text"] == "部分" and r[-1][1]["model"] == "cut-model"
        assert r[-1][1]["providerName"] == "断流供应商" and r[-1][1]["fallbackUsed"] is False
        rows = usage_rows(RUST_DB, error_prefix=False)
        assert len(rows) == 1 and rows[0]["status"] == "error" and rows[0]["errorCode"] == "<err>"
        print("  OK partial delta preserved + error meta")
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")

        # ---------------- T7 Anthropic protocol ----------------
        print("=== T7 Anthropic chat/stream/models ===")
        update_route("chat_reply", None, P_C, "claude-3", None, None)
        anchor = [
            {"role": "system", "content": "S1"},
            {"role": "user", "content": "U"},
            {"role": "assistant", "content": "A"},
            {"role": "system", "content": "S2"},
        ]
        r, _, reqs = run_pair("anthropic chat", {
            "action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": anchor,
        }, expect_requests=1)
        assert r["text"] == "Anthropic OK" and r["promptTokens"] == 5 and r["completionTokens"] == 9
        req = reqs[0]
        assert req["path"] == "/mock/anthropic/v1/messages"
        assert req["headers"]["x-api-key"] == "sk-ant-secret"
        assert req["headers"]["anthropic-version"] == "2023-06-01"
        assert req["headers"]["x-extra"] == "anthropic-extra"
        assert req["body"]["system"] == "S1\n\nS2"
        assert req["body"]["messages"] == [{"role": "user", "content": "U"}, {"role": "assistant", "content": "A"}]
        assert req["body"]["max_tokens"] == 1024

        r, _, reqs = run_pair("anthropic stream", {
            "action": "chat_stream", "tenantId": TENANT, "scene": "chat_reply", "messages": anchor,
        }, expect_requests=1)
        assert [e[0] for e in r] == ["delta", "meta"]
        assert r[0][1] == "Anthropic OK" and r[-1][1]["text"] == "Anthropic OK"
        rows = usage_rows(RUST_DB)
        assert rows[0]["promptTokens"] == 5 and rows[0]["completionTokens"] == 9

        r, _, reqs = run_pair("anthropic fetch models", {
            "action": "fetch_models", "tenantId": TENANT, "providerId": P_C,
        }, expect_requests=1)
        assert r["ok"] is True and r["models"] == [
            {"id": "claude-3", "label": "Claude 3", "capabilities": ["chat"]},
            {"id": "claude-2", "label": "claude-2", "capabilities": ["chat"]},
        ]
        assert reqs[0]["path"] == "/mock/anthropic/v1/models"
        assert reqs[0]["headers"]["x-api-key"] == "sk-ant-secret"
        assert reqs[0]["headers"]["anthropic-version"] == "2023-06-01"
        print("  OK anthropic system/messages split + stream chunking + models")

        # anthropic without api key is not callable -> auto-pick kicks in
        update_route("chat_reply", None, P_K, "claude-3", None, None)
        r, _, _ = run_pair("anthropic missing key -> auto pick", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "chat_reply",
        }, check_requests=False, check_usage=False)
        assert r["route"]["primaryProviderId"] == P_K
        assert [a["providerId"] for a in r["attempts"]] == [P_A]
        assert r["attempts"][0]["model"] == "primary-model"
        print("  OK anthropic missing api_key not callable -> auto-pick A")
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")

        # ---------------- T8 Gemini protocol ----------------
        print("=== T8 Gemini chat/json/stream/embed/models ===")
        update_route("chat_reply", None, P_D, "gemini-pro", None, None)
        r, _, reqs = run_pair("gemini chat", {
            "action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": anchor,
        }, expect_requests=1)
        assert r["text"] == "Gemini Reply" and r["promptTokens"] == 4 and r["completionTokens"] == 6
        req = reqs[0]
        assert req["path"] == "/mock/gemini/models/gemini-pro:generateContent?key=gemini-key-secret"
        assert req["body"]["contents"] == [
            {"role": "user", "parts": [{"text": "U"}]},
            {"role": "model", "parts": [{"text": "A"}]},
        ]
        assert req["body"]["systemInstruction"] == {"parts": [{"text": "S1\n\nS2"}]}
        assert req["body"]["generationConfig"] == {"temperature": 0.2, "maxOutputTokens": 1024}

        _, _, reqs = run_pair("gemini json mode", {
            "action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply",
            "messages": MSGS, "jsonMode": True,
        }, expect_requests=1)
        assert reqs[0]["body"]["generationConfig"]["responseMimeType"] == "application/json"

        r, _, reqs = run_pair("gemini stream", {
            "action": "chat_stream", "tenantId": TENANT, "scene": "chat_reply", "messages": anchor,
        }, expect_requests=1)
        assert [e[0] for e in r] == ["delta", "meta"] and r[0][1] == "Gemini Reply"

        r, _, reqs = run_pair("gemini fetch models", {
            "action": "fetch_models", "tenantId": TENANT, "providerId": P_D,
        }, expect_requests=1)
        assert r["ok"] is True and r["models"] == [
            {"id": "gemini-pro", "label": "Gemini Pro", "capabilities": ["chat"]},
            {"id": "text-embedding-004", "label": "text-embedding-004", "capabilities": ["embedding"]},
        ]
        assert reqs[0]["path"] == "/mock/gemini/models?key=gemini-key-secret"

        update_route("embedding", None, P_D, "gemini-embed", None, None)
        r, _, reqs = run_pair("gemini embedding", {
            "action": "embed", "tenantId": TENANT, "texts": ["a", "bc"],
        }, expect_requests=2)
        assert r["model"] == "GeminiD:gemini-embed" and r["rawModel"] == "gemini-embed"
        assert r["origDim"] == 3 and len(r["vectors"]) == 2 and len(r["vectors"][0]) == 1536
        assert abs(r["vectors"][0][0] - 1.0 / 3.0) < 1e-12 and abs(r["vectors"][0][1] - 2.0 / 3.0) < 1e-12
        assert reqs[0]["path"] == "/mock/gemini/models/gemini-embed:embedContent?key=gemini-key-secret"
        assert reqs[0]["body"] == {
            "model": "models/gemini-embed",
            "content": {"parts": [{"text": "a"}]},
            "outputDimensionality": 1536,
        }
        rows = usage_rows(RUST_DB)
        assert rows[0]["promptTokens"] == 0 and rows[0]["status"] == "ok"

        r, _, reqs = run_pair("gemini test_embedding", {
            "action": "test_embedding", "tenantId": TENANT, "providerId": P_D, "model": "gemini-embed",
        }, check_requests=True, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["providerId"] == P_D and r["providerName"] == "GeminiD"
        assert r["fullModel"] == "GeminiD:gemini-embed" and r["origDim"] == 3 and r["normalizedDim"] == 1536
        print("  OK gemini protocols + embeddings + models")

        # ---------------- T9 OpenAI-compatible embeddings ----------------
        print("=== T9 OpenAI embeddings (dims/chunking/sort/400 retry/fallback) ===")
        update_route("embedding", None, P_E, "test-embedding-3-small", None, None)
        texts12 = [f"t{i}" for i in range(12)]
        r, _, reqs = run_pair("openai embeddings 12 texts", {
            "action": "embed", "tenantId": TENANT, "texts": texts12,
        }, expect_requests=2)
        assert r["model"] == "EmbedOpenAI:test-embedding-3-small" and r["rawModel"] == "test-embedding-3-small"
        assert r["origDim"] == 2 and len(r["vectors"]) == 12
        # sorted by index: first vector is [1,2] normalized over 1536
        nrm = (1.0 ** 2 + 2.0 ** 2) ** 0.5
        assert abs(r["vectors"][0][0] - 1.0 / nrm) < 1e-12 and abs(r["vectors"][0][1] - 2.0 / nrm) < 1e-12
        assert abs(r["vectors"][11][0] - 2.0 / (2.0 ** 2 + 3.0 ** 2) ** 0.5) < 1e-12  # index 1 of second chunk
        assert len(reqs[0]["body"]["input"]) == 10 and len(reqs[1]["body"]["input"]) == 2
        assert reqs[0]["body"]["dimensions"] == 1536 and reqs[1]["body"]["dimensions"] == 1536
        assert reqs[0]["headers"]["authorization"] == "Bearer sk-embed-secret"
        rows = usage_rows(RUST_DB)
        assert rows[0]["promptTokens"] == 24 and rows[0]["totalTokens"] == 24

        # 400 on dimensions -> retry without dimensions
        update_route("embedding", None, P_E, "text-embedding-3-dims", None, None)
        r, _, reqs = run_pair("embeddings dimensions 400 retry", {
            "action": "embed", "tenantId": TENANT, "texts": ["dims test"],
        }, expect_requests=2)
        assert "dimensions" in reqs[0]["body"] and "dimensions" not in reqs[1]["body"]
        assert r["origDim"] == 2 and abs(r["vectors"][0][1] - 1.0) < 1e-12
        rows = usage_rows(RUST_DB)
        assert rows[0]["promptTokens"] == 7

        # >1536 truncation
        update_route("embedding", None, P_E, "big-embed", None, None)
        r, _, _ = run_pair("embeddings big dim truncation", {
            "action": "embed", "tenantId": TENANT, "texts": ["x"],
        }, expect_requests=1)
        assert r["origDim"] == 1538 and len(r["vectors"][0]) == 1536
        expected = 1.0 / (1536 ** 0.5)
        assert abs(r["vectors"][0][0] - expected) < 1e-9

        # embedding fallback + HTTP error string parity
        update_route("embedding", None, P_F, "fail-embed", P_B, "fallback-text-embed")
        r, _, reqs = run_pair("embedding fallback", {
            "action": "embed", "tenantId": TENANT, "texts": ["fb"],
        }, expect_requests=2)
        assert r["model"] == "备用供应商B:fallback-text-embed" and r["origDim"] == 2
        assert abs(r["vectors"][0][0] - 0.6) < 1e-12 and abs(r["vectors"][0][1] - 0.8) < 1e-12
        assert reqs[0]["path"] == "/mock/embed-fail/embeddings"
        rows = usage_rows(RUST_DB)
        assert sorted(x["status"] for x in rows) == ["error", "fallback_ok"]
        r, _, _ = run_pair("test_embedding HTTP 401 error", {
            "action": "test_embedding", "tenantId": TENANT, "providerId": P_F, "model": "fail-embed",
        }, check_requests=True, check_usage=False, expect_requests=1)
        assert r["ok"] is False and r["error"] == "HTTP 401: invalid key", r
        print("  OK dims / chunking / sorting / 400 retry / truncation / fallback / HTTP error")

        # ---------------- T10 test_provider + fetch_models ----------------
        print("=== T10 test_provider + fetch_models ===")
        r, _, reqs = run_pair("fetch_models openai", {
            "action": "fetch_models", "tenantId": TENANT, "providerId": P_A,
        }, expect_requests=1)
        assert r["ok"] is True
        assert [m["id"] for m in r["models"]] == ["bge-m3", "gpt-4o", "rerank-v1", "text-embedding-3-small"]
        assert [m["capabilities"] for m in r["models"]] == [["embedding"], ["chat"], ["rerank"], ["embedding"]]
        assert reqs[0]["path"] == "/mock/primary/models"
        assert reqs[0]["headers"]["authorization"] == "Bearer sk-keyA-secret"

        r, _, reqs = run_pair("test_provider chat model", {
            "action": "test_provider", "tenantId": TENANT, "providerId": P_A, "testModel": "primary-model",
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["sample"] == "主模型回复 OK" and r["tokens"] == 18
        assert reqs[0]["body"]["model"] == "primary-model"
        assert reqs[0]["body"]["max_tokens"] == 16 and reqs[0]["body"]["temperature"] == 0.0

        r, _, reqs = run_pair("test_provider embed-only by caps", {
            "action": "test_provider", "tenantId": TENANT, "providerId": P_A, "testModel": "embed-not-chat",
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["sample"] == "向量输出正常（原始 2 维 → 标准 1536 维）" and r["tokens"] == 9
        assert reqs[0]["path"] == "/mock/primary/embeddings"
        assert reqs[0]["body"]["input"] == ["Embedding connectivity check"]

        r, _, reqs = run_pair("test_provider embed-only by name heuristic", {
            "action": "test_provider", "tenantId": TENANT, "providerId": P_A, "testModel": "bge-m3",
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and reqs[0]["path"] == "/mock/primary/embeddings"

        r, _, reqs = run_pair("test_provider models probe", {
            "action": "test_provider", "tenantId": TENANT, "providerId": P_A,
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["modelCount"] == 4 and r["sample"] == "成功连通并发现 4 个模型"

        r, _, _ = run_pair("test_provider not found", {
            "action": "test_provider", "tenantId": TENANT, "providerId": pid(999),
        }, check_requests=True, check_usage=False, expect_requests=0)
        assert r == {"ok": False, "error": "Provider not found"}

        r, _, reqs = run_pair("test_provider anthropic", {
            "action": "test_provider", "tenantId": TENANT, "providerId": P_C, "testModel": "claude-3",
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["sample"] == "Anthropic OK" and r["tokens"] == 14

        r, _, reqs = run_pair("test_provider gemini", {
            "action": "test_provider", "tenantId": TENANT, "providerId": P_D, "testModel": "gemini-pro",
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["sample"] == "Gemini Reply" and r["tokens"] == 10

        r, _, reqs = run_pair("test_provider gemini embed", {
            "action": "test_provider", "tenantId": TENANT, "providerId": P_D, "testModel": "gemini-embed",
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["sample"] == "向量输出正常（原始 3 维 → 标准 1536 维）" and r["tokens"] == 0

        # test_embedding runtime selection
        update_route("embedding", None, P_E, "small-embed", None, None)
        r, _, _ = run_pair("test_embedding runtime default", {
            "action": "test_embedding", "tenantId": TENANT,
        }, check_usage=False, expect_requests=1)
        assert r["ok"] is True and r["fullModel"] == "EmbedOpenAI:small-embed" and r["origDim"] == 3

        r, _, _ = run_pair("test_embedding unknown provider", {
            "action": "test_embedding", "tenantId": TENANT, "providerId": pid(998), "model": "m",
        }, check_usage=False, expect_requests=0)
        assert r == {"ok": False, "error": "未找到对应的 AI 供应商配置"}

        update_route("embedding", None, P_E, "small-embed", None, None, extra_set="enabled=false")
        r, _, _ = run_pair("test_embedding not configured", {
            "action": "test_embedding", "tenantId": TENANT,
        }, check_usage=False, expect_requests=0)
        assert r == {"ok": False, "configured": False, "error": "尚未配置向量化模型"}
        update_route("embedding", None, P_E, "small-embed", None, None, extra_set="enabled=true")
        print("  OK test_provider paths / errors / runtime embedding")

        # ---------------- T11 route resolution + active runtime ----------------
        print("=== T11 scene routing, site overrides, auto-pick, active runtime ===")
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")
        r, _, _ = run_pair("resolve chat global", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "chat_reply",
        }, check_requests=False, check_usage=False)
        rt = r["route"]
        assert rt == {
            "scene": "chat_reply", "siteId": None, "enabled": True, "temperature": 0.2,
            "maxTokens": 1024, "timeoutMs": 20000, "dailyTokenLimit": None,
            "primaryProviderId": P_A, "primaryProviderName": "主供应商A",
            "primaryModel": "primary-model", "fallbackModel": "fallback-model",
        }, rt
        assert r["attempts"] == [
            {"providerId": P_A, "providerName": "主供应商A", "providerType": "openai_compatible",
             "model": "primary-model", "fallback": False},
            {"providerId": P_B, "providerName": "备用供应商B", "providerType": "openai_compatible",
             "model": "fallback-model", "fallback": True},
        ], r["attempts"]

        r, _, _ = run_pair("resolve site override bound", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "chat_reply", "siteId": DOCS_SITE,
        }, check_requests=False, check_usage=False)
        assert r["route"]["siteId"] == DOCS_SITE and r["route"]["temperature"] == 0.5
        assert r["route"]["primaryProviderId"] == P_B and r["route"]["primaryModel"] == "fallback-model"
        assert len(r["attempts"]) == 1 and r["attempts"][0]["fallback"] is False

        r, _, _ = run_pair("resolve site override unbound falls through", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "chat_reply", "siteId": SHOP_SITE,
        }, check_requests=False, check_usage=False)
        assert r["route"]["siteId"] is None and r["route"]["primaryProviderId"] == P_A
        assert len(r["attempts"]) == 2

        r, _, _ = run_pair("resolve site override disabled", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "chat_reply", "siteId": CORP_SITE,
        }, check_requests=False, check_usage=False)
        assert r["route"]["siteId"] == CORP_SITE and r["route"]["enabled"] is False
        assert r["attempts"] == []

        r, _, _ = run_pair("resolve auto-pick unbound scene", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "agent_copilot",
        }, check_requests=False, check_usage=False)
        assert r["route"]["primaryProviderId"] is None
        assert len(r["attempts"]) == 1 and r["attempts"][0]["providerId"] == P_A
        assert r["attempts"][0]["model"] == "primary-model"

        r, _, _ = run_pair("resolve default route (no row) auto-pick", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "auto_analysis",
        }, check_requests=False, check_usage=False)
        assert r["route"]["temperature"] == 0.2 and r["route"]["maxTokens"] == 1024
        assert r["route"]["primaryProviderId"] is None
        assert len(r["attempts"]) == 1 and r["attempts"][0]["providerId"] == P_A

        r, _, _ = run_pair("resolve disabled route", {
            "action": "resolve_chat_attempts", "tenantId": TENANT, "scene": "intent_router",
        }, check_requests=False, check_usage=False)
        assert r["route"]["enabled"] is False and r["attempts"] == []

        r, _, _ = run_pair("active chat runtime", {
            "action": "active_chat", "tenantId": TENANT,
        }, check_requests=False, check_usage=False)
        assert r == {"configured": True, "providerName": "主供应商A", "model": "primary-model"}

        update_route("embedding", None, P_E, "small-embed", P_B, "fallback-text-embed")
        r, _, _ = run_pair("active embedding primary", {
            "action": "active_embedding", "tenantId": TENANT,
        }, check_requests=False, check_usage=False)
        assert r == {"configured": True, "providerId": P_E, "providerName": "EmbedOpenAI", "model": "small-embed"}

        update_route("embedding", None, None, None, P_B, "fallback-text-embed")
        r, _, _ = run_pair("active embedding fallback", {
            "action": "active_embedding", "tenantId": TENANT,
        }, check_requests=False, check_usage=False)
        assert r == {"configured": True, "providerId": P_B, "providerName": "备用供应商B", "model": "fallback-text-embed"}

        update_route("embedding", None, None, None, None, None, extra_set="enabled=false")
        r, _, _ = run_pair("active embedding disabled", {
            "action": "active_embedding", "tenantId": TENANT,
        }, check_requests=False, check_usage=False)
        assert r == {"configured": False, "providerId": None, "providerName": None, "model": None}
        update_route("embedding", None, P_E, "small-embed", None, None, extra_set="enabled=true")

        # cache invalidation check (same process batch)
        batch = [
            {"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS},
            {"action": "sql", "sql": f"UPDATE ai_scene_routes SET primary_model='model-v2' WHERE tenant_id='{TENANT}' AND site_id IS NULL AND scene='chat_reply'"},
            {"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS},
            {"action": "invalidate", "tenantId": TENANT},
            {"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS},
        ]
        r, _, reqs = run_pair("resolver 30s cache + invalidation", batch, expect_requests=3)
        assert r[0]["model"] == "primary-model" and r[2]["model"] == "primary-model" and r[4]["model"] == "model-v2", r
        assert [x["body"]["model"] for x in reqs] == ["primary-model", "primary-model", "model-v2"]
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")
        print("  OK routing matrix + active runtime + cache invalidation")

        # ---------------- T12 daily token budget ----------------
        print("=== T12 daily_token_limit budget ===")
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model",
                     extra_set="daily_token_limit=20")
        batch = [
            {"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS},
            {"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS},
            {"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS},
        ]
        r, _, reqs = run_pair("daily budget 20", batch, expect_requests=2)
        assert r[0] is not None and r[1] is not None and r[2] is None, r
        rows = usage_rows(RUST_DB)
        assert [x["status"] for x in rows].count("budget_blocked") == 1
        bb = next(x for x in rows if x["status"] == "budget_blocked")
        assert bb["providerId"] == P_A and bb["providerName"] == "主供应商A" and bb["model"] == "primary-model"
        assert bb["errorCode"] == "DAILY_TOKEN_LIMIT_EXCEEDED"
        assert bb["totalTokens"] == 0
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model",
                     extra_set="daily_token_limit=NULL")
        print("  OK budget threshold used<limit, budget_blocked audit log")

        # ---------------- T13 rerank ----------------
        print("=== T13 rerank ===")
        update_route("rerank", None, P_H, "rerank-model", None, None, extra_set="enabled=true")
        r, _, reqs = run_pair("rerank basic", {
            "action": "rerank", "tenantId": TENANT, "query": "q",
            "documents": ["d0", "d1", "d2"], "topN": 2,
        }, expect_requests=1)
        assert r == [[2, 0.9], [0, 0.4], [1, 0.5]], r
        assert reqs[0]["path"] == "/mock/primary/rerank"
        assert reqs[0]["headers"]["authorization"] == "Bearer sk-rerank-secret"
        assert reqs[0]["body"] == {"model": "rerank-model", "query": "q", "documents": ["d0", "d1", "d2"], "top_n": 2}
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["scene"] == "rerank" and rows[0]["status"] == "ok"

        r, _, reqs = run_pair("rerank empty docs", {
            "action": "rerank", "tenantId": TENANT, "query": "q", "documents": [], "topN": 2,
        }, expect_requests=0)
        assert r is None

        update_route("rerank", None, P_H, "rerank-model", None, None, extra_set="enabled=false")
        r, _, reqs = run_pair("rerank disabled route", {
            "action": "rerank", "tenantId": TENANT, "query": "q", "documents": ["d"], "topN": 1,
        }, expect_requests=0)
        assert r is None

        update_route("rerank", None, None, None, None, None, extra_set="enabled=true")
        r, _, _ = run_pair("rerank no primary model", {
            "action": "rerank", "tenantId": TENANT, "query": "q", "documents": ["d"], "topN": 1,
        }, check_requests=True, check_usage=True, expect_requests=0)
        assert r is None
        update_route("rerank", None, P_H, "rerank-model", None, None)
        print("  OK rerank scoring/headers/body + disabled/no-model paths")

        # ---------------- T15 Rust /v1/runtime HTTP endpoints ----------------
        print("=== T15 Rust /v1/runtime/* + /v1/embeddings endpoints ===")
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
        logf = open("/tmp/omnidesk-ai-gateway-http.log", "w")
        server = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=senv, stdout=logf, stderr=subprocess.STDOUT)
        for _ in range(120):
            try:
                st, _, _ = http_req("GET", "/api/health")
                if st == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("rust server not ready (see /tmp/omnidesk-ai-gateway-http.log)")
        IH = {"X-Internal-Token": INTERNAL_TOKEN}

        # invalid token
        st, _, body = http_req("POST", "/v1/runtime/cache/invalidate", {"Content-Type": "application/json"}, {"tenantId": None})
        assert st == 401 and body == {"detail": "Invalid X-Internal-Token"}, (st, body)
        st, _, body = http_req("POST", "/v1/runtime/cache/invalidate", {**IH, "Content-Type": "application/json"}, {"tenantId": TENANT})
        assert st == 200 and body == {"ok": True}

        # test-provider endpoint parity
        update_route("chat_reply", None, P_A, "primary-model", P_B, "fallback-model")
        MOCK.reset()
        st, _, body = http_req("POST", "/v1/runtime/test-provider", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "providerId": P_A, "testModel": "primary-model"})
        srv_reqs = MOCK.snapshot()
        assert st == 200 and body["ok"] is True and body["sample"] == "主模型回复 OK" and body["tokens"] == 18
        MOCK.reset()
        py_body = run_py_probe({"action": "test_provider", "tenantId": TENANT, "providerId": P_A, "testModel": "primary-model"})
        assert_close_json("http test-provider", strip_latency(body), strip_latency(py_body))
        assert_close_json("http test-provider requests", [norm_req(x) for x in srv_reqs],
                          [norm_req(x) for x in MOCK.snapshot()])

        # fetch-models endpoint parity
        MOCK.reset()
        st, _, body = http_req("POST", "/v1/runtime/fetch-models", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "providerId": P_D})
        srv_reqs = MOCK.snapshot()
        MOCK.reset()
        py_body = run_py_probe({"action": "fetch_models", "tenantId": TENANT, "providerId": P_D})
        assert st == 200
        assert_close_json("http fetch-models", body, py_body)
        assert_close_json("http fetch-models requests", [norm_req(x) for x in srv_reqs],
                          [norm_req(x) for x in MOCK.snapshot()])

        # embeddings endpoint parity (configured true)
        update_route("embedding", None, P_E, "small-embed", None, None, extra_set="enabled=true")
        MOCK.reset()
        st, _, body = http_req("POST", "/v1/embeddings", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "texts": ["hello", "world"], "siteId": None})
        srv_reqs = MOCK.snapshot()
        MOCK.reset()
        py_body = run_py_probe({"action": "embed", "tenantId": TENANT, "texts": ["hello", "world"]})
        assert st == 200 and body["configured"] is True
        assert_close_json("http embeddings", strip_latency({k: v for k, v in body.items() if k != "configured"}), strip_latency(py_body))
        assert_close_json("http embeddings requests", [norm_req(x) for x in srv_reqs],
                          [norm_req(x) for x in MOCK.snapshot()])

        # test-embedding endpoint parity
        MOCK.reset()
        st, _, body = http_req("POST", "/v1/runtime/test-embedding", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT})
        py_body = run_py_probe({"action": "test_embedding", "tenantId": TENANT})
        assert st == 200 and body["ok"] is True
        assert_close_json("http test-embedding", strip_latency(body), strip_latency(py_body))

        # embeddings endpoint when not configured (invalidates the 30s resolver cache)
        update_route("embedding", None, None, None, None, None, extra_set="enabled=false")
        st, _, body = http_req("POST", "/v1/runtime/cache/invalidate", {**IH, "Content-Type": "application/json"}, {"tenantId": TENANT})
        assert st == 200 and body == {"ok": True}
        st, _, body = http_req("POST", "/v1/embeddings", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "texts": ["x"], "siteId": None})
        assert st == 200 and body == {"configured": False, "vectors": [], "model": None, "origDim": 0}
        update_route("embedding", None, P_E, "small-embed", None, None, extra_set="enabled=true")
        server.terminate()
        try:
            server.wait(timeout=5)
        except Exception:
            server.kill()
        server = None
        logf.close()
        print("  OK internal endpoints + token guard + response parity")

        # ---------------- T14 env fallback (no DB providers/routes) ----------------
        print("=== T14 ENV_LLM_* fallback ===")
        env_r = {
            "LLM_API_KEY": "sk-env-key",
            "LLM_BASE_URL": base_for("rust", "env"),
            "LLM_MODEL": "env-model",
        }
        env_p = {
            "LLM_API_KEY": "sk-env-key",
            "LLM_BASE_URL": base_for("py", "env"),
            "LLM_MODEL": "env-model",
        }
        clear_sql = "DELETE FROM ai_usage_logs; DELETE FROM ai_scene_routes; DELETE FROM ai_providers;"
        exec_both(clear_sql)
        MOCK.reset()
        r = run_rust_probe({"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS}, env_r)
        r_reqs = MOCK.snapshot()
        MOCK.reset()
        p = run_py_probe({"action": "chat_completion", "tenantId": TENANT, "scene": "chat_reply", "messages": MSGS}, env_p)
        p_reqs = MOCK.snapshot()
        assert_close_json("env fallback result", strip_latency(r), strip_latency(p))
        assert_close_json("env fallback requests", [norm_req(x) for x in r_reqs], [norm_req(x) for x in p_reqs])
        assert r["providerName"] == "ENV_DEFAULT" and r["model"] == "env-model" and r["fallbackUsed"] is False
        assert r["text"] == "Env 回复" and r["promptTokens"] == 1 and r["completionTokens"] == 2
        assert r_reqs[0]["headers"]["authorization"] == "Bearer sk-env-key"
        assert r_reqs[0]["body"]["model"] == "env-model"
        assert usage_rows(RUST_DB) == usage_rows(NODE_DB)
        row = usage_rows(RUST_DB)[0]
        assert row["providerId"] is None and row["providerName"] == "ENV_DEFAULT" and row["model"] == "env-model"
        print("  OK ENV_DEFAULT provider + usage log with NULL provider_id")

        print("\nAI GATEWAY PARITY E2E: ALL PASS")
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
