#!/usr/bin/env python3
"""E2E + Python parity test for task 3.2: normalize_embedding_1536 + Hybrid RAG.

Runs identical RAG scenarios through the Rust `gateway-probe` (real
hybrid_search_chunks / find_duplicate_chunk / tokenize / normalize) and Python
`apps/ai-engine/app/rag_and_docs.py` inside the omnidesk-ai-engine container, comparing:
- token results and normalized embedding vectors
- hybrid search items (order, chunkId/sourceId/sourceTitle/sourceType/siteIds/audience/content,
  score/bm25Score/vectorScore) and engine labels
- outbound embedding/rerank requests and ai_usage_logs rows
- pgvector model scoping, site isolation, audience filter, FAQ direct retrieval/dup skip,
  bm25+trgm fallback, rerank override/invalid/empty/fail paths
- Rust HTTP endpoint POST /v1/rag/search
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
RUST_DB = "omnidesk_rag_rust"
NODE_DB = "omnidesk_rag_py"
MOCK_PORT = 18320
RUST_PORT = 3113
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_SITE = "22222222-2222-4222-8222-222222222201"
SHOP_SITE = "22222222-2222-4222-8222-222222222204"
DOCS_SITE = "22222222-2222-4222-8222-222222222203"
INTERNAL_TOKEN = "test-internal-token-3-2"

P_EMB = "bbbbbbbb-bbbb-4bbb-8bbb-000000000001"
P_RER = "bbbbbbbb-bbbb-4bbb-8bbb-000000000002"
P_EMB_FAIL = "bbbbbbbb-bbbb-4bbb-8bbb-000000000003"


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


def normalize_vec(vals, dim=1536):
    norm = sum(x * x for x in vals) ** 0.5 or 1.0
    unit = [x / norm for x in vals]
    return unit + [0.0] * (dim - len(vals))


def vec_lit(vals):
    return "[" + ",".join(f"{x:.6f}" for x in vals) + "]"


def seed_target(db, target):
    # deterministic created_at / hit counts so tie order is stable across the cloned DBs
    psql(
        "WITH ranked AS (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM knowledge_chunks) "
        "UPDATE knowledge_chunks kc SET created_at = '2026-01-01T00:00:00Z'::timestamptz - (ranked.rn || ' minutes')::interval "
        "FROM ranked WHERE kc.id = ranked.id",
        db,
    )
    psql(
        "WITH ranked AS (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM faq_documents) "
        "UPDATE faq_documents fd SET question_hit_count = 100 - ranked.rn FROM ranked WHERE fd.id = ranked.id",
        db,
    )
    # embeddings (query mock vector is raw [3,4,0] -> unit [0.6,0.8,0,...])
    model = "EmbedProvider:small-embed"
    embeds = [
        ("私有化部署方案支持%", normalize_vec([3, 4])),
        ("客服系统（AIChat）企业版%", normalize_vec([4, 3])),
        ("HMAC-SHA256%", normalize_vec([0.5, 0.5, 0.7071067811865476])),
        ("HTTP 429%", normalize_vec([0, 3, 4])),
        ("loader.js%", normalize_vec([1.5, 2.0, 4.330127018922193])),
        ("企业版套餐包含%", normalize_vec([3, 0, 4])),
        ("单租户支持绑定%", normalize_vec([2, 1])),
    ]
    for like, vec in embeds:
        psql(
            f"UPDATE knowledge_chunks SET embedding = '{vec_lit(vec)}'::vector, embedding_model = '{model}' "
            f"WHERE content LIKE '{like}'",
            db,
        )
    # different embedding_model on one chunk: excluded from vector query (still eligible for lexical)
    psql(
        f"UPDATE knowledge_chunks SET embedding = '{vec_lit(normalize_vec([3, 4]))}'::vector, embedding_model = 'Other:model' "
        "WHERE content LIKE '跨域白名单配置指南%'",
        db,
    )

    psql("DELETE FROM ai_usage_logs; DELETE FROM ai_scene_routes; DELETE FROM ai_providers;", db)
    providers = [
        (P_EMB, "EmbedProvider", "emb", "sk-emb", [{"id": "small-embed", "capabilities": ["embedding"]}], 8000),
        (P_RER, "RerankProvider", "rerank", "sk-rerank", [{"id": "rerank-model", "capabilities": ["rerank"]}], 8000),
        (P_EMB_FAIL, "EmbedFail", "emb-fail", "sk-embfail", [{"id": "small-embed", "capabilities": ["embedding"]}], 8000),
    ]
    for i, (pid_, name, scenario, key, models, timeout) in enumerate(providers):
        models_json = json.dumps(models, ensure_ascii=False).replace("'", "''")
        psql(
            "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
            "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status, created_at) VALUES ("
            f"'{pid_}', '{TENANT}', '{name}', 'openai_compatible', '{base_for(target, scenario)}', "
            f"'{enc_secret(key)}', 'masked', '{models_json}'::jsonb, NULL, {timeout}, 1, true, 'untested', "
            f"NOW() - interval '{60 - i} minutes')",
            db,
        )

    def route(scene, primary, model, enabled=True, extra=""):
        psql(
            "INSERT INTO ai_scene_routes (tenant_id, site_id, scene, primary_provider_id, primary_model, "
            "fallback_provider_id, fallback_model, temperature, max_tokens, timeout_ms, daily_token_limit, enabled) VALUES ("
            f"'{TENANT}', NULL, '{scene}', '{primary}', '{model}', NULL, NULL, 0.0, 512, 15000, NULL, {str(enabled).lower()})",
            db,
        )

    route("embedding", P_EMB, "small-embed", enabled=True)
    route("rerank", P_RER, "rerank-model", enabled=False)


def update_route(scene, primary, model, enabled=True):
    p_sql = f"'{primary}'" if primary else "NULL"
    m_sql = f"'{model}'" if model else "NULL"
    exec_both(
        f"UPDATE ai_scene_routes SET primary_provider_id={p_sql}, primary_model={m_sql}, enabled={str(enabled).lower()} "
        f"WHERE tenant_id='{TENANT}' AND site_id IS NULL AND scene='{scene}'"
    )


# ---------------- mock provider ----------------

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
            if auth != "Bearer sk-emb":
                self._send_text(401, "bad emb auth")
                return
            self._send_json(200, {"data": [{"index": 0, "embedding": [3, 4, 0]}], "usage": {"prompt_tokens": 4}})
            return
        if path == "/mock/emb-fail/embeddings":
            self._send_text(500, "embed boom")
            return
        if path == "/mock/rerank/rerank":
            if auth != "Bearer sk-rerank":
                self._send_text(401, "bad rerank auth")
                return
            q = (body or {}).get("query", "")
            if "rerank-fail" in q:
                self._send_text(500, "rerank boom")
                return
            if "rerank-invalid" in q:
                self._send_json(200, {"results": [{"index": 99, "relevance_score": 0.9}]})
                return
            if "rerank-empty" in q:
                self._send_json(200, {"results": []})
                return
            self._send_json(200, {"results": [
                {"index": 1, "relevance_score": 0.912},
                {"index": 0, "score": 0.456},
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
    for k in ["authorization", "content-type"]:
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


def run_pair(name, payload, check_requests=True, check_usage=True, expect_requests=None,
             clear_usage=True):
    if clear_usage:
        exec_both("DELETE FROM ai_usage_logs")
    MOCK.reset()
    r = run_rust_probe(payload)
    r_reqs = MOCK.snapshot()
    MOCK.reset()
    p = run_py_probe(payload)
    p_reqs = MOCK.snapshot()
    assert_close_json(name + " result", strip_latency(r), strip_latency(p))
    if check_requests:
        assert_close_json(name + " requests", [norm_req(x) for x in r_reqs], [norm_req(x) for x in p_reqs])
    if expect_requests is not None:
        assert len(r_reqs) == expect_requests, f"{name}: expected {expect_requests} requests, got {len(r_reqs)}"
    if check_usage:
        assert_close_json(name + " usage", usage_rows(RUST_DB), usage_rows(NODE_DB))
    print(f"  OK   {name} (requests={len(r_reqs)})")
    return r, p, r_reqs


def rag_action(query, site_id=None, audience=None, top_k=None, include_faqs=None):
    a = {"action": "rag_search", "tenantId": TENANT, "query": query}
    if site_id is not None:
        a["siteId"] = site_id
    if audience is not None:
        a["audience"] = audience
    if top_k is not None:
        a["topK"] = top_k
    if include_faqs is not None:
        a["includePublishedFaqs"] = include_faqs
    return a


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
        # ---------------- T1 tokenize + normalize parity ----------------
        print("=== T1 tokenize + normalize_embedding_1536 parity ===")
        texts = [
            "请问产品有哪些版本和报价？SDK v2.0",
            "如何退款 如何退款",
            "的 a ！？",
            "私有化部署方案",
            "HMAC-SHA256 身份验签规范",
            " ".join(f"词{i:02}" for i in range(40)),
        ]
        batch = [{"action": "tokenize", "text": t} for t in texts]
        r, _, _ = run_pair("tokenize cases", batch, check_requests=False, check_usage=False)
        for t, toks in zip(texts, r):
            assert isinstance(toks, list), toks
        assert r[0][:3] == ["问产", "产品", "品有"], r[0]
        assert len(r[5]) == 24

        norm_batch = [
            {"action": "normalize", "vector": [3, 4]},
            {"action": "normalize", "vector": [1.0] * 1600},
            {"action": "normalize", "vector": [0.5] * 1536},
            {"action": "normalize", "vector": []},
            {"action": "normalize", "vector": [0, 0, 0]},
            {"action": "normalize", "vector": [1, 2, 2, 4, 5]},
        ]
        r, _, _ = run_pair("normalize cases", norm_batch, check_requests=False, check_usage=False)
        assert r[0]["origDim"] == 2 and len(r[0]["vector"]) == 1536
        assert abs(r[0]["vector"][0] - 0.6) < 1e-12 and abs(r[0]["vector"][1] - 0.8) < 1e-12
        assert r[1]["origDim"] == 1600 and len(r[1]["vector"]) == 1536
        assert r[2]["origDim"] == 1536 and r[2]["vector"][0] == 0.5
        assert r[3] == {"vector": [], "origDim": 0}
        assert r[4]["origDim"] == 3 and all(x == 0.0 for x in r[4]["vector"])
        assert r[5]["origDim"] == 5 and len(r[5]["vector"]) == 1536
        print("  OK tokenize + embedding dim adaptation parity")

        # ---------------- T2 Hybrid fallback (bm25+trgm) ----------------
        print("=== T2 hybrid fallback (no embedding) ===")
        update_route("embedding", P_EMB, "small-embed", enabled=False)
        r, _, _ = run_pair("rag fallback basic", rag_action("私有化部署 方案"), expect_requests=0)
        assert r["engine"] == "bm25+trgm-fallback" and len(r["items"]) > 0
        assert r["items"][0]["sourceTitle"] == "产品版本与企业私有化报价白皮书", r["items"][0]
        assert all(0.22 <= it["score"] <= 0.98 for it in r["items"])
        assert [it["score"] for it in r["items"]] == sorted([it["score"] for it in r["items"]], reverse=True)

        r, _, _ = run_pair("rag fallback bigram query", rag_action("产品有哪些版本和报价", top_k=3), expect_requests=0)
        assert r["engine"] == "bm25+trgm-fallback" and len(r["items"]) <= 3

        r, _, _ = run_pair("rag fallback site shop public", rag_action("教材 发货 退款", site_id=SHOP_SITE, audience="public", top_k=10), expect_requests=0)
        assert all(it["sourceId"] in ("77777777-7777-4777-8777-777777777704", "bb172529-e985-4f48-a23d-2658ade291bf") or not it["siteIds"] or SHOP_SITE in it["siteIds"] for it in r["items"])
        assert all((not it["siteIds"]) or SHOP_SITE in it["siteIds"] for it in r["items"]), r["items"]
        assert all(it["audience"] == "public" for it in r["items"])
        assert any(it["sourceType"] == "faq" for it in r["items"]), "expected shop FAQ direct hit"

        r, _, _ = run_pair("rag fallback site docs public", rag_action("Widget SPA 路由", site_id=DOCS_SITE, audience="public", top_k=5), expect_requests=0)
        assert all((not it["siteIds"]) or DOCS_SITE in it["siteIds"] for it in r["items"])
        assert all(it["audience"] == "public" for it in r["items"])
        assert all(it["sourceId"] != "77777777-7777-4777-8777-777777777701" for it in r["items"])

        # audience filter: authenticated source 7703 only visible when audience != public
        r_noaud, _, _ = run_pair("rag fallback site 202 no audience", rag_action("账单 发票 额度", site_id="22222222-2222-4222-8222-222222222202", top_k=10), expect_requests=0)
        assert any(it["sourceId"] == "77777777-7777-4777-8777-777777777703" for it in r_noaud["items"])
        r_pub, _, _ = run_pair("rag fallback site 202 public only", rag_action("账单 发票 额度", site_id="22222222-2222-4222-8222-222222222202", audience="public", top_k=10), expect_requests=0)
        assert all(it["sourceId"] != "77777777-7777-4777-8777-777777777703" for it in r_pub["items"])
        assert all(it["audience"] == "public" for it in r_pub["items"])

        # FAQ include / duplicate skip
        r, _, _ = run_pair("rag fallback with FAQs", rag_action("顺丰 教材 发货", top_k=10), expect_requests=0)
        assert any(it["sourceType"] == "faq" for it in r["items"])
        r, _, _ = run_pair("rag fallback no FAQs", rag_action("顺丰 教材 发货", top_k=10, include_faqs=False), expect_requests=0)
        assert all(it["sourceType"] != "faq" for it in r["items"])
        exec_both("UPDATE faq_documents SET knowledge_source_id='77777777-7777-4777-8777-777777777704' WHERE id='bb172529-e985-4f48-a23d-2658ade291bf'")
        r, _, _ = run_pair("rag fallback FAQ skipped when source present", rag_action("顺丰 教材 发货", top_k=10), expect_requests=0)
        assert all(it["chunkId"] != "faq:bb172529-e985-4f48-a23d-2658ade291bf" for it in r["items"])
        exec_both("UPDATE faq_documents SET knowledge_source_id=NULL WHERE id='bb172529-e985-4f48-a23d-2658ade291bf'")

        r, _, _ = run_pair("rag fallback no-hit query", rag_action("zzzz不存在xyz", top_k=5), expect_requests=0)
        assert len(r["items"]) > 0
        r, _, _ = run_pair("rag fallback topK 1", rag_action("私有化部署", top_k=1), expect_requests=0)
        assert len(r["items"]) == 1

        # ---------------- T3 Hybrid vector + BM25 + RRF ----------------
        print("=== T3 hybrid vector (pgvector + bm25 + FAQ) ===")
        update_route("embedding", P_EMB, "small-embed", enabled=True)
        r, _, reqs = run_pair("rag vector basic", rag_action("私有化部署"), expect_requests=1)
        assert r["engine"] == "pgvector+bm25", r["engine"]
        assert reqs[0]["path"] == "/mock/emb/embeddings"
        assert reqs[0]["body"] == {"model": "small-embed", "input": ["私有化部署"]}
        assert reqs[0]["headers"]["authorization"] == "Bearer sk-emb"
        top = r["items"][0]
        assert top["sourceTitle"] == "产品版本与企业私有化报价白皮书" and top["vectorScore"] == 0.99, top
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["scene"] == "embedding" and rows[0]["status"] == "ok"

        r, _, reqs = run_pair("rag vector site corp public", rag_action("私有化部署", site_id=CORP_SITE, audience="public", top_k=10), expect_requests=1)
        assert r["engine"] == "pgvector+bm25"
        assert all((not it["siteIds"]) or CORP_SITE in it["siteIds"] for it in r["items"])
        assert all(it["audience"] == "public" for it in r["items"])

        r, _, _ = run_pair("rag vector site docs isolation", rag_action("HMAC 验签 429", site_id=DOCS_SITE, top_k=10), expect_requests=1)
        assert r["engine"] == "pgvector+bm25"
        assert all(it["sourceId"] != "77777777-7777-4777-8777-777777777701" for it in r["items"]), r["items"]
        assert any(it["sourceTitle"] == "https://docs.liekan.ai/sitemap.xml" for it in r["items"])

        # vector model mismatch -> no vector rows -> engine fallback
        update_route("embedding", P_EMB, "no-match-model", enabled=True)
        r, _, reqs = run_pair("rag vector model mismatch", rag_action("私有化部署", top_k=5), expect_requests=1)
        assert r["engine"] == "bm25+trgm-fallback", r["engine"]
        assert reqs[0]["body"]["model"] == "no-match-model"

        # embedding provider failure -> falls back to lexical, error usage logged
        update_route("embedding", P_EMB_FAIL, "small-embed", enabled=True)
        r, _, reqs = run_pair("rag embedding fails -> fallback", rag_action("私有化部署", top_k=5), expect_requests=1)
        assert r["engine"] == "bm25+trgm-fallback"
        assert reqs[0]["path"] == "/mock/emb-fail/embeddings"
        rows = usage_rows(RUST_DB)
        assert len(rows) == 1 and rows[0]["status"] == "error" and rows[0]["errorCode"] == "HTTPStatusError"

        # ---------------- T4 Rerank ----------------
        print("=== T4 rerank integration ===")
        update_route("embedding", P_EMB, "small-embed", enabled=True)
        update_route("rerank", P_RER, "rerank-model", enabled=True)
        r, _, reqs = run_pair("rag rerank vector mode", rag_action("私有化部署", top_k=2), expect_requests=2)
        assert r["engine"] == "pgvector+bm25+rerank", r["engine"]
        assert len(r["items"]) == 2
        # mock returns [index 1 rel 0.912, index 0 score 0.456] -> 0.91 / 0.46
        assert r["items"][0]["score"] == 0.91 and r["items"][1]["score"] == 0.46, [i["score"] for i in r["items"]]
        rer_req = reqs[1]
        assert rer_req["path"] == "/mock/rerank/rerank"
        assert rer_req["headers"]["authorization"] == "Bearer sk-rerank"
        assert rer_req["body"]["model"] == "rerank-model" and rer_req["body"]["query"] == "私有化部署"
        assert rer_req["body"]["top_n"] == 2 and 2 <= len(rer_req["body"]["documents"]) <= 12, rer_req["body"]
        rows = usage_rows(RUST_DB)
        assert sorted(x["scene"] for x in rows) == ["embedding", "rerank"]

        r, _, reqs = run_pair("rag rerank invalid indices", rag_action("rerank-invalid", top_k=3), expect_requests=2)
        assert r["engine"] == "pgvector+bm25", r["engine"]

        r, _, reqs = run_pair("rag rerank empty results", rag_action("rerank-empty", top_k=3), expect_requests=2)
        assert r["engine"] == "pgvector+bm25", r["engine"]

        r, _, reqs = run_pair("rag rerank fails", rag_action("rerank-fail", top_k=3), expect_requests=2)
        assert r["engine"] == "pgvector+bm25", r["engine"]
        rows = usage_rows(RUST_DB)
        assert sorted(x["status"] for x in rows) == ["error", "ok"], rows

        update_route("embedding", P_EMB, "small-embed", enabled=False)
        r, _, reqs = run_pair("rag rerank fallback mode", rag_action("私有化部署", top_k=2), expect_requests=1)
        assert r["engine"] == "bm25+trgm-fallback+rerank", r["engine"]
        assert r["items"][0]["score"] == 0.91 and r["items"][1]["score"] == 0.46
        assert reqs[0]["path"] == "/mock/rerank/rerank"
        update_route("rerank", P_RER, "rerank-model", enabled=False)
        update_route("embedding", P_EMB, "small-embed", enabled=True)

        # ---------------- T5 find_duplicate ----------------
        print("=== T5 find_duplicate_chunk ===")
        r, _, _ = run_pair("find duplicate", {"action": "find_duplicate", "tenantId": TENANT, "questionText": "顺丰物流怎么查询教材发货"}, expect_requests=1)
        assert isinstance(r, list) and len(r) == 2 and r[0] is not None and r[1] > 0.2, r
        print("  OK duplicate probe parity")

        # ---------------- T6 Rust /v1/rag/search endpoint ----------------
        print("=== T6 Rust POST /v1/rag/search endpoint ===")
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
        logf = open("/tmp/omnidesk-hybrid-rag-http.log", "w")
        server = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=senv, stdout=logf, stderr=subprocess.STDOUT)
        for _ in range(120):
            try:
                st, _, _ = http_req("GET", "/api/health")
                if st == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("rust server not ready (see /tmp/omnidesk-hybrid-rag-http.log)")
        IH = {"X-Internal-Token": INTERNAL_TOKEN}

        st, _, body = http_req("POST", "/v1/rag/search", {"Content-Type": "application/json"},
                               {"tenantId": TENANT, "query": "x"})
        assert st == 401 and body == {"detail": "Invalid X-Internal-Token"}, (st, body)

        MOCK.reset()
        st, _, body = http_req("POST", "/v1/rag/search", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "query": "私有化部署", "topK": 3})
        srv_reqs = MOCK.snapshot()
        MOCK.reset()
        py = run_py_probe(rag_action("私有化部署", top_k=3))
        py_reqs = MOCK.snapshot()
        assert st == 200, (st, body)
        assert body == {"query": "私有化部署", "engine": py["engine"], "items": py["items"]}
        assert_close_json("rag endpoint result", body, {"query": "私有化部署", "engine": py["engine"], "items": py["items"]})
        assert_close_json("rag endpoint requests", [norm_req(x) for x in srv_reqs], [norm_req(x) for x in py_reqs])

        MOCK.reset()
        st, _, body = http_req("POST", "/v1/rag/search", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "query": "私有化部署", "siteId": CORP_SITE, "audience": "public", "topK": 2})
        py = run_py_probe(rag_action("私有化部署", site_id=CORP_SITE, audience="public", top_k=2))
        assert st == 200 and body["engine"] == py["engine"] and body["items"] == py["items"]
        assert len(body["items"]) <= 2

        # switch embedding route off -> cache invalidate -> endpoint falls back to lexical
        update_route("embedding", P_EMB, "small-embed", enabled=False)
        st, _, _ = http_req("POST", "/v1/runtime/cache/invalidate", {**IH, "Content-Type": "application/json"}, {"tenantId": TENANT})
        assert st == 200
        MOCK.reset()
        st, _, body = http_req("POST", "/v1/rag/search", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "query": "私有化部署", "topK": 3})
        py = run_py_probe(rag_action("私有化部署", top_k=3))
        assert st == 200 and body["engine"] == "bm25+trgm-fallback"
        assert body["engine"] == py["engine"] and body["items"] == py["items"]
        assert len(MOCK.snapshot()) == 0

        server.terminate()
        try:
            server.wait(timeout=5)
        except Exception:
            server.kill()
        server = None
        logf.close()
        print("  OK /v1/rag/search HTTP parity + token guard + fallback after invalidate")

        print("\nHYBRID RAG PARITY E2E: ALL PASS")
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
