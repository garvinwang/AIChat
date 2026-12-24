#!/usr/bin/env python3
"""E2E + Python parity test for task 3.4:
lead cleaning, FAQ generation/mining/analysis pipeline, copilot suggestions,
conversation QA analysis, and prompt playground.

Compares Rust `gateway-probe` / HTTP endpoints with Python `apps/ai-engine/app/*`
(main.py, lead_cleaner.py, faq_pipeline.py) for outputs, outbound LLM requests and
ai_usage_logs rows.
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
RUST_DB = "omnidesk_tools_rust"
NODE_DB = "omnidesk_tools_py"
MOCK_PORT = 18340
RUST_PORT = 3115
TENANT = "11111111-1111-4111-8111-111111111111"
CORP_SITE = "22222222-2222-4222-8222-222222222201"
SITE_202 = "22222222-2222-4222-8222-222222222202"
DOCS_SITE = "22222222-2222-4222-8222-222222222203"
SHOP_SITE = "22222222-2222-4222-8222-222222222204"
EMPTY_SITE = "33333333-3333-4333-8333-333333333333"
INTERNAL_TOKEN = "test-internal-token-3-4"
P_LLM = "dddddddd-dddd-4ddd-8ddd-000000000001"
P_EMB = "dddddddd-dddd-4ddd-8ddd-000000000002"
K1 = "eeeeeeee-eeee-4eee-8eee-000000000001"
K1B = "eeeeeeee-eeee-4eee-8eee-000000000002"
K2 = "eeeeeeee-eeee-4eee-8eee-000000000003"
K3 = "eeeeeeee-eeee-4eee-8eee-000000000004"
K4 = "eeeeeeee-eeee-4eee-8eee-000000000005"
K5 = "eeeeeeee-eeee-4eee-8eee-000000000006"
FAQ_CORP = "84edcc85-cc0a-46da-8184-9b52ab4a29e7"
FAQ_DOCS = "3fc2d660-da84-4242-a9dc-2f5a6f23200d"
FAQ_SHOP = "bb172529-e985-4f48-a23d-2658ade291bf"
FAQ_CORP_ID = "84edcc85-cc0a-46da-8184-9b52ab4a29e7"
SRC_7701 = "77777777-7777-4777-8777-777777777701"
SRC_7703 = "77777777-7777-4777-8777-777777777703"
FAQ_CORP_ANSWER = (
    "私有化部署方案支持 Docker Compose 与 Kubernetes 集群交付，支持对接客户内网大模型网关"
    "（OpenAI 兼容 / DeepSeek / Qwen / vLLM / Ollama），按节点授权与年度维保计费，数据 100% 留存企业自有基础设施。\n\n"
    "## 最新对话补充与延伸解答\n\n- 既有补充说明"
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
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:400]}")
    return p.stdout.strip()


def exec_both(sql):
    psql(sql, RUST_DB)
    psql(sql, NODE_DB)


def base_for(target, scenario):
    host = "127.0.0.1" if target == "rust" else "host.docker.internal"
    return f"http://{host}:{MOCK_PORT}/mock/{scenario}"


def seed_target(db, target):
    psql("DELETE FROM ai_usage_logs; DELETE FROM ai_scene_routes; DELETE FROM ai_providers; DELETE FROM business_keywords;", db)
    providers = [
        (P_LLM, "MockLLM", "llm", "sk-llm-secret", [{"id": "chat-model", "capabilities": ["chat"]}]),
        (P_EMB, "EmbedProvider", "emb", "sk-emb-secret", [{"id": "small-embed", "capabilities": ["embedding"]}]),
    ]
    for i, (pid_, name, scenario, key, models) in enumerate(providers):
        models_json = json.dumps(models, ensure_ascii=False).replace("'", "''")
        psql(
            "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
            "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status, created_at) VALUES ("
            f"'{pid_}', '{TENANT}', '{name}', 'openai_compatible', '{base_for(target, scenario)}', "
            f"'{enc_secret(key)}', 'masked', '{models_json}'::jsonb, NULL, 8000, 1, true, 'healthy', "
            f"NOW() - interval '{60 - i} minutes')",
            db,
        )
    default_routes = [
        ("intent_router", 0.1, 512, 8000),
        ("chat_reply", 0.2, 1536, 25000),
        ("agent_copilot", 0.3, 800, 15000),
        ("rerank", 0.0, 256, 10000),
        ("auto_analysis", 0.1, 1200, 25000),
        ("faq_generation", 0.3, 2400, 45000),
        ("lead_extraction", 0.1, 1400, 25000),
    ]
    for (scene, temp, max_tok, timeout) in default_routes:
        psql(
            "INSERT INTO ai_scene_routes (tenant_id, site_id, scene, primary_provider_id, primary_model, "
            "fallback_provider_id, fallback_model, temperature, max_tokens, timeout_ms, daily_token_limit, enabled) VALUES ("
            f"'{TENANT}', NULL, '{scene}', NULL, NULL, NULL, NULL, {temp}, {max_tok}, {timeout}, NULL, true)",
            db,
        )
    psql(
        "INSERT INTO ai_scene_routes (tenant_id, site_id, scene, primary_provider_id, primary_model, "
        "fallback_provider_id, fallback_model, temperature, max_tokens, timeout_ms, daily_token_limit, enabled) VALUES ("
        f"'{TENANT}', NULL, 'embedding', '{P_EMB}', 'small-embed', NULL, NULL, 0.0, 512, 15000, NULL, false)",
        db,
    )

    # business keywords
    kws = [
        (K1, None, "私有化部署", "部署方案", ["私有化", "本地部署", "离线部署"], "high", 100,
         "支持 Docker Compose 与 Kubernetes 私有化交付，按节点授权计费。", True),
        (K1B, None, "私有化", "产品能力", [], "medium", 90, "私有化支持专属部署", True),
        (K2, None, "账单计费", "计费与账单", ["账单", "超额", "发票"], "medium", 80,
         "超额按阶梯单价计费，可申请减免审批。", True),
        (K3, DOCS_SITE, "SDK接入", "技术接入", ["widget", "sdk", "接入手册"], "high", 60,
         "提供 loader.js 与 NPM 包两种接入方式。", True),
        (K4, SHOP_SITE, "退款", "售后政策", ["退货", "七天无理由"], "low", 50,
         "七天无理由退款需满足观看进度条件。", True),
        (K5, None, "停用词", "停用", ["x"], "high", 999, "disabled", False),
    ]
    for (kid, site, kw, cat, syns, prio, hits, hint, enabled) in kws:
        site_sql = f"'{site}'" if site else "NULL"
        syns_arr = "ARRAY[" + ",".join("'" + s.replace("'", "''") + "'" for s in syns) + "]::text[]"
        psql(
            "INSERT INTO business_keywords (id, tenant_id, site_id, keyword, category, synonyms, priority, "
            "intent_hint, hit_count, enabled) VALUES ("
            f"'{kid}', '{TENANT}', {site_sql}, '{kw}', '{cat}', {syns_arr}, '{prio}', "
            f"'{hint}', {hits}, {str(enabled).lower()})",
            db,
        )

    # deterministic FAQ setup
    ans = FAQ_CORP_ANSWER.replace("'", "''")
    psql(
        f"UPDATE faq_documents SET answer_md='{ans}', summary='私有化部署支持 Docker Compose 与 Kubernetes', "
        f"category='部署方案', keywords=ARRAY['私有化部署','私有化','部署方案','产品能力']::text[], "
        f"keyword_ids=ARRAY['{K1}','{K1B}']::uuid[], site_id='{CORP_SITE}', audience='public', status='published', "
        f"knowledge_source_id='{SRC_7701}', version=3 WHERE id='{FAQ_CORP}'",
        db,
    )
    psql(
        f"UPDATE faq_documents SET keywords=ARRAY['SDK接入','路由']::text[], keyword_ids=ARRAY['{K3}']::uuid[], "
        f"audience='public', status='published' WHERE id='{FAQ_DOCS}'",
        db,
    )
    psql(
        f"UPDATE faq_documents SET keywords=ARRAY['退款','教材']::text[], keyword_ids=ARRAY['{K4}']::uuid[], "
        f"audience='public', status='published' WHERE id='{FAQ_SHOP}'",
        db,
    )
    psql(
        "WITH ranked AS (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM faq_documents) "
        "UPDATE faq_documents fd SET updated_at='2026-01-01T00:00:00Z'::timestamptz - (ranked.rn || ' minutes')::interval, "
        "question_hit_count = 100 - ranked.rn FROM ranked WHERE fd.id = ranked.id",
        db,
    )


def set_llm_enabled(enabled):
    exec_both(
        f"UPDATE ai_providers SET enabled={str(enabled).lower()} WHERE id='{P_LLM}'"
    )


# ---------------- mock LLM ----------------

GEN_OK_JSON = json.dumps({"items": [
    {"question": " 安装步骤是什么？ ", "similarQuestions": ["相似1", "  ", "长" * 30, "s2", "s3", "s4"], "answer": " 先安装依赖 "},
    {"question": "如何验证安装？", "similarQuestions": [], "answer": "运行检查命令"},
    {"question": "", "similarQuestions": [], "answer": "空问题"},
    {"question": "无答案问题", "similarQuestions": [], "answer": ""},
    {"question": "问题5", "similarQuestions": [], "answer": "回答5"},
    {"question": "问题6", "similarQuestions": [], "answer": "回答6"},
    {"question": "问题7", "similarQuestions": [], "answer": "回答7"},
    {"question": "问题8", "similarQuestions": [], "answer": "回答8"},
    {"question": "问题9", "similarQuestions": [], "answer": "回答9"},
]}, ensure_ascii=False)

MINE_OK_JSON = json.dumps({"items": [
    {"question": " 客户问 13812345678 怎么退款？ ", "similarQuestions": ["邮箱 a@b.com", "  ", "相似2", "相似3", "相似4", "相似5", "相似6"],
     "answer": " 联系 test@example.com 或 138-1234-5678 处理 "},
    {"question": "", "answer": "x"},
    {"question": "无答案", "answer": ""},
    {"question": "第二问？", "similarQuestions": [], "answer": "第二答"},
]}, ensure_ascii=False)

LEAD_OK_JSON = json.dumps({
    "phone": "+86 138-1234-5678",
    "wechat": "wx_ai_user",
    "name": " AI 小陈 ",
    "company": " AI公司 ",
    "email": " AI@EXAMPLE.COM ",
    "city": " 杭州 ",
    "budget": " 50万 ",
    "intentSummary": " AI 摘要 ",
    "intentLevel": " a ",
    "leadScore": 85.6,
    "tags": ["AI标签", " ", "长" * 30, "标签2", "t3", "t4", "t5", "t6"],
    "customFields": {"plan": "AI企业版", "empty": None, "blank": "   ", "long": "超" * 200},
    "cleanStatus": "cleaned",
    "confidence": 0.8765,
    "cleanNotes": " AI 清洗说明 ",
}, ensure_ascii=False)

LEAD_BAD_JSON = json.dumps({
    "phone": "abc", "wechat": "bad wx", "name": "", "company": "", "email": "bad",
    "city": "", "budget": "", "intentSummary": "", "intentLevel": "Z", "leadScore": "bad",
    "tags": "bad", "customFields": {"ok": " v ", " ": "skip", "k" * 50: "longkey"},
    "cleanStatus": "weird", "confidence": "bad", "cleanNotes": "",
}, ensure_ascii=False)


class MockState:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests = []
        self.counters = {}

    def reset(self):
        with self.lock:
            self.requests = []
            self.counters = {}

    def snapshot(self):
        with self.lock:
            return list(self.requests)

    def record(self, method, path, headers, body):
        h = {k.lower(): v for k, v in headers.items()}
        with self.lock:
            self.requests.append({"method": method, "path": path, "headers": h, "body": body})

    def bump(self, key):
        with self.lock:
            self.counters[key] = self.counters.get(key, 0) + 1
            return self.counters[key]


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

    def _content(self, text):
        self._send_json(200, {
            "choices": [{"message": {"content": text}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 20},
        })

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
        if path == "/mock/envllm/chat/completions":
            if auth != "Bearer sk-env-key":
                self._send_text(401, "bad env auth")
                return
            messages = (body or {}).get("messages") or []
            user = messages[-1].get("content", "") if messages else ""
            if "ENV_GEN" in user:
                content = json.dumps({"items": [{"question": "环境变量问题？", "answer": "环境变量回答"}]}, ensure_ascii=False)
            else:
                content = json.dumps({"decision": "create", "question": "环境变量问题？", "answerMd": "环境变量回答"}, ensure_ascii=False)
            self._content(content)
            return
        if path != "/mock/llm/chat/completions":
            self._send_json(404, {"error": "not found"})
            return
        if auth != "Bearer sk-llm-secret":
            self._send_text(401, "bad llm auth")
            return
        messages = (body or {}).get("messages") or []
        system = next((m.get("content", "") for m in messages if m.get("role") == "system"), "")
        user = ""
        for m in messages:
            if m.get("role") == "user":
                user = m.get("content", "") or ""

        if "FAQ 知识架构师" in system:
            if "FAQ_AI_CREATE" in user:
                self._content(json.dumps({
                    "decision": "create",
                    "decisionReason": " LLM 建议 ",
                    "targetFaqId": None,
                    "question": " AI 生成 13812345678 问题？ ",
                    "summary": " 摘要 a@b.com ",
                    "answerMd": "## 回答\n联系 138-1234-5678 或 a@b.com",
                    "category": "AI分类",
                    "keywords": ["AI词", "私有化", 123],
                    "changeSummary": "",
                    "confidence": 0.8765,
                }, ensure_ascii=False))
                return
            if "FAQ_AI_UPDATE" in user:
                self._content(json.dumps({
                    "decision": "update", "decisionReason": "", "targetFaqId": None,
                    "question": "", "summary": "", "answerMd": "更新答案", "category": "",
                    "keywords": ["新关键词"], "changeSummary": "补充内容", "confidence": 0.91,
                }, ensure_ascii=False))
                return
            if "FAQ_AI_SKIP" in user:
                self._content(json.dumps({
                    "decision": "skip", "decisionReason": "已有覆盖", "targetFaqId": "keep-target-id",
                    "question": "跳过问题", "summary": "", "answerMd": "", "category": "",
                    "keywords": [], "changeSummary": "", "confidence": 0.88,
                }, ensure_ascii=False))
                return
            if "FAQ_AI_FENCE" in user:
                inner = json.dumps({
                    "decision": "create", "decisionReason": "围栏判定", "targetFaqId": None,
                    "question": "围栏问题？", "summary": "围栏摘要", "answerMd": "围栏答案",
                    "category": "围栏分类", "keywords": ["围栏词"], "changeSummary": "",
                    "confidence": 0.9,
                }, ensure_ascii=False)
                self._content(f"```json\n{inner}\n```")
                return
            if "FAQ_AI_NONJSON" in user:
                self._content("not json")
                return
            if "FAQ_AI_FAIL" in user:
                self._send_text(500, "faq llm boom")
                return
            self._content("not json")
            return

        if "企业知识库运营专家" in system:
            if "GEN_AI_OK" in user:
                self._content(GEN_OK_JSON)
                return
            if "GEN_AI_LIST" in user:
                self._content(json.dumps([
                    {"question": "列表问题1？", "similarQuestions": [], "answer": "列表回答1"},
                    {"question": "列表问题2？", "similarQuestions": ["列表相似"], "answer": "列表回答2"},
                ], ensure_ascii=False))
                return
            if "GEN_AI_FENCE" in user:
                self._content("```json\n" + json.dumps({"items": [
                    {"question": "围栏问题？", "similarQuestions": [], "answer": "围栏回答"}
                ]}, ensure_ascii=False) + "\n```")
                return
            if "GEN_AI_BADJSON" in user:
                self._content("not json")
                return
            if "GEN_AI_EMPTYITEMS" in user:
                self._content(json.dumps({"items": []}))
                return
            if "GEN_AI_BADTYPE" in user:
                self._content(json.dumps({"items": "oops"}))
                return
            if "GEN_FAIL" in user:
                self._send_text(500, "gen boom")
                return
            self._content("not json")
            return

        if "客服知识运营专家" in system:
            if "MINE_AI_OK" in user:
                self._content(MINE_OK_JSON)
                return
            if "MINE_AI_FENCE" in user:
                self._content("```json\n" + json.dumps({"items": [
                    {"question": "围栏问？", "similarQuestions": [], "answer": "围栏答"}
                ]}, ensure_ascii=False) + "\n```")
                return
            if "MINE_AI_BADJSON" in user:
                self._content("not json")
                return
            if "MINE_AI_EMPTYITEMS" in user:
                self._content(json.dumps({"items": []}))
                return
            if "MINE_FAIL" in user:
                self._send_text(500, "mine boom")
                return
            self._content("not json")
            return

        if "Copilot" in system:
            if "COPILOT_AI" in user:
                self._content(" AI 建议回复 ")
                return
            if "COPILOT_FAIL" in user:
                self._send_text(500, "copilot boom")
                return
            self._content("")
            return

        if "质检与运营分析专家" in system:
            if "ANALYZE_AI_OK" in user:
                self._content(json.dumps({
                    "summary": " AI 摘要 ", "intentCategory": " AI 分类 ", "tags": ["A", "B"],
                    "sentiment": "满意", "accuracyScore": 150, "toneScore": "-5",
                    "complianceScore": "93.5", "resolved": 0,
                    "knowledgeGapTopic": " 缺口 ", "suggestedFaqQuestion": " 建议问法 ",
                    "reasoning": " 推理 ",
                }, ensure_ascii=False))
                return
            if "ANALYZE_AI_FENCE" in user:
                inner = json.dumps({
                    "summary": "围栏摘要", "intentCategory": "围栏分类", "tags": [],
                    "sentiment": "平和", "accuracyScore": 88.8, "toneScore": 90,
                    "complianceScore": 99, "resolved": True,
                    "knowledgeGapTopic": None, "suggestedFaqQuestion": "",
                    "reasoning": "围栏推理",
                }, ensure_ascii=False)
                self._content(f"```json\n{inner}\n```")
                return
            if "ANALYZE_AI_BAD" in user:
                self._content("not json")
                return
            if "ANALYZE_AI_FAIL" in user:
                self._send_text(500, "analyze boom")
                return
            self._content("")
            return

        if "CRM 线索数据治理" in system:
            if "LEAD_AI_OK" in user:
                self._content("```json\n" + LEAD_OK_JSON + "\n```")
                return
            if "LEAD_AI_BADFIELDS" in user:
                self._content(LEAD_BAD_JSON)
                return
            if "LEAD_SCENE_FALLBACK" in user:
                n = MOCK.bump("LEAD_SCENE_FALLBACK")
                if n <= 2:
                    self._send_text(500, "scene fail")
                    return
                self._content(json.dumps({
                    "phone": "13900001111", "wechat": "", "name": "场景回退", "company": "",
                    "email": "", "city": "", "budget": "", "intentSummary": "", "intentLevel": "B",
                    "leadScore": 70, "tags": ["回退"], "customFields": {}, "cleanStatus": "cleaned",
                    "confidence": 0.8, "cleanNotes": "回退清洗",
                }, ensure_ascii=False))
                return
            if "LEAD_AI_EMPTY" in user:
                self._content("")
                return
            if "LEAD_AI_NONJSON" in user:
                self._content("not json")
                return
            if "LEAD_FAIL" in user:
                self._send_text(500, "lead boom")
                return
            self._content("not json")
            return

        # generic chat / prompt playground
        if "PROMPT_FAIL" in user:
            self._send_text(500, "prompt boom")
            return
        if "PROMPT_OK" in user:
            self._content(" 提示词预览回复 ")
            return
        self._content("默认回复")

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
        input=json.dumps(payload, ensure_ascii=False), capture_output=True, text=True, timeout=240,
    )
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    for line in reversed(lines):
        try:
            return json.loads(line)
        except Exception:
            continue
    raise RuntimeError(f"rust probe failed: rc={p.returncode}\nstdout={p.stdout[-2000:]}\nstderr={p.stderr[-1500:]}")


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
    raise RuntimeError(f"py probe failed: rc={p.returncode}\nstdout={p.stdout[-2000:]}\nstderr={p.stderr[-1500:]}")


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


def normalize_order(v):
    """Sort fields whose order is nondeterministic in Python (set-ordered lists)."""
    if isinstance(v, dict):
        out = {}
        for k, val in v.items():
            val2 = normalize_order(val)
            if k in ("keywordIds", "sourceKbIds", "matchedKeywordIds") and isinstance(val2, list):
                try:
                    val2 = sorted(val2)
                except Exception:
                    pass
            out[k] = val2
        return out
    if isinstance(v, list):
        return [normalize_order(x) for x in v]
    return v


def normalize_embedded_json(v):
    if isinstance(v, str) and v and v[0] in "{[":
        try:
            parsed = json.loads(v)
        except Exception:
            return v
        if isinstance(parsed, (dict, list)):
            return normalize_order(parsed)
        return v
    return v


def norm_req(req):
    hdr = req["headers"]
    keep = {}
    for k in ["authorization", "content-type"]:
        if hdr.get(k) is not None:
            keep[k] = hdr[k]
    body = req["body"]
    if isinstance(body, dict):
        body = normalize_order(body)
        msgs = body.get("messages")
        if isinstance(msgs, list):
            for m in msgs:
                if isinstance(m, dict) and isinstance(m.get("content"), str):
                    m["content"] = normalize_embedded_json(m["content"])
    return {"method": req["method"], "path": req["path"], "headers": keep, "body": body}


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


def run_batch(name, actions, check_requests=True, check_usage=True, env_extra=None, clear_usage=True):
    if clear_usage:
        exec_both("DELETE FROM ai_usage_logs")
    MOCK.reset()
    r = run_rust_probe(actions, env_extra)
    r_reqs = MOCK.snapshot()
    MOCK.reset()
    p = run_py_probe(actions, env_extra)
    p_reqs = MOCK.snapshot()
    assert_close_json(name + " result", normalize_order(strip_latency(r)), normalize_order(strip_latency(p)))
    if check_requests:
        assert_close_json(name + " requests", [norm_req(x) for x in r_reqs], [norm_req(x) for x in p_reqs])
    if check_usage:
        assert_close_json(name + " usage", usage_rows(RUST_DB), usage_rows(NODE_DB))
    print(f"  OK   {name} (actions={len(actions)}, requests={len(r_reqs)})")
    return r, p, r_reqs


def run_one(name, action, check_requests=True, check_usage=True, env_extra=None):
    r, p, reqs = run_batch(name, [action], check_requests=check_requests, check_usage=check_usage,
                           env_extra=env_extra)
    return r[0], p[0], reqs


# ---------------- request builders ----------------

def lead_req(**over):
    r = {
        "tenantId": TENANT,
        "siteId": CORP_SITE,
        "siteName": "示例官网",
        "rawText": "",
        "rawForm": {},
        "messages": [],
        "existingLead": {},
        "customFieldDefs": [],
    }
    r.update(over)
    return r


def faq_req(**over):
    r = {
        "tenantId": TENANT,
        "siteId": CORP_SITE,
        "siteName": "示例官网",
        "mode": "conversation",
        "conversationId": "conv-1",
        "messages": [],
        "questionText": None,
        "keywordText": None,
        "keywordCategory": None,
        "keywordHint": None,
        "policy": {"duplicateSimilarityThreshold": 0.35, "autoPublishConfidence": 0.85},
    }
    r.update(over)
    return r


def gen_req(**over):
    r = {"tenantId": TENANT, "sourceId": "src-1", "sourceTitle": "产品手册", "chunks": [], "count": 8}
    r.update(over)
    return r


def mine_req(**over):
    r = {"tenantId": TENANT, "transcripts": [], "maxItems": 10}
    r.update(over)
    return r


def copilot_req(**over):
    r = {"tenantId": TENANT, "siteId": CORP_SITE, "conversationId": "conv-c1", "history": []}
    r.update(over)
    return r


def analyze_req(**over):
    r = {"tenantId": TENANT, "siteId": CORP_SITE, "siteName": "示例官网",
         "conversationId": "conv-a1", "messages": []}
    r.update(over)
    return r


def chat_req(**over):
    r = {
        "tenantId": TENANT, "siteId": CORP_SITE, "siteName": "示例官网",
        "conversationId": "conv-p1", "message": "私有化部署怎么收费",
        "hmacVerified": False, "currentUrl": "https://example.com/p",
        "history": [], "procedures": [],
        "policy": {"routerModel": "fast-router", "reasonerModel": "reasoner",
                   "confidenceThreshold": 72, "refundCapCny": 500, "supervisorEnabled": True},
        "chatMode": "hybrid", "marketingConfig": {}, "promptProfile": None,
        "leadCaptured": False, "detectedLeadNow": None, "turnCount": 1,
    }
    r.update(over)
    return r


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
        # ---------------- T1 lead cleaner deterministic ----------------
        print("=== T1 lead_clean deterministic ===")
        lead_actions = [
            {"action": "lead_clean", "request": lead_req(
                rawText="预算 5-10万，联系人张三先生 电话 幺三八幺二三四五六七八，微信同号，上海某某科技有限公司，邮箱 A@B.COM，我们在北京",
                rawForm={"city": " 深圳 "})},
            {"action": "lead_clean", "request": lead_req(
                rawText="加我微信：hello_12345 想了解私有化部署", rawForm={"phone": "+86 139-1234-5678"})},
            {"action": "lead_clean", "request": lead_req(
                rawText="联系电话是幺三个八幺二三四五六七八", rawForm={"phone": "0086 13812345678"})},
            {"action": "lead_clean", "request": lead_req(
                rawText="我是李小明，我姓王，公司在上海某某科技有限公司，预算大概3w，找张经理",
                rawForm={"wechat": "微信：wxid_abcdef"})},
            {"action": "lead_clean", "request": lead_req(
                rawText="我叫沈清岚，来自深圳，预算 2-5万元，手机 13700001111，邮箱 TEST@EXAMPLE.COM",
                existingLead={"phone": "13600002222", "intentSummary": "已有摘要"})},
            {"action": "lead_clean", "request": lead_req(
                rawText="我们这边想咨询企业版套餐，请尽快联系",
                rawForm={"name": "  陈总 ", "company": "某某集团", "budget": "50万", "city": "杭州",
                         "email": "boss@corp.cn"},
                customFieldDefs=[
                    {"key": "plan", "label": "套餐", "type": "select", "options": ["企业版", "专业版"],
                     "required": True, "extractionHint": "客户提到的套餐"},
                    {"key": "note", "label": "备注", "type": "text", "options": [], "required": False},
                ])},
            {"action": "lead_clean", "request": lead_req(
                rawText="想了解私有化部署、报价、演示、律师咨询、课程报名、紧急处理",
                rawForm={"company": "测试有限公司", "budget": "12.5k"},
                customFieldDefs=[{"key": "opt1", "label": "选项", "options": ["", "不存在", "演示"]}])},
            {"action": "lead_clean", "request": lead_req(
                rawText="手机号 13800000000 测试", rawForm={"customFields": {"existing": "x"},
                                                             "套餐": "企业版", "empty": ""},
                existingLead={"customFields": {"old": "keep", "empty": ""}})},
            {"action": "lead_clean", "request": lead_req(rawText="需要私有化部署方案")},
            {"action": "lead_clean", "request": lead_req(
                rawText="随便测试", rawForm={"phone": "12345678901"})},
            {"action": "lead_clean", "request": lead_req(
                rawForm={"intentSummary": "通过表单提交，客户需要私有化部署"},
                messages=[
                    {"senderType": "visitor", "content": "电话 13812345678，想问私有化部署", "internalNote": True},
                    {"sender": "visitor", "content": "电话 13812345678，想问私有化部署"},
                    {"senderType": "agent", "content": "好的"},
                ])},
            {"action": "lead_clean", "request": lead_req(
                rawForm={"intentSummary": "客户需要私有化部署和报价"},
                messages=[{"senderType": "visitor", "content": "你好"}])},
            {"action": "lead_clean", "request": lead_req(
                rawText="电话 13812345678 报价", existingLead={"intentSummary": "老客户线索"})},
            {"action": "lead_clean", "request": lead_req(
                rawText="   ", messages=[], existingLead={"intentSummary": "已有线索摘要"})},
            {"action": "lead_clean", "request": lead_req(
                rawText="", messages=[{"senderType": "visitor", "content": "   "}],
                rawForm={"intentSummary": "通过渠道导入"})},
            {"action": "lead_clean", "request": lead_req(
                rawText="", rawForm={"customFields": {"a": "1", "b": False, "c": 0, "d": ""}})},
        ]
        r, _, _ = run_batch("lead deterministic", lead_actions)
        assert r[0]["phone"] == "13812345678" and r[0]["wechat"] == "13812345678"
        assert r[0]["city"] == "深圳" and r[0]["email"] == "a@b.com" and r[0]["name"] == "张三先生"
        assert r[0]["company"] == "上海某某科技有限公司" and r[0]["budget"] == "5-10万"
        assert r[0]["intentLevel"] == "A" and r[0]["leadScore"] == 98 and r[0]["cleanStatus"] == "cleaned"
        assert "识别「微信同号」并自动回填微信号" in r[0]["cleanNotes"]
        assert r[1]["wechat"] == "hello_12345" and r[1]["phone"] == "13912345678"
        assert r[2]["phone"] == "13812345678"
        assert r[3]["wechat"] == "wxid_abcdef" and r[3]["name"] == "王先生/女士"
        assert r[3]["company"] == "上海某某科技有限公司" and r[3]["budget"] == "3w"
        assert r[4]["name"] == "沈清岚" and r[4]["email"] == "test@example.com"
        assert r[4]["phone"] == "13700001111"
        assert r[5]["customFields"]["plan"] == "企业版"
        assert r[6]["customFields"]["opt1"] == "演示"
        assert len(r[6]["tags"]) <= 5
        assert r[7]["cleanStatus"] == "invalid" and r[7]["leadScore"] <= 20
        assert r[7]["customFields"]["old"] == "keep"
        assert r[8]["cleanStatus"] == "invalid"
        assert r[9]["cleanStatus"] == "invalid"
        assert r[10]["intentSummary"].startswith("咨询需求：") and "13812345678" not in r[10]["intentSummary"]
        assert r[11]["intentSummary"] == "客户需要私有化部署和报价"
        assert "报价" in r[12]["intentSummary"]
        assert r[13]["intentSummary"] == "已有线索摘要"
        assert r[14]["intentSummary"].startswith("在「示例官网」")
        assert r[15]["customFields"] == {"a": "1", "b": "False", "c": "0"}
        print("  OK deterministic lead cleaning parity + rules")

        # ---------------- T2 lead cleaner AI ----------------
        print("=== T2 lead_clean AI merge / fallback ===")
        lead_ai = [
            {"action": "lead_clean", "request": lead_req(
                rawText="LEAD_AI_OK 客户需要私有化部署，电话 13700001111",
                rawForm={"city": "上海", "customFields": {"base": "keep"}},
                customFieldDefs=[{"key": "plan", "label": "套餐", "type": "select",
                                  "options": ["企业版", "专业版"], "required": True,
                                  "extractionHint": "客户提到的套餐"}])},
            {"action": "lead_clean", "request": lead_req(
                rawText="LEAD_AI_BADFIELDS 电话 13700002222 邮箱 BAD@X.COM 预算 50万")},
            {"action": "lead_clean", "request": lead_req(rawText="LEAD_SCENE_FALLBACK 电话 13700003333")},
            {"action": "lead_clean", "request": lead_req(rawText="LEAD_AI_EMPTY 电话 13700004444")},
            {"action": "lead_clean", "request": lead_req(rawText="LEAD_AI_NONJSON 电话 13700005555")},
            {"action": "lead_clean", "request": lead_req(rawText="LEAD_FAIL 电话 13700006666")},
        ]
        r, _, reqs = run_batch("lead AI", lead_ai)
        ok = r[0]
        assert ok["phone"] == "13812345678" and ok["wechat"] == "wx_ai_user" and ok["email"] == "ai@example.com"
        assert ok["name"] == "AI 小陈" and ok["company"] == "AI公司" and ok["city"] == "杭州" and ok["budget"] == "50万"
        assert ok["intentSummary"] == "AI 摘要" and ok["intentLevel"] == "A" and ok["leadScore"] == 86
        assert ok["tags"] == ["AI标签", "长" * 20, "标签2", "t3", "t4"], ok["tags"]
        assert ok["customFields"]["base"] == "keep" and ok["customFields"]["plan"] == "AI企业版"
        assert "empty" not in ok["customFields"] and "blank" not in ok["customFields"]
        assert len(ok["customFields"]["long"]) == 160 and ok["cleanNotes"] == "AI 清洗说明"
        assert ok["cleanMode"] == "ai:chat-model"
        bad = r[1]
        assert bad["phone"] == "13700002222" and bad["email"] == "bad@x.com" and bad["budget"] == "50万"
        assert bad["cleanStatus"] in ("cleaned", "needs_review", "invalid") and bad["cleanMode"] == "ai:chat-model"
        assert bad["leadScore"] != "bad" and isinstance(bad["leadScore"], int)
        assert bad["confidence"] == 0.88
        assert bad["customFields"]["ok"] == "v" and ("k" * 40) in bad["customFields"]
        assert r[2]["phone"] == "13900001111" and r[2]["name"] == "场景回退"
        assert r[3]["phone"] == "13700004444" and r[3]["cleanMode"] == "deterministic-rules"
        assert r[4]["phone"] == "13700005555" and r[4]["cleanMode"] == "deterministic-rules"
        assert r[5]["phone"] == "13700006666" and r[5]["cleanMode"] == "deterministic-rules"
        # verify schema hint appears in LLM prompt for action 0
        user0 = reqs[0]["body"]["messages"][1]["content"]
        assert "客户提到的套餐" in user0 and "企业版, 专业版" in user0
        assert "【原始表单 JSON】：\n{\"city\": \"上海\"" in user0
        print("  OK AI merge/guardrail fallback + scene fallback + prompt formatting")

        # ---------------- T3 FAQ analyze deterministic ----------------
        print("=== T3 FAQ analyze (deterministic branches) ===")
        faq_det = [
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="你好", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="手机号 13812345678", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="conversation", siteId=CORP_SITE,
                messages=[{"sender": "visitor", "content": "你好"}])},
            {"action": "faq_analyze", "request": faq_req(
                mode="conversation", siteId=CORP_SITE,
                messages=[{"sender": "visitor", "content": "zzzz qqqq xxxx"}])},
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="请联系 13812345678 询问私有化部署报价", siteId=CORP_SITE,
                policy={"duplicateSimilarityThreshold": 0.56, "autoPublishConfidence": 0.85})},
            {"action": "faq_analyze", "request": faq_req(
                mode="keyword_gap", keywordText="私有化部署", keywordHint="想了解部署周期",
                keywordCategory="部署方案", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="keyword_gap", keywordText="私有化部署？", keywordHint="", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="conversation", siteId=CORP_SITE,
                messages=[
                    {"sender": "visitor", "content": "私有化部署怎么收费？"},
                    {"sender": "agent", "content": "支持 Docker Compose 部署"},
                    {"sender": "ai", "content": "我们可以提供私有化部署方案"},
                    {"sender": "visitor", "content": "另外，账单超额怎么开票？"},
                    {"sender": "visitor", "content": "那能先给我演示一下吗？"},
                    {"sender": "visitor", "content": "顺便问，SDK接入文档在哪？"},
                ])},
            {"action": "faq_analyze", "request": faq_req(
                mode="conversation", siteId=SITE_202,
                messages=[{"sender": "visitor", "content": "账单计费超额怎么算？"}])},
            {"action": "faq_analyze", "request": faq_req(
                mode="conversation", siteId=CORP_SITE, policy={"duplicateSimilarityThreshold": 0.35},
                messages=[
                    {"sender": "visitor", "content": "集团有多个独立品牌官网，能否统一后台管理 AI 客服并支持私有化部署？"},
                ])},
            {"action": "faq_analyze", "request": faq_req(
                mode="conversation", siteId=CORP_SITE, policy={"duplicateSimilarityThreshold": 0.35},
                messages=[
                    {"sender": "visitor", "content": "集团有多个独立品牌官网，能否统一后台管理 AI 客服并支持私有化部署？"},
                    {"sender": "agent", "content": "人工顾问补充：支持按季度扩容节点并提供等保测评协助，同时赠送迁移培训服务。"},
                ])},
            {"action": "faq_analyze", "request": faq_req(
                mode="conversation", siteId=CORP_SITE, policy={"duplicateSimilarityThreshold": 0.35},
                messages=[
                    {"sender": "visitor", "content": "集团有多个独立品牌官网，能否统一后台管理 AI 客服并支持私有化部署？还有账单计费问题"},
                ])},
        ]
        r, _, _ = run_batch("faq analyze deterministic", faq_det)
        assert r[0]["items"][0]["decision"] == "skip" and r[0]["items"][0]["confidence"] == 0.95
        assert "寒暄" in r[0]["items"][0]["decisionReason"]
        assert r[1]["items"][0]["decision"] == "skip"
        assert r[2]["items"][0]["decision"] == "skip" and r[2]["items"][0]["extractedQuestion"] == "你好"
        assert r[3]["items"][0]["decision"] == "skip" and "信息量不足" in r[3]["items"][0]["decisionReason"]
        assert r[4]["items"][0]["extractedQuestion"].find("13812345678") == -1
        assert r[4]["items"][0]["decision"] == "create" and r[4]["items"][0]["engineMode"] == "hybrid-rag-deterministic"
        assert r[5]["items"][0]["extractedQuestion"] == "关于「私有化部署」的常见问题与配置/使用说明？", r[5]
        assert r[5]["items"][0]["category"] == "部署方案"
        assert r[6]["items"][0]["extractedQuestion"] == "关于「私有化部署」的常见问题：私有化部署？"
        assert r[7]["topicCount"] == 3, r[7]
        assert r[8]["items"][0]["decision"] == "create" and r[8]["items"][0]["audience"] == "authenticated", r[8]
        assert r[8]["items"][0]["sourceKbIds"] == [SRC_7703]
        assert r[9]["items"][0]["decision"] == "skip" and r[9]["items"][0]["targetFaqId"] == FAQ_CORP_ID, r[9]
        assert r[10]["items"][0]["decision"] == "update" and r[10]["items"][0]["targetFaqId"] == FAQ_CORP_ID, r[10]
        assert "人工顾问补充实践" in r[10]["items"][0]["answerMd"]
        assert r[10]["items"][0]["answerMd"].count("## 最新对话补充与延伸解答") == 1
        assert r[10]["items"][0]["category"] == "部署方案"
        assert r[11]["items"][0]["decision"] == "update", r[11]
        assert "账单计费" in r[11]["items"][0]["changeSummary"], r[11]["items"][0]
        assert "**核心业务口径（账单计费）**" in r[11]["items"][0]["answerMd"]
        print("  OK FAQ analyze deterministic topics/keywords/FAQ match/update/skip/create/audience")

        # ---------------- T4 FAQ analyze AI ----------------
        print("=== T4 FAQ analyze AI paths ===")
        faq_ai = [
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="FAQ_AI_CREATE 私有化部署怎么收费", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="FAQ_AI_UPDATE 私有化部署怎么收费", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="FAQ_AI_SKIP 私有化部署", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="FAQ_AI_FENCE 私有化部署", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="FAQ_AI_NONJSON 私有化部署", siteId=CORP_SITE)},
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="FAQ_AI_FAIL 私有化部署", siteId=CORP_SITE)},
        ]
        r, _, _ = run_batch("faq analyze AI", faq_ai)
        it = r[0]["items"][0]
        assert r[0]["engineMode"] == "llm:chat-model"
        assert it["decision"] == "create" and it["engineMode"] == "llm:chat-model"
        assert "13812345678" not in it["question"] and "a@b.com" not in it["summary"]
        assert "138-1234-5678" not in it["answerMd"] and "a@b.com" not in it["answerMd"]
        assert it["matchedKeywords"][:2] == ["AI词", "私有化"] and "私有化部署" in it["matchedKeywords"]
        assert it["confidence"] == 0.876 and it["decisionReason"].strip() == "LLM 建议"
        assert it["category"] == "AI分类" and it["targetFaqId"] is None
        it = r[1]["items"][0]
        assert it["decision"] == "update" and it["targetFaqId"] == FAQ_CORP_ID
        assert it["question"].endswith("？") and "私有化部署怎么收费" in it["question"]
        assert it["category"] == "部署方案" and it["answerMd"] == "更新答案"
        assert it["changeSummary"] == "补充内容" and it["confidence"] == 0.91
        it = r[2]["items"][0]
        assert it["decision"] == "skip" and it["targetFaqId"] == "keep-target-id"
        it = r[3]["items"][0]
        assert it["decision"] == "create" and it["category"] == "围栏分类"
        assert r[4]["items"][0]["engineMode"] == "hybrid-rag-deterministic"
        assert r[5]["items"][0]["engineMode"] == "hybrid-rag-deterministic"
        print("  OK FAQ analyze LLM create/update/skip/fence/nonjson/fail")

        # ---------------- T5 FAQ generate ----------------
        print("=== T5 faq_generate ===")
        chunks = [
            "【安装指南】\n第一步安装依赖，然后运行命令。",
            "   \n  ",
            "# 标题\n" + "内容" * 250,
            "",
            "普通首行  有尾随空格】  \n正文",
            "第六个片段\n内容6",
            "第七个片段\n内容7",
            "第八个片段\n内容8",
            "第九个片段\n内容9",
            "第十个片段\n内容10",
            "第十一个片段\n内容11",
            "第十二个片段\n内容12",
            "第十三个片段\n内容13",
            "第十四个片段\n内容14",
            "第十五个片段\n内容15",
        ]
        gen_actions = [
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=chunks, count=5)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=chunks, count=0)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=chunks[:3], count=25)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=["GEN_AI_OK\n内容"], count=3)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=["GEN_AI_LIST\n内容"], count=2)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=["GEN_AI_FENCE"], count=5)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=["GEN_AI_BADJSON\n内容"], count=2)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=["GEN_AI_EMPTYITEMS\n内容"], count=2)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=["GEN_AI_BADTYPE\n内容"], count=2)},
            {"action": "faq_generate", "request": gen_req(sourceTitle="产品手册", chunks=["GEN_FAIL\n内容"], count=2)},
        ]
        r, _, _ = run_batch("faq generate", gen_actions)
        assert r[0]["mode"] == "deterministic-fallback"
        assert len(r[0]["items"]) == 3, r[0]  # chunks 1 & 3 are blank -> skipped
        assert r[0]["items"][0]["question"].startswith("关于「产品手册」中的安装指南")
        assert r[0]["items"][1]["question"].startswith("关于「产品手册」中的标题")
        assert r[0]["items"][2]["question"].endswith("普通首行  有尾随空格，具体规则是什么？")
        assert r[0]["items"][0]["duplicateChunkId"] is not None
        assert r[1]["mode"] == "deterministic-fallback" and len(r[1]["items"]) == 1
        assert r[2]["mode"] == "deterministic-fallback" and len(r[2]["items"]) == 2
        it = r[3]["items"][0]
        assert r[3]["mode"] == "ai:chat-model"
        assert it["question"] == "安装步骤是什么？" and it["answer"] == "先安装依赖"
        assert it["similarQuestions"] == ["相似1", "长" * 30, "s2", "s3", "s4"]
        assert len(r[3]["items"]) == 2
        assert r[4]["mode"] == "ai:chat-model" and len(r[4]["items"]) == 2
        assert r[4]["items"][0]["question"] == "列表问题1？" and r[4]["items"][1]["similarQuestions"] == ["列表相似"]
        assert r[5]["mode"] == "ai:chat-model" and r[5]["items"][0]["question"] == "围栏问题？"
        assert r[6]["mode"] == "deterministic-fallback"
        assert r[7]["mode"] == "ai:chat-model" and r[7]["items"][0]["question"].startswith("关于「产品手册」中的GEN_AI_EMPTYITEMS")
        assert r[8]["mode"] == "deterministic-fallback"
        assert r[9]["mode"] == "deterministic-fallback"
        print("  OK generate deterministic/AI/fallback + count clamps + duplicates")

        # ---------------- T6 FAQ mine ----------------
        print("=== T6 faq_mine ===")
        transcripts = [
            {"conversationId": "conv-12345678-abcd", "knowledgeGapTopic": "退款流程 13812345678",
             "messages": [
                 {"senderType": "visitor", "content": "我的手机号 13812345678，想退款怎么办？"},
                 {"senderType": "ai", "content": "AI 回答"},
                 {"senderType": "agent", "content": "请联系 test@example.com 或 138-1234-5678 处理，订单 ORD-1234"},
                 {"senderType": "agent", "content": "内部备注", "internalNote": True},
             ]},
            {"conversationId": "conv-2", "knowledgeGapTopic": "",
             "messages": [
                 {"senderType": "visitor", "content": "私有化部署怎么收费？"},
                 {"senderType": "agent", "content": "支持 Docker Compose 部署"},
                 {"senderType": "ai", "content": "可提供方案"},
             ]},
            {"conversationId": "conv-3", "messages": [
                {"senderType": "visitor", "content": ""},
                {"senderType": "agent", "content": "只有回复"},
            ]},
        ]
        mine_actions = [
            {"action": "faq_mine", "request": mine_req(transcripts=transcripts, maxItems=10)},
            {"action": "faq_mine", "request": mine_req(transcripts=transcripts, maxItems=0)},
            {"action": "faq_mine", "request": mine_req(transcripts=transcripts, maxItems=99)},
            {"action": "faq_mine", "request": mine_req(transcripts=[
                {"conversationId": "conv-ai", "messages": [
                    {"senderType": "visitor", "content": "MINE_AI_OK 我的手机 13812345678"},
                ]}
            ])},
            {"action": "faq_mine", "request": mine_req(transcripts=[
                {"conversationId": "conv-fence", "messages": [{"senderType": "visitor", "content": "MINE_AI_FENCE"}]}
            ])},
            {"action": "faq_mine", "request": mine_req(transcripts=[
                {"conversationId": "conv-bad", "messages": [{"senderType": "visitor", "content": "MINE_AI_BADJSON 电话 13812345678"}]}
            ])},
            {"action": "faq_mine", "request": mine_req(transcripts=[
                {"conversationId": "conv-empty", "messages": [{"senderType": "visitor", "content": "MINE_AI_EMPTYITEMS 电话 13812345678"}]}
            ])},
            {"action": "faq_mine", "request": mine_req(transcripts=[
                {"conversationId": "conv-fail", "messages": [{"senderType": "visitor", "content": "MINE_FAIL 电话 13812345678"}]}
            ])},
        ]
        r, _, reqs = run_batch("faq mine", mine_actions)
        assert r[0]["mode"] == "deterministic-fallback" and len(r[0]["items"]) == 2
        assert r[0]["items"][0]["question"] == "我的手机号 [手机号]，想退款怎么办？"
        assert r[0]["items"][0]["answer"] == "请联系 [邮箱] 或 [手机号] 处理，订单 [订单号]"
        assert r[0]["items"][1]["question"] == "私有化部署怎么收费？"
        assert "13812345678" not in reqs[0]["body"]["messages"][1]["content"]
        assert "#" not in reqs[0]["body"]["messages"][1]["content"]
        assert len(r[1]["items"]) == 1 and r[2]["items"] and len(r[2]["items"]) <= 2
        it = r[3]["items"][0]
        assert r[3]["mode"] == "ai:chat-model"
        assert it["question"] == "客户问 [手机号] 怎么退款？"
        assert it["answer"] == "联系 [邮箱] 或 [手机号] 处理"
        assert it["similarQuestions"][0] == "邮箱 [邮箱]" and len(it["similarQuestions"]) == 5
        assert len(r[3]["items"]) == 2
        assert r[4]["mode"] == "ai:chat-model" and r[4]["items"][0]["question"] == "围栏问？"
        assert r[5]["mode"] == "deterministic-fallback"
        assert r[6]["mode"] == "ai:chat-model"
        assert r[7]["mode"] == "deterministic-fallback"
        print("  OK mine deterministic/AI PII scrub/fallbacks")

        # ---------------- T7 copilot suggest ----------------
        print("=== T7 copilot_suggest ===")
        cop_actions = [
            {"action": "copilot_suggest", "request": copilot_req(history=[
                {"sender": "visitor", "content": "账单多扣了怎么办"}])},
            {"action": "copilot_suggest", "request": copilot_req(history=[
                {"sender": "visitor", "content": "想了解私有化部署报价"}])},
            {"action": "copilot_suggest", "request": copilot_req(history=[
                {"sender": "visitor", "content": "产品有哪些版本"}])},
            {"action": "copilot_suggest", "request": copilot_req(siteId=EMPTY_SITE, history=[
                {"sender": "visitor", "content": "你好"}])},
            {"action": "copilot_suggest", "request": copilot_req(history=[
                {"sender": "visitor", "content": "最早问题"},
                {"sender": "ai", "content": "最早回答"},
                {"sender": "visitor", "content": "旧问题"},
                {"sender": "ai", "content": "旧回答"},
                {"sender": "visitor", "content": "第二问"},
                {"content": "无发送者"},
                {"sender": "", "content": "空发送者"},
                {"sender": "agent", "content": "人工回复"},
                {"sender": "visitor", "content": "第三问"},
                {"sender": "visitor", "content": "COPILOT_AI 的问题"},
            ])},
            {"action": "copilot_suggest", "request": copilot_req(history=[
                {"sender": "visitor", "content": "COPILOT_FAIL 私有化部署报价"}])},
        ]
        r, _, _ = run_batch("copilot", cop_actions)
        assert r[0]["model"] == "deterministic" and "账单超额明细" in r[0]["suggestion"]
        assert r[1]["model"] == "deterministic" and "私有化部署架构" in r[1]["suggestion"]
        assert "已结合《" in r[2]["suggestion"] and r[2]["citations"]
        assert r[3]["model"] == "deterministic" and "完整查看了您当前会话" in r[3]["suggestion"]
        assert r[4]["model"] == "chat-model" and r[4]["suggestion"] == "AI 建议回复"
        assert r[5]["model"] == "deterministic" and "私有化部署架构" in r[5]["suggestion"]
        print("  OK copilot deterministic branches + LLM/failure + history format")

        # ---------------- T8 analyze conversation ----------------
        print("=== T8 analyze_conversation ===")
        ana_actions = [
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "账单多扣了 2000 元怎么退款"},
                {"senderType": "ai", "content": "好的", "confidence": 0.5},
            ])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "SDK React HMAC 接入怎么弄"},
                {"senderType": "ai", "content": "请参考文档", "confidence": "0.5"},
            ])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "订单物流到哪了"}])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "私有化部署报价多少"}])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "普通产品问题"}])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "手机号 13812345678 的问题，请帮我转接人工处理这个很长很长的问题"},
                {"senderType": "system", "content": "系统消息已接管", "internalNote": True},
                {"senderType": "ai", "content": "好的"},
            ])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[])},
            {"action": "analyze_conversation", "request": analyze_req(siteId=None, siteName="默认站", messages=[
                {"senderType": "visitor", "content": "ANALYZE_AI_OK 帮我分析"},
                {"senderType": "agent", "content": "已处理"},
            ])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "ANALYZE_AI_FENCE 会话"}])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "ANALYZE_AI_BAD 账单"}])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "ANALYZE_AI_FAIL 账单"}])},
            {"action": "analyze_conversation", "request": analyze_req(messages=[
                {"senderType": "visitor", "content": "ANALYZE_AI_EMPTY 订单"}])},
        ]
        r, _, reqs = run_batch("analyze conversation", ana_actions)
        assert r[0]["intentCategory"] == "账单与计费" and r[0]["accuracyScore"] == 78.0 and r[0]["toneScore"] == 94.0
        assert r[0]["knowledgeGapTopic"].startswith("账单与计费：")
        assert r[0]["suggestedFaqQuestion"].startswith("如何处理「")
        assert r[1]["intentCategory"] == "技术接入" and r[1]["knowledgeGapTopic"]
        assert r[2]["intentCategory"] == "售后与物流" and r[2]["knowledgeGapTopic"] is None
        assert r[3]["intentCategory"] == "售前与报价" and r[3]["tags"] == ["企业版咨询", "高意向"]
        assert r[4]["intentCategory"] == "产品咨询" and r[4]["knowledgeGapTopic"] is None
        assert r[5]["sentiment"] == "急迫" and r[5]["knowledgeGapTopic"] and "13812345678" not in r[5]["summary"]
        assert r[6]["summary"] == "访客在 示例官网 咨询「客户咨询」，归类为产品咨询。"
        assert r[7]["analysisMode"] == "ai:chat-model" and r[7]["accuracyScore"] == 100.0
        assert r[7]["toneScore"] == 0.0 and r[7]["complianceScore"] == 93.5
        assert r[7]["resolved"] is False and r[7]["summary"] == " AI 摘要 "
        assert r[7]["knowledgeGapTopic"] == " 缺口 " and r[7]["suggestedFaqQuestion"] == " 建议问法 "
        assert r[8]["analysisMode"] == "ai:chat-model" and r[8]["accuracyScore"] == 88.8
        assert r[8]["knowledgeGapTopic"] is None and r[8]["suggestedFaqQuestion"] is None
        assert r[8]["resolved"] is True and r[8]["tags"] == []
        assert r[9]["analysisMode"] == "deterministic-fallback" and r[9]["intentCategory"] == "账单与计费"
        assert r[10]["analysisMode"] == "deterministic-fallback" and r[10]["intentCategory"] == "账单与计费"
        assert r[11]["analysisMode"] == "deterministic-fallback" and r[11]["intentCategory"] == "售后与物流"
        print("  OK analyze conversation deterministic/AI/fallback + clamping")

        # ---------------- T9 prompt playground ----------------
        print("=== T9 prompts/test ===")
        prompt_actions = [
            {"action": "prompt_test", "request": chat_req(dryRunOnly=True, message="私有化部署怎么收费")},
            {"action": "prompt_test", "request": chat_req(dryRunOnly=False, message="PROMPT_OK 私有化部署怎么收费")},
            {"action": "prompt_test", "request": chat_req(dryRunOnly=False, message="PROMPT_FAIL 私有化部署")},
            {"action": "prompt_test", "request": chat_req(dryRunOnly=False, message="转人工 私有化部署")},
        ]
        r, _, reqs = run_batch("prompt test live", prompt_actions)
        assert r[0]["reply"] == "（仅编译提示词与知识检索预览，未触发真实大模型调用）"
        assert r[0]["engineMode"] == "dry-run+bm25+trgm-fallback"
        assert r[0]["compiledSystemPrompt"].startswith("你是「示例官网」的示例官网顾问")
        assert r[0]["ragHits"] and len(r[0]["ragHits"][0]["content"]) <= 400
        assert r[0]["llmConfigured"] is True and r[0]["activeModel"] == "chat-model"
        assert r[1]["reply"] == "提示词预览回复"
        assert r[1]["engineMode"] == "llm(chat-model)+bm25+trgm-fallback"
        assert r[2]["engineMode"] == "bm25+trgm-fallback-llm-fallback"
        assert r[3]["engineMode"] == "bm25+trgm-fallback-persona-hybrid" and r[3]["handoff"] is True
        # only actions 1 (1 req) and 2 (2 retries) call LLM; dry-run and explicit handoff do not
        assert len(reqs) == 3
        set_llm_enabled(False)
        r, _, reqs = run_batch("prompt test no live llm", [
            {"action": "prompt_test", "request": chat_req(dryRunOnly=False, message="私有化部署怎么收费")},
        ])
        assert r[0]["engineMode"] == "bm25+trgm-fallback-persona-hybrid"
        assert r[0]["llmConfigured"] is False and r[0]["activeModel"] is None
        assert r[0]["activeProviderName"] is None and len(reqs) == 0
        set_llm_enabled(True)
        print("  OK prompt playground dry-run/live/fail/handoff/no-llm")

        # ---------------- T10 HTTP endpoints ----------------
        print("=== T10 Rust HTTP endpoints ===")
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
        logf = open("/tmp/omnidesk-ai-tools-http.log", "w")
        server = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=senv, stdout=logf, stderr=subprocess.STDOUT)
        for _ in range(120):
            try:
                st, _, _ = http_req("GET", "/api/health")
                if st == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("rust server not ready (see /tmp/omnidesk-ai-tools-http.log)")
        IH = {"X-Internal-Token": INTERNAL_TOKEN}

        endpoints = [
            ("/v1/leads/clean", "lead_clean", lead_req(rawText="LEAD_AI_OK 电话 13700001111"), False),
            ("/v1/faq/analyze", "faq_analyze", faq_req(mode="question", questionText="FAQ_AI_CREATE 私有化部署怎么收费"), False),
            ("/v1/faq/generate-from-source", "faq_generate", gen_req(sourceTitle="产品手册", chunks=["GEN_AI_OK"], count=2), False),
            ("/v1/faq/mine-from-conversations", "faq_mine", mine_req(transcripts=[{"conversationId": "c", "messages": [{"senderType": "visitor", "content": "MINE_AI_OK"}]}]), False),
            ("/v1/copilot/suggest", "copilot_suggest", copilot_req(history=[{"sender": "visitor", "content": "COPILOT_AI"}]), False),
            ("/v1/analyze/conversation", "analyze_conversation", analyze_req(messages=[{"senderType": "visitor", "content": "ANALYZE_AI_OK"}]), False),
            ("/v1/prompts/test", "prompt_test", chat_req(message="PROMPT_OK 私有化部署怎么收费"), True),
        ]
        for path, action, payload_req, has_dry in endpoints:
            st, _, _ = http_req("POST", path, {"Content-Type": "application/json"}, payload_req)
            assert st == 401, (path, st)
            MOCK.reset()
            st, _, body = http_req("POST", path, {**IH, "Content-Type": "application/json"}, payload_req)
            srv_reqs = MOCK.snapshot()
            MOCK.reset()
            py_body = run_py_probe({"action": action, "request": payload_req})
            py_reqs = MOCK.snapshot()
            assert st == 200, (path, st, body)
            assert_close_json(f"http {path}", strip_latency(body), strip_latency(py_body))
            assert_close_json(f"http {path} requests", [norm_req(x) for x in srv_reqs], [norm_req(x) for x in py_reqs])
            print(f"  OK {path} parity")
        # minimal validation error
        st, _, body = http_req("POST", "/v1/leads/clean", {**IH, "Content-Type": "application/json"}, {})
        assert st == 422, (st, body)

        server.terminate()
        try:
            server.wait(timeout=5)
        except Exception:
            server.kill()
        server = None
        logf.close()
        print("  OK token guard / validation / parity for all 7 endpoints")

        # ---------------- T11 env LLM fallback (faq_pipeline._call_llm_json) ----------------
        print("=== T11 LLM_API_KEY env fallback (faq_pipeline._call_llm_json) ===")
        env_r = {"LLM_API_KEY": "sk-env-key", "LLM_BASE_URL": base_for("rust", "envllm"), "LLM_MODEL": "env-model"}
        env_p = {"LLM_API_KEY": "sk-env-key", "LLM_BASE_URL": base_for("py", "envllm"), "LLM_MODEL": "env-model"}
        actions = [
            {"action": "faq_analyze", "request": faq_req(
                mode="question", questionText="ENV_FAQ 私有化部署怎么收费", siteId=CORP_SITE)},
        ]
        exec_both("DELETE FROM ai_usage_logs")
        MOCK.reset()
        r = run_rust_probe(actions, env_r)
        r_reqs = MOCK.snapshot()
        MOCK.reset()
        p = run_py_probe(actions, env_p)
        p_reqs = MOCK.snapshot()
        assert_close_json("env fallback result", strip_latency(r), strip_latency(p))
        assert_close_json("env fallback requests", [norm_req(x) for x in r_reqs], [norm_req(x) for x in p_reqs])
        assert_close_json("env fallback usage", usage_rows(RUST_DB), usage_rows(NODE_DB))
        it = r[0]["items"][0]
        assert it["engineMode"] == "llm:env-model" and it["decision"] == "create"
        assert it["question"] == "环境变量问题？" and it["answerMd"] == "环境变量回答"
        assert [x["path"] for x in r_reqs] == [
            "/mock/llm/chat/completions", "/mock/envllm/chat/completions"
        ], [x["path"] for x in r_reqs]
        assert r_reqs[1]["headers"]["authorization"] == "Bearer sk-env-key"
        assert r_reqs[1]["body"]["model"] == "env-model" and r_reqs[1]["body"]["temperature"] == 0.2
        assert r_reqs[1]["body"]["response_format"] == {"type": "json_object"}
        print("  OK env fallback request/output parity")

        print("\nAI TOOLS (LEAD/FAQ/QA/COPILOT/PROMPT) PARITY E2E: ALL PASS")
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
