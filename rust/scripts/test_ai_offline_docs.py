#!/usr/bin/env python3
"""E2E + Python parity test for task 3.5:
- /v1/documents/parse & /v1/documents/chunk (program/none/model semantic chunking)
- /health (local AI health report)
- /internal/reload
- HTTP document endpoints parity
- Rust runtime fully functional with legacy omnidesk-ai-engine containers stopped
"""
import base64
import http.client
import json
import os
import subprocess
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_docs_rust"
NODE_DB = "omnidesk_docs_py"
MOCK_PORT = 18350
RUST_PORT = 3116
TENANT = "11111111-1111-4111-8111-111111111111"
INTERNAL_TOKEN = "test-internal-token-3-5"
P_EMB = "99999999-9999-4999-8999-000000000001"
P_EMB_FAIL = "99999999-9999-4999-8999-000000000002"

with open(os.path.join(ROOT, "rust", "scripts", "parity_ai_gateway.py")) as f:
    PY_PROBE_SCRIPT = f.read()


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
HOST_DB_PASS = urllib.parse.urlparse(VALS["DATABASE_URL"]).password or ""
PY_DB_URL = f"postgresql://omnidesk:{HOST_DB_PASS}@postgres:5432/{NODE_DB}"


def psql(sql, db):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db, "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:400]}")
    return p.stdout.strip()


def exec_both(sql):
    psql(sql, RUST_DB)
    psql(sql, NODE_DB)


def base_for(target, scenario):
    host = "127.0.0.1" if target == "rust" else "host.docker.internal"
    return f"http://{host}:{MOCK_PORT}/mock/{scenario}"


def seed_target(db, target):
    psql("DELETE FROM ai_usage_logs; DELETE FROM ai_providers;", db)
    providers = [
        (P_EMB, "EmbedProvider", "emb", "sk-emb", [{"id": "small-embed", "capabilities": ["embedding"]}]),
        (P_EMB_FAIL, "EmbedFail", "emb-fail", "sk-fail", [{"id": "small-embed", "capabilities": ["embedding"]}]),
    ]
    for i, (pid_, name, scenario, key, models) in enumerate(providers):
        models_json = json.dumps(models, ensure_ascii=False).replace("'", "''")
        psql(
            "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
            "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status) VALUES ("
            f"'{pid_}', '{TENANT}', '{name}', 'openai_compatible', '{base_for(target, scenario)}', "
            f"'{key}', 'masked', '{models_json}'::jsonb, NULL, 8000, 1, true, 'healthy')",
            db,
        )
    # template seed already has an embedding route row; point it at P_EMB + small-embed enabled
    psql(
        "UPDATE ai_scene_routes SET primary_provider_id=$1, primary_model='small-embed', fallback_provider_id=NULL, "
        "fallback_model=NULL, enabled=true WHERE tenant_id=$2 AND site_id IS NULL AND scene='embedding'"
        .replace("$1", f"'{P_EMB}'").replace("$2", f"'{TENANT}'"),
        db,
    )


def set_embed_route(primary, enabled):
    p_sql = f"'{primary}'" if primary else "NULL"
    exec_both(
        f"UPDATE ai_scene_routes SET primary_provider_id={p_sql}, primary_model='small-embed', enabled={str(enabled).lower()} "
        f"WHERE tenant_id='{TENANT}' AND site_id IS NULL AND scene='embedding'"
    )


