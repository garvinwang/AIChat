#!/usr/bin/env python3
"""E2E test for task 2.6: POST /api/v1/knowledge/search (RAG search).

Covers:
- auth: missing/invalid token 401, valid admin JWT (Bearer + cookie) 200, CLI device token scopes
  (read allowed, ops:write-only -> 403 缺少必要权限域: read)
- delegation to Python /v1/rag/search (payload + X-Internal-Token, engine passthrough/default)
- SQL fallback parity with Node KnowledgeController for site isolation, topK, audience filter,
  score/bm25Score/vectorScore ordering, ordering ties identical across cloned DBs
- body validation (query/topK/audience)
"""
import base64
import hashlib
import hmac
import json
import os
import subprocess
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_ksearch_rust"
NODE_DB = "omnidesk_ksearch_node"
REDIS_RUST = "9"
PORT = 3104
MOCK_PORT = 8125
BASE = f"http://127.0.0.1:{PORT}"
DEFAULT_TENANT = "11111111-1111-4111-8111-111111111111"

ai_requests = []


class MockAi(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        if self.path == "/v1/rag/search":
            body = json.loads(raw or b"{}")
            ai_requests.append({"body": body, "token": self.headers.get("X-Internal-Token")})
            q = body.get("query", "")
            if q == "mock-ai-hit":
                out = {"engine": "mock-hybrid", "items": [{
                    "chunkId": "c1", "sourceId": "s1", "sourceTitle": "Mock 文档",
                    "siteIds": [], "audience": "public", "content": "mock kb content",
                    "score": 0.91, "bm25Score": 0.81, "vectorScore": 0.89}]}
            elif q == "mock-ai-no-engine":
                out = {"items": [{
                    "chunkId": "c2", "sourceId": "s2", "sourceTitle": "Mock 2",
                    "siteIds": [], "audience": "public", "content": "no engine field",
                    "score": 0.5, "bm25Score": 0.4, "vectorScore": 0.45}]}
            else:
                out = {"engine": "ai-empty", "items": []}  # trigger SQL fallback
            data = json.dumps(out, ensure_ascii=False).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        else:
            self.send_response(404)
            self.end_headers()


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


def env_for(which):
    env = os.environ.copy()
    for k in ["NODE_ENV", "APP_MASTER_KEY", "JWT_SECRET", "INTERNAL_API_TOKEN", "ADMIN_INIT_USERNAME",
              "ADMIN_INIT_PASSWORD", "ADMIN_INIT_NAME", "TENANT_NAME", "PUBLIC_CHAT_URL", "CNAME_TARGET"]:
        if k in VALS:
            env[k] = VALS[k]
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    redis_base = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + (NODE_DB if which == "node" else RUST_DB)
    env["REDIS_URL"] = redis_base + "/" + REDIS_RUST
    env["AI_ENGINE_URL"] = f"http://127.0.0.1:{MOCK_PORT}"
    env["STORAGE_DIR"] = "/tmp/omnidesk-p0-storage"
    env["SEED_DEMO_DATA"] = "false"
    return env


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def sign_jwt(sub, username="admin", role="super_admin", name="超级管理员"):
    now = int(time.time())
    header = b64url(b'{"alg":"HS256","typ":"JWT"}')
    payload = b64url(json.dumps({
        "sub": sub, "username": username, "name": name, "role": role,
        "tenantId": DEFAULT_TENANT, "iat": now, "exp": now + 3600,
    }, ensure_ascii=False, separators=(",", ":")).encode())
    sig = hmac.new(VALS["JWT_SECRET"].encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest()
    return f"{header}.{payload}.{b64url(sig)}"


def http_json(method, path, payload=None, headers=None):
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(BASE + path, data=data, method=method,
                                 headers={"Content-Type": "application/json", **(headers or {})})
    try:
        resp = urllib.request.urlopen(req, timeout=30)
        return resp.status, json.loads(resp.read().decode())
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, raw


def run_node_search(body):
    p = subprocess.run(
        ["npx", "tsx", "--tsconfig", "apps/api/tsconfig.json", "rust/scripts/parity_knowledge_search.ts"],
        cwd=ROOT, env=env_for("node"), input=json.dumps({"body": body}), capture_output=True, text=True, timeout=120,
    )
    for line in reversed(p.stdout.strip().splitlines()):
        if line.strip().startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"node probe failed: {p.stdout}\n{p.stderr}")


def norm_items(resp):
    r = json.loads(json.dumps(resp))
    for it in r.get("items", []):
        it["chunkId"] = "<chunk>"
    return r


def main():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                        "-c", f"DROP DATABASE IF EXISTS {db};", "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
                       check=True, capture_output=True)
    subprocess.run(["docker", "exec", "-e", f"REDISCLI_AUTH={REDIS_PW}", "omnidesk-redis",
                    "redis-cli", "-n", REDIS_RUST, "FLUSHDB"], check=True, capture_output=True)

    mock = HTTPServer(("127.0.0.1", MOCK_PORT), MockAi)
    threading.Thread(target=mock.serve_forever, daemon=True).start()

    env = env_for("rust")
    env["API_PORT"] = str(PORT)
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

        admin_id = psql("SELECT id FROM admin_users LIMIT 1", RUST_DB)
        jwt = sign_jwt(admin_id)
        AUTH = {"Authorization": f"Bearer {jwt}"}
        corp_id = "22222222-2222-4222-8222-222222222201"
        shop_id = "22222222-2222-4222-8222-222222222204"
        docs_id = "22222222-2222-4222-8222-222222222203"

        # ---- T1 auth ----
        print("=== T1 auth ===")
        st, er = http_json("POST", "/api/v1/knowledge/search", {"query": "x"})
        assert st == 401 and er.get("message") == "请先登录客服系统（AIChat）管理后台或使用有效的 CLI 设备令牌", (st, er)
        st, er = http_json("POST", "/api/v1/knowledge/search", {"query": "x"}, {"Authorization": "Bearer bad.token.here"})
        assert st == 401 and er.get("message") == "登录状态已过期，请重新登录", (st, er)
        st, res = http_json("POST", "/api/v1/knowledge/search", {"query": "mock-ai-hit", "topK": 1}, AUTH)
        assert st == 200, (st, res)
        # cookie auth
        st, res = http_json("POST", "/api/v1/knowledge/search", {"query": "mock-ai-hit", "topK": 1},
                            {"Cookie": f"omnidesk_session={jwt}"})
        assert st == 200, (st, res)
        # CLI device scopes: ops:write-only -> 403; with read -> 200
        tok_noread = "omd_dev_noread_token"
        tok_read = "omd_dev_read_token"
        psql(f"INSERT INTO cli_devices (tenant_id, name, token_prefix, token_hash, scopes, status) VALUES "
             f"('{DEFAULT_TENANT}', 'cli-noread', 'omd_dev_nore', '{hashlib.sha256(tok_noread.encode()).hexdigest()}', ARRAY['ops:write'], 'active'), "
             f"('{DEFAULT_TENANT}', 'cli-read', 'omd_dev_read', '{hashlib.sha256(tok_read.encode()).hexdigest()}', ARRAY['read','ops:write'], 'active')", RUST_DB)
        st, er = http_json("POST", "/api/v1/knowledge/search", {"query": "x"}, {"Authorization": f"Bearer {tok_noread}"})
        assert st == 403 and er.get("message") == "缺少必要权限域: read", (st, er)
        st, res = http_json("POST", "/api/v1/knowledge/search", {"query": "mock-ai-hit", "topK": 1}, {"Authorization": f"Bearer {tok_read}"})
        assert st == 200, (st, res)
        print("  OK auth (401/403/200, JWT bearer+cookie, CLI scopes)")

        # ---- T2 AI delegation ----
        print("=== T2 AI delegation to /v1/rag/search ===")
        ai_requests.clear()
        body = {"query": "mock-ai-hit", "siteId": corp_id, "audience": "public", "topK": 3}
        st, res = http_json("POST", "/api/v1/knowledge/search", body, AUTH)
        assert st == 200 and res["engine"] == "mock-hybrid" and res["query"] == "mock-ai-hit"
        assert res["items"][0]["sourceTitle"] == "Mock 文档" and len(res["items"]) == 1
        req = ai_requests[-1]
        assert req["body"] == {"tenantId": DEFAULT_TENANT, "query": "mock-ai-hit", "siteId": corp_id,
                               "audience": "public", "topK": 3}, req
        assert req["token"] == VALS["INTERNAL_API_TOKEN"], req["token"]

        st, res = http_json("POST", "/api/v1/knowledge/search", {"query": "mock-ai-no-engine"}, AUTH)
        assert st == 200 and res["engine"] == "ai-engine-hybrid", res
        req = ai_requests[-1]["body"]
        assert req == {"tenantId": DEFAULT_TENANT, "query": "mock-ai-no-engine", "topK": 5}, req

        st, res = http_json("POST", "/api/v1/knowledge/search", {"query": "mock-ai-hit", "siteId": "all"}, AUTH)
        assert st == 200
        req = ai_requests[-1]["body"]
        assert "siteId" not in req and "audience" not in req, req
        print("  OK payload/X-Internal-Token/engine default/siteId=all omission")

        # ---- T3 SQL fallback parity with Node ----
        print("=== T3 SQL fallback parity + site isolation + topK ===")
        cases = [
            ("no filter, default topK(5)", {"query": "私有化部署"}),
            ("site shop isolation public topK 10", {"query": "私有化部署", "siteId": shop_id, "audience": "public", "topK": 10}),
            ("site corp topK 3", {"query": "退款 规则", "siteId": corp_id, "topK": 3}),
            ("audience public topK 2", {"query": "HMAC", "audience": "public", "topK": 2}),
            ("no-hit query", {"query": "不存在的词xyzabc", "topK": 5}),
            ("docs site SPA", {"query": "SPA 路由", "siteId": docs_id, "topK": 5}),
        ]
        for name, body in cases:
            st, rust_res = http_json("POST", "/api/v1/knowledge/search", body, AUTH)
            assert st == 200, (name, st, rust_res)
            assert rust_res["query"] == body["query"] and rust_res["engine"] == "postgres-fallback", rust_res
            items = rust_res["items"]
            topk = body.get("topK", 5)
            assert len(items) <= topk, (name, len(items))
            assert len(items) > 0, (name, "expected non-empty")
            # sorted by score desc
            scores = [it["score"] for it in items]
            assert scores == sorted(scores, reverse=True), (name, scores)
            if body.get("siteId") and body["siteId"] != "all":
                for it in items:
                    assert body["siteId"] in it["siteIds"], (name, it["siteIds"])
            if body.get("audience") == "public":
                for it in items:
                    assert it["audience"] == "public", it["audience"]
            node_out = run_node_search(body)
            assert "ok" in node_out, (name, node_out)
            assert norm_items(rust_res) == norm_items(node_out["ok"]), (name, norm_items(rust_res), norm_items(node_out["ok"]))
            print(f"  OK {name}: n={len(items)} top score={items[0]['score']} source={items[0]['sourceTitle']}")

        # ---- T4 validation ----
        print("=== T4 validation ===")
        for bad in [
            {"query": ""},
            {"query": "x" * 501},
            {"query": "x", "topK": 0},
            {"query": "x", "topK": 21},
            {"query": "x", "topK": "3"},
            {"query": "x", "audience": "bogus"},
            {"query": "x", "siteId": 123},
            {},
        ]:
            st, er = http_json("POST", "/api/v1/knowledge/search", bad, AUTH)
            assert st == 400, (bad, st, er)
        print("  OK invalid bodies -> 400")

        print("\nKNOWLEDGE SEARCH E2E: ALL PASS")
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