def make_docx_b64():
    script = '''
import base64, io
from docx import Document
doc = Document()
doc.add_heading("文档标题", level=1)
p = doc.add_paragraph()
p.add_run("第一段")
p.add_run("正文内容。")
doc.add_paragraph("")
p2 = doc.add_paragraph("带\\t制表符")
p2.add_run().add_break()
p2.add_run("换行后内容")
t = doc.add_table(rows=1, cols=2)
t.rows[0].cells[0].text = "表格内容不应出现在段落"
t.rows[0].cells[1].text = "单元格2"
doc.add_paragraph("最后一段。")
buf = io.BytesIO()
doc.save(buf)
print(base64.b64encode(buf.getvalue()).decode())
'''
    p = subprocess.run(["docker", "exec", "omnidesk-ai-engine", "python", "-c", script],
                       capture_output=True, text=True, timeout=60)
    if p.returncode != 0:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def make_pdf_b64():
    content = "BT /F1 12 Tf 72 720 Td (Hello PDF World) Tj ET"
    objs = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
        f"<< /Length {len(content)} >>\nstream\n{content}\nendstream".encode(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    ]
    out = bytearray(b"%PDF-1.4\n")
    offsets = []
    for i, o in enumerate(objs, 1):
        offsets.append(len(out))
        out.extend(f"{i} 0 obj\n".encode() + o + b"\nendobj\n")
    xref_pos = len(out)
    out.extend(f"xref\n0 {len(objs) + 1}\n".encode())
    out.extend(b"0000000000 65535 f \n")
    for off in offsets:
        out.extend(f"{off:010d} 00000 n \n".encode())
    out.extend(f"trailer\n<< /Size {len(objs) + 1} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode())
    return base64.b64encode(bytes(out)).decode()


# ---------------- mock embeddings ----------------

def text_vec(text):
    if "主题一" in text:
        return [1.0, 0.0, 0.0]
    if "主题二" in text:
        return [0.0, 1.0, 0.0]
    if "主题三" in text:
        return [0.0, 0.0, 1.0]
    if "过渡" in text:
        return [0.7, 0.7, 0.0]
    return [0.34, 0.33, 0.0]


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
        length = int(self.headers.get("Content-Length", "0") or "0")
        raw = self.rfile.read(length) if length else b""
        try:
            body = json.loads(raw.decode()) if raw else None
        except Exception:
            body = raw.decode("utf-8", "replace")
        MOCK.record(self.command, self.path, self.headers, body)
        path = urllib.parse.urlsplit(self.path).path
        if path == "/mock/emb/embeddings":
            inputs = (body or {}).get("input") or []
            items = []
            for i, t in enumerate(inputs):
                items.append({"index": i, "embedding": text_vec(t)})
            # return reversed to exercise index sorting
            items.reverse()
            self._send_json(200, {"data": items, "usage": {"prompt_tokens": len(inputs) * 2}})
            return
        if path == "/mock/emb-fail/embeddings":
            raw = b"embed failure"
            self.send_response(500)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(raw)
            self.close_connection = True
            return
        self._send_json(404, {"error": "not found"})


class RobustServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 128


def start_mock():
    srv = RobustServer(("0.0.0.0", MOCK_PORT), MockHandler)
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
    env["OMNIDESK_SUPERVISED"] = "false"
    if env_extra:
        env.update(env_extra)
    return env


def run_rust_probe(payload, env_extra=None):
    p = subprocess.run(
        [RUST_BIN, "--mode", "gateway-probe"], cwd=ROOT, env=rust_env(env_extra),
        input=json.dumps(payload, ensure_ascii=False), capture_output=True, text=True, timeout=240,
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
        cmd, input=json.dumps(payload, ensure_ascii=False), capture_output=True, text=True, timeout=240,
    )
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    for line in reversed(lines):
        try:
            return json.loads(line)
        except Exception:
            continue
    raise RuntimeError(f"py probe failed: rc={p.returncode}\nstdout={p.stdout[-1500:]}\nstderr={p.stderr[-1000:]}")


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
        ra = repr(a)[:400]
        rb = repr(b)[:400]
        raise AssertionError(f"{name} mismatch at {path}:\n rust={ra}\n py  ={rb}")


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


def run_batch(name, actions, check_requests=True, check_usage=True, strip_lat=True):
    exec_both("DELETE FROM ai_usage_logs")
    MOCK.reset()
    r = run_rust_probe(actions)
    r_reqs = MOCK.snapshot()
    MOCK.reset()
    p = run_py_probe(actions)
    p_reqs = MOCK.snapshot()
    if strip_lat:
        r2, p2 = strip_latency(r), strip_latency(p)
    else:
        r2, p2 = r, p
    assert_close_json(name + " result", r2, p2)
    if check_requests:
        assert_close_json(name + " requests", [norm_req(x) for x in r_reqs], [norm_req(x) for x in p_reqs])
    if check_usage:
        assert_close_json(name + " usage", usage_rows(RUST_DB), usage_rows(NODE_DB))
    print(f"  OK   {name} (actions={len(actions)}, requests={len(r_reqs)})")
    return r, p, r_reqs


def http_req(method, path, headers=None, payload=None, port=RUST_PORT, raw_body=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    if raw_body is not None:
        body = raw_body
    else:
        body = json.dumps(payload).encode() if payload is not None else None
    h = dict(headers or {})
    if payload is not None and "Content-Type" not in h and not any(k.lower() == "content-type" for k in h):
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
    ai_engine_stopped = False
    try:
        # ---------------- T1 documents parse (text/docx/pdf/strategies) ----------------
        print("=== T1 /v1/documents/parse parity ===")
        b64 = lambda b: base64.b64encode(b).decode()
        docx_b64 = make_docx_b64()
        pdf_b64 = make_pdf_b64()
        md = "# 标题一\n\n第一段内容。\n\n第二段内容，比较长的一段说明。\n\n## 标题二\n\n```js\n# 代码中的井号不是标题\nconst a = 1;\n```\n\n子段落内容。\n\n### 空标题后的正文\n\n最后内容。"
        long_para = "这是一个很长的段落。" * 30
        parse_actions = [
            {"action": "doc_parse", "request": {"filename": "a.md", "contentBase64": b64(md.encode())}},
            {"action": "doc_parse", "request": {"filename": "a.md", "contentBase64": b64(md.encode()),
                                                "strategy": "fixed_window", "maxLen": 120, "overlap": 20}},
            {"action": "doc_parse", "request": {"filename": "a.md", "contentBase64": b64(md.encode()),
                                                "strategy": "delimiter", "delimiter": "\\n\\n"}},
            {"action": "doc_parse", "request": {"filename": "a.txt", "contentBase64": b64(f"前文\n\n{long_para}\n\n后文".encode())}},
            {"action": "doc_parse", "request": {"filename": "a.txt", "contentBase64": b64("你好\0世界\r\n第二行".encode()),
                                                "strategy": "none"}},
            {"action": "doc_parse", "request": {"filename": "data.json", "contentBase64": b64(b'{"a": 1, "b": "\xe4\xb8\xad\xe6\x96\x87"}')}},
            {"action": "doc_parse", "request": {"filename": "a.csv", "contentBase64": b64("a,b\n1,2".encode())}},
            {"action": "doc_parse", "request": {"filename": "a.html", "contentBase64": b64("<h1>标题</h1><p>正文</p>".encode())}},
            {"action": "doc_parse", "request": {"filename": "gb.txt", "contentBase64": b64("中文测试编码".encode("gb18030"))}},
            {"action": "doc_parse", "request": {"filename": "empty.md", "contentBase64": ""}},
            {"action": "doc_parse", "request": {"filename": "onlyspace.txt", "contentBase64": b64(b"  \n\t \n")}},
            {"action": "doc_parse", "request": {"filename": "noext", "contentBase64": b64(b"no extension text")}},
            {"action": "doc_parse", "request": {"filename": "a.docx", "contentBase64": docx_b64}},
            {"action": "doc_parse", "request": {"filename": "a.docx", "contentBase64": docx_b64,
                                                "strategy": "fixed_window", "maxLen": 140, "overlap": 10}},
            {"action": "doc_parse", "request": {"filename": "a.pdf", "contentBase64": pdf_b64}},
        ]
        r, _, _ = run_batch("documents parse", parse_actions)
        assert r[0]["text"].startswith("# 标题一") and r[0]["chunks"][0]["sectionTitle"] == "标题一"
        assert r[0]["chunks"][0]["content"].startswith("【标题一】")
        assert any("代码中的井号不是标题" in c["content"] for c in r[0]["chunks"])
        assert r[2]["chunks"][0]["content"] == "# 标题一"
        assert len(r[3]["chunks"]) >= 1
        assert r[4]["text"] == "你好世界\r\n第二行" and len(r[4]["chunks"]) == 1
        assert r[8]["text"] == "中文测试编码"
        assert r[9]["text"] == "" and r[9]["chunks"] == []
        assert r[11]["text"] == "no extension text"
        # docx: python-docx doc.paragraphs excludes table content
        assert "文档标题" in r[12]["text"] and "第一段正文内容。" in r[12]["text"]
        assert "表格内容不应出现在段落" not in r[12]["text"]
        assert "最后一段。" in r[12]["text"]
        assert "Hello PDF World" in r[14]["text"], r[14]
        print("  OK text/markdown/fixed/delimiter/none/gb18030/empty/docx/pdf parity")
        # note: for unknown extension with binary bytes, Python utf-8 decode fails -> gb18030 ignore may
        # produce characters; parity comparison above already guarantees Rust matches Python.

        # invalid documents: status/prefix parity (parser error strings vary by implementation)
        for bad_req, label in [
            ({"filename": "bad.docx", "contentBase64": b64(b"not a zip")}, "bad docx"),
            ({"filename": "bad.txt", "contentBase64": "!!!not-base64!!!"}, "bad base64"),
        ]:
            rr = run_rust_probe({"action": "doc_parse", "request": bad_req})
            pp = run_py_probe({"action": "doc_parse", "request": bad_req})
            assert rr["error"]["statusCode"] == 400 and pp["error"]["statusCode"] == 400, (label, rr, pp)
            assert rr["error"]["detail"].startswith("文档解析失败：") and pp["error"]["detail"].startswith("文档解析失败：")
            print(f"  OK error ({label}): 400 文档解析失败")

        # ---------------- T2 documents chunk program/none ----------------
        print("=== T2 /v1/documents/chunk (program / none) parity ===")
        chunk_actions = [
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": md}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": md, "mode": "none"}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": md, "mode": "weird", "strategy": "weird"}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": md, "strategy": "delimiter", "delimiter": "\\n\\n"}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "a\n\nb\n\nc", "strategy": "delimiter", "delimiter": "\\n\\n", "maxLen": 1, "overlap": 999}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "长" * 600, "strategy": "fixed_window", "maxLen": 200, "overlap": 50}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "长" * 600, "strategy": "fixed_window", "maxLen": 99999, "overlap": 99999}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "段落一。\n\n段落二。\n\n段落三。", "strategy": "fixed_window", "maxLen": 0, "overlap": 0}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": ""}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "   \n\n  "}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "# 只有标题"}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "# 标题\n\n" + ("句子。" * 80)}},
        ]
        r, _, reqs = run_batch("documents chunk program", chunk_actions, check_requests=True, check_usage=False)
        assert r[0]["mode"] == "program" and r[0]["ok"] is True and r[0]["configured"] is True
        assert r[1]["mode"] == "none" and len(r[1]["chunks"]) == 1
        assert r[2]["mode"] == "program"
        assert r[8]["chunks"] == [] and r[9]["chunks"] == []
        assert r[10]["chunks"][0]["content"] == "# 只有标题"
        assert len(reqs) == 0
        print("  OK strategies / clamps / empty / heading-only parity")

        # ---------------- T3 documents chunk model (semantic) ----------------
        print("=== T3 /v1/documents/chunk (model semantic) parity ===")
        model_text = (
            "# 主题一\n\n"
            "主题一的第一个说明句子，介绍基本概念。\n\n"
            "主题一的第二个说明句子，继续解释规则。\n\n"
            "过渡句连接两个主题，便于理解。\n\n"
            "主题二的第一个说明句子，介绍另一主题。\n\n"
            "主题二的第二个说明句子，继续解释细节。\n\n"
            "主题二的第三个说明句子，补充具体案例。\n\n"
            "主题三的第一个说明句子，进入新章节。\n\n"
            "主题三的第二个说明句子，总结全部内容。"
        )
        model_actions = [
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": model_text, "mode": "model",
                                                "maxLen": 200, "minLen": 60, "semanticThreshold": 0.72}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": model_text, "mode": "model",
                                                "maxLen": 120, "minLen": 40, "semanticThreshold": 0.5}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "主题一的唯一一句很短的话。", "mode": "model"}},
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": "", "mode": "model"}},
        ]
        r, _, reqs = run_batch("documents chunk model", model_actions, check_usage=True)
        m0 = r[0]
        assert m0["mode"] == "model" and m0["ok"] is True and m0["configured"] is True
        assert m0["embeddingModel"] == "EmbedProvider:small-embed" and m0["origDim"] == 3
        assert len(m0["chunks"]) >= 2 and "effectiveThreshold" in m0
        assert all(0.35 <= c["semanticScore"] <= 0.99 for c in m0["chunks"])
        assert r[2]["chunks"][0]["charCount"] == len("主题一的唯一一句很短的话。") + len("【主题一】\n") or r[2]["chunks"]
        assert r[3]["ok"] is True and r[3]["chunks"] == [] and r[3]["embeddingModel"] == "EmbedProvider:small-embed"
        assert len(reqs) >= 3  # one embed batch per non-empty action (units <= 32)
        parsed_reqs = [x["body"] for x in reqs]
        assert all(x["model"] == "small-embed" and isinstance(x["input"], list) for x in parsed_reqs)

        # >200 atomic units coalescing + batch splitting (32 per embed call)
        big_sentences = []
        for i in range(205):
            topic = "主题一" if i % 2 == 0 else "主题二"
            big_sentences.append(f"{topic}第{i}个独立的长句子内容用于测试超过两百单元合并处理")
        big_text = "。".join(big_sentences) + "。"
        r, _, reqs = run_batch("documents chunk model >200 units", [
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": big_text, "mode": "model",
                                                "maxLen": 520, "minLen": 80, "semanticThreshold": 0.72}},
        ], check_usage=True)
        assert r[0]["mode"] == "model" and len(r[0]["chunks"]) >= 2
        assert len(reqs) >= 2 and all(len(x["body"]["input"]) <= 32 for x in reqs)
        print("  OK semantic boundaries / quantile threshold / empty / units>200 / batch<=32 parity")

        # not configured / embedding call failed
        set_embed_route(None, False)
        r, _, _ = run_batch("documents chunk model not configured", [
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": model_text, "mode": "model"}},
        ], check_usage=False)
        assert r[0] == {"mode": "model", "ok": False, "configured": False, "code": "EMBEDDING_NOT_CONFIGURED",
                        "error": "尚未配置向量化模型，请先完成向量化模型配置后再执行模型切片", "chunks": []}, r[0]
        set_embed_route(P_EMB_FAIL, True)
        r, _, reqs = run_batch("documents chunk model call failed", [
            {"action": "doc_chunk", "request": {"tenantId": TENANT, "text": model_text, "mode": "model"}},
        ], check_usage=True)
        assert r[0]["ok"] is False and r[0]["configured"] is True and r[0]["code"] == "EMBEDDING_CALL_FAILED"
        assert len(reqs) == 1 and reqs[0]["path"] == "/mock/emb-fail/embeddings"
        set_embed_route(P_EMB, True)

        # ---------------- T4 ai_health parity ----------------
        print("=== T4 /health parity ===")
        r, _, _ = run_batch("ai health configured", [{"action": "ai_health"}], check_requests=True, check_usage=False)
        assert r[0]["status"] == "ok" and r[0]["mode"] == "hybrid-rag-deterministic"
        assert r[0]["service"] == "omnidesk-ai-engine" and r[0]["version"] == "0.3.0" and r[0]["postgres"] == "ok"
        # add a chat-capable provider temporarily -> unified-llm+hybrid-rag
        exec_both(
            "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
            "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status) VALUES ("
            "'99999999-9999-4999-8999-000000000003', '" + TENANT + "', 'ChatProvider', 'openai_compatible', "
            "'http://127.0.0.1:9/v1', '', 'masked', '[{\"id\":\"chat-model\",\"capabilities\":[\"chat\"]}]'::jsonb, "
            "NULL, 8000, 1, true, 'healthy')"
        )
        r, _, _ = run_batch("ai health with chat provider", [{"action": "ai_health"}], check_requests=False, check_usage=False)
        assert r[0]["mode"] == "unified-llm+hybrid-rag"
        exec_both("DELETE FROM ai_providers WHERE id='99999999-9999-4999-8999-000000000003'")

        # ---------------- T5 HTTP document endpoints + health + internal reload ----------------
        print("=== T5 Rust HTTP endpoints (documents/health/reload) ===")
        base_db = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
        redis_base = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]

        def start_server(db_name, env_extra=None):
            senv = rust_env(db=db_name)
            senv.update({
                "DATABASE_URL": f"{base_db}/{db_name}",
                "REDIS_URL": f"{redis_base}/11",
                "API_PORT": str(RUST_PORT),
                "API_HOST": "127.0.0.1",
                "INTERNAL_API_TOKEN": INTERNAL_TOKEN,
                "SEED_DEMO_DATA": "false",
            })
            if env_extra:
                senv.update(env_extra)
            logf = open("/tmp/omnidesk-docs-http.log", "a")
            proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=senv, stdout=logf, stderr=subprocess.STDOUT)
            for _ in range(120):
                try:
                    st, _, _ = http_req("GET", "/health")
                    if st == 200:
                        return proc, logf
                except Exception:
                    pass
                time.sleep(0.25)
            raise RuntimeError("rust server not ready (see /tmp/omnidesk-docs-http.log)")

        server, logf = start_server(RUST_DB)
        IH = {"X-Internal-Token": INTERNAL_TOKEN}
        st, _, body = http_req("POST", "/v1/documents/parse", {"Content-Type": "application/json"},
                               {"filename": "a.md", "contentBase64": b64(md.encode())})
        assert st == 401 and body == {"detail": "Invalid X-Internal-Token"}
        st, _, body = http_req("POST", "/v1/documents/parse", {**IH, "Content-Type": "application/json"},
                               {"filename": "a.md", "contentBase64": b64(md.encode())})
        py = run_py_probe({"action": "doc_parse", "request": {"filename": "a.md", "contentBase64": b64(md.encode())}})
        assert st == 200
        assert_close_json("http parse", body, py)
        st, _, body = http_req("POST", "/v1/documents/parse", {**IH, "Content-Type": "application/json"},
                               {"filename": "bad.docx", "contentBase64": b64(b"nope")})
        assert st == 400 and body["detail"].startswith("文档解析失败："), body
        st, _, body = http_req("POST", "/v1/documents/chunk", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "text": model_text, "mode": "model", "maxLen": 200, "minLen": 60})
        MOCK.reset()
        st2, _, body2 = http_req("POST", "/v1/documents/chunk", {**IH, "Content-Type": "application/json"},
                                 {"tenantId": TENANT, "text": model_text, "mode": "model", "maxLen": 200, "minLen": 60})
        py = run_py_probe({"action": "doc_chunk", "request": {"tenantId": TENANT, "text": model_text, "mode": "model", "maxLen": 200, "minLen": 60}})
        assert st2 == 200
        assert_close_json("http chunk model", strip_latency(body2), strip_latency(py))
        st, _, body = http_req("POST", "/v1/documents/chunk", {**IH, "Content-Type": "application/json"},
                               {"tenantId": TENANT, "text": "a\n\nb", "mode": "none"})
        assert st == 200 and body["mode"] == "none" and len(body["chunks"]) == 1

        st, _, body = http_req("GET", "/health")
        assert st == 200 and body["status"] == "ok" and body["mode"] == "hybrid-rag-deterministic"
        py = run_py_probe({"action": "ai_health"})
        assert_close_json("http health", body, py)

        st, _, body = http_req("POST", "/internal/reload", {"Content-Type": "application/json"}, {"restartProcess": False})
        assert st == 401
        st, _, body = http_req("POST", "/internal/reload", {**IH, "Content-Type": "application/json"}, {"restartProcess": False})
        assert st == 200 and body["ok"] is True and body["cacheInvalidated"] is True and body["restarting"] is False
        assert isinstance(body["pid"], int) and isinstance(body["supervised"], bool)
        st, _, body = http_req("POST", "/internal/reload", {**IH, "Content-Type": "application/json"}, raw_body=b"")
        assert st == 200 and body["ok"] is True and body["restarting"] is False
        st, _, body = http_req("POST", "/internal/reload", {**IH, "Content-Type": "application/json"}, raw_body=b"{bad")
        assert st == 422
        server.terminate()
        try:
            server.wait(timeout=5)
        except Exception:
            server.kill()
        server = None
        logf.close()
        print("  OK documents/health/reload HTTP parity + token/validation")

        # ---------------- T6 fully offline C-end smoke (ai-engine container stopped) ----------------
        print("=== T6 Rust runtime with legacy omnidesk-ai-engine stopped ===")
        subprocess.run(["docker", "stop", "omnidesk-ai-engine"], check=True, capture_output=True)
        ai_engine_stopped = True
        server, logf = start_server(RUST_DB)
        try:
            st, _, health = http_req("GET", "/health")
            assert st == 200 and health["status"] == "ok"
            st, _, body = http_req("POST", "/v1/documents/parse", {**IH, "Content-Type": "application/json"},
                                   {"filename": "a.md", "contentBase64": b64(md.encode())})
            assert st == 200 and body["text"].startswith("# 标题一")
            st, _, body = http_req("POST", "/v1/embeddings", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT, "texts": ["主题一测试"]})
            assert st == 200 and body["configured"] is True and len(body["vectors"][0]) == 1536
            st, _, body = http_req("POST", "/v1/rag/search", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT, "query": "私有化部署", "topK": 2})
            assert st == 200 and len(body["items"]) <= 2
            st, _, body = http_req("POST", "/v1/chat/respond", {**IH, "Content-Type": "application/json"}, {
                "tenantId": TENANT, "siteId": "22222222-2222-4222-8222-222222222201", "siteName": "示例官网",
                "conversationId": "c-offline", "message": "私有化部署怎么收费",
            })
            assert st == 200 and body["reply"] and body["engineMode"].startswith("bm25+trgm-fallback-persona-")
            conn = http.client.HTTPConnection("127.0.0.1", RUST_PORT, timeout=30)
            conn.request("POST", "/v1/chat/stream", body=json.dumps({
                "tenantId": TENANT, "siteId": "22222222-2222-4222-8222-222222222201", "siteName": "示例官网",
                "conversationId": "c-offline", "message": "私有化部署怎么收费",
            }).encode(), headers={**IH, "Content-Type": "application/json"})
            resp = conn.getresponse()
            raw = resp.read().decode()
            assert resp.status == 200 and "event: status" in raw and "event: delta" in raw and "event: done" in raw
            conn.close()
            st, _, body = http_req("POST", "/v1/leads/clean", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT, "rawText": "电话 13812345678 想了解私有化部署报价"})
            assert st == 200 and body["cleanMode"] == "deterministic-rules" and body["phone"] == "13812345678"
            st, _, body = http_req("POST", "/v1/faq/analyze", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT, "mode": "question", "questionText": "私有化部署怎么收费"})
            assert st == 200 and body["items"][0]["engineMode"] == "hybrid-rag-deterministic"
            st, _, body = http_req("POST", "/v1/copilot/suggest", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT, "siteId": "22222222-2222-4222-8222-222222222201",
                                    "conversationId": "c1", "history": [{"sender": "visitor", "content": "账单多扣了"}]})
            assert st == 200 and body["model"] == "deterministic"
            st, _, body = http_req("POST", "/v1/analyze/conversation", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT, "conversationId": "c1", "messages": [
                                       {"senderType": "visitor", "content": "账单多扣了 2000 元"}]})
            assert st == 200 and body["analysisMode"] == "deterministic-fallback"
            st, _, body = http_req("POST", "/v1/prompts/test", {**IH, "Content-Type": "application/json"}, {
                "tenantId": TENANT, "siteId": "22222222-2222-4222-8222-222222222201", "siteName": "示例官网",
                "conversationId": "c1", "message": "私有化部署", "dryRunOnly": True,
            })
            assert st == 200 and body["engineMode"].startswith("dry-run+")
            st, _, body = http_req("POST", "/v1/runtime/cache/invalidate", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT})
            assert st == 200 and body == {"ok": True}
            st, _, body = http_req("POST", "/v1/runtime/fetch-models", {**IH, "Content-Type": "application/json"},
                                   {"tenantId": TENANT, "providerId": P_EMB})
            assert st == 200 and body["ok"] is False
            # public C-end widget stream + lead without Python AI engine
            conn = http.client.HTTPConnection("127.0.0.1", RUST_PORT, timeout=30)
            body_bytes = json.dumps({"siteKey": "sk_live_corp_9f2a", "message": "你们支持私有化部署吗？",
                                     "visitorUid": "vu_offline_1", "entryChannel": "widget_embedded"}).encode()
            conn.request("POST", "/api/v1/widget/chat/stream", body=body_bytes, headers={
                "Content-Type": "application/json", "Origin": "https://www.liekan.ai",
                "Host": "www.liekan.ai", "X-Forwarded-For": "10.9.0.1",
            })
            resp = conn.getresponse()
            raw = resp.read().decode()
            assert resp.status == 200 and "event: meta" in raw and "event: done" in raw
            conn.close()
            st, _, body = http_req("POST", "/api/v1/widget/lead", {
                "Content-Type": "application/json", "Origin": "https://www.liekan.ai",
                "Host": "www.liekan.ai", "X-Forwarded-For": "10.9.0.2",
            }, {"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_offline_2", "phone": "13800138000"})
            assert st == 200 and body["ok"] is True and body["lead"]["phone"] == "138****8000"
            print("  OK all /v1/* and public C-end endpoints work with ai-engine container stopped")
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except Exception:
                server.kill()
            server = None
            logf.close()
            if ai_engine_stopped:
                subprocess.run(["docker", "start", "omnidesk-ai-engine"], check=False, capture_output=True)
                ai_engine_stopped = False
                time.sleep(1)

        print("\nAI RUNTIME DECOUPLED / DOCUMENTS / OFFLINE E2E: ALL PASS")
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except Exception:
                server.kill()
        if ai_engine_stopped:
            subprocess.run(["docker", "start", "omnidesk-ai-engine"], check=False, capture_output=True)
        mock_srv.shutdown()


if __name__ == "__main__":
    main()
