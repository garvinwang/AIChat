#!/usr/bin/env python3
"""Conversation evolution flywheel E2E suite.

Covers:
  - migration 016 schema + watchtower sweep (auto_on_lead / auto_idle_sweep)
  - auto FAQ forced pending review + buyerSourced / buyerConverted flags
  - lead insight attribution (human_closer_win / agent_persuaded / spontaneous_high_intent) + upsert
  - proposal auto-generation threshold, manual generation, A/B preview, guardrails,
    fork exclusive, sequential reuse, reject, rollback (clean fork + marketing restore + conflict)
  - tenant isolation, billing AI gate, audit logs, per-conversation advisory lock
"""
import json
import os
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "smart-server")
DB = "smart_evo_test"
PLATFORM = "11111111-1111-4111-8111-111111111111"
TENANT_A = "eeee1111-1111-4111-8111-111111111111"
TENANT_B = "eeee2222-2222-4222-8222-222222222222"
USER_A_OWNER = "eeee1111-0000-4000-8000-000000000101"
USER_A_AGENT = "eeee1111-0000-4000-8000-000000000102"
USER_B_OWNER = "eeee2222-0000-4000-8000-000000000201"
SITE_A = "eeee1111-0000-4000-8000-000000000301"
SITE_B = "eeee2222-0000-4000-8000-000000000302"
PROMPT_A = "eeee1111-0000-4000-8000-000000000401"
PROMPT_B = "eeee2222-0000-4000-8000-000000000402"
PROVIDER_ID = "eeee0000-0000-4000-8000-000000000501"
MODEL_ID = "mock-chat"

VISITORS = {n: f"eeee{'>' if False else 'a'}1111-0000-4000-8000-{n:012d}" for n in []}
V_AGENT_A = "eeee1111-0000-4000-8000-000000001101"
V_HUMAN_A = "eeee1111-0000-4000-8000-000000001102"
V_AGENT2_A = "eeee1111-0000-4000-8000-000000001103"
V_SPONT_A = "eeee1111-0000-4000-8000-000000001104"
V_SETTLED_A = "eeee1111-0000-4000-8000-000000001105"
V_B = "eeee2222-0000-4000-8000-000000001201"
V_WORKER_A = "eeee1111-0000-4000-8000-000000001106"

CONV_AGENT_A = "eeee1111-0000-4000-8000-000000002101"
CONV_HUMAN_A = "eeee1111-0000-4000-8000-000000002102"
CONV_AGENT2_A = "eeee1111-0000-4000-8000-000000002103"
CONV_SPONT_A = "eeee1111-0000-4000-8000-000000002104"
CONV_SETTLED_A = "eeee1111-0000-4000-8000-000000002105"
CONV_B = "eeee2222-0000-4000-8000-000000002201"
CONV_SETTLED_OFF = "eeee1111-0000-4000-8000-000000002106"
CONV_WORKER_A = "eeee1111-0000-4000-8000-000000002107"

LEAD_AGENT_A = "eeee1111-0000-4000-8000-000000003101"
LEAD_HUMAN_A = "eeee1111-0000-4000-8000-000000003102"
LEAD_AGENT2_A = "eeee1111-0000-4000-8000-000000003103"
LEAD_SPONT_A = "eeee1111-0000-4000-8000-000000003104"
LEAD_B = "eeee2222-0000-4000-8000-000000003201"
LEAD_WORKER_A = "eeee1111-0000-4000-8000-000000003105"

MOCK = {"proposal": None, "calls": []}


class MockLlm(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, code, obj):
        raw = json.dumps(obj, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        if self.path.endswith("/embeddings"):
            self._json(200, {"data": [{"embedding": [0.01] * 1536}]})
            return
        if not self.path.endswith("/chat/completions"):
            self.send_response(404)
            self.end_headers()
            return
        messages = body.get("messages") or []
        sys_prompt = ""
        if messages and messages[0].get("role") == "system":
            sys_prompt = messages[0].get("content") or ""
        MOCK["calls"].append(sys_prompt[:80])
        if "FAQ 知识架构师" in sys_prompt:
            content = json.dumps({
                "decision": "create",
                "decisionReason": "用户提供了可复用的业务问答",
                "targetFaqId": None,
                "question": "企业版怎么收费？",
                "summary": "说明企业版报价与方案评估方式",
                "answerMd": "企业版按年度订阅，可按人数与用量定制，提交需求后可获取专属报价测算表。",
                "category": "价格与方案",
                "keywords": ["价格", "企业版"],
                "changeSummary": "自动沉淀企业版报价说明",
                "confidence": 0.93,
            }, ensure_ascii=False)
        elif "归因分类 attributionType" in sys_prompt:
            content = json.dumps({
                "attributionType": "agent_persuaded",
                "buyerCoreIntent": "了解企业版服务报价",
                "convertedAtTurn": 2,
                "winningUtterance": "先给方案区间，再发报价测算表。",
                "visitorTriggerQuote": "请问企业版怎么收费？",
                "effectiveHook": "免费报价测算表",
                "objectionResolved": "化解顾虑后留电",
                "tacticTags": ["先答疑后邀号", "价值钩子"],
                "coachingTakeaway": "先解答报价再自然邀约留电。",
                "confidence": 0.91,
            }, ensure_ascii=False)
        elif "字段级局部优化提案" in sys_prompt:
            proposal = MOCK.get("proposal") or {
                "targetScope": "agent_prompt",
                "targetField": "leadGuidePrompt",
                "patchMode": "append_snippet",
                "topicKey": "patch_one",
                "title": "补充结论先行邀号准则",
                "diagnosisSummary": "正反样本对比表明先给结论再邀号转化更高。",
                "expectedImpact": "提升留资率",
                "suggestedValue": "先回答客户问题，必要时邀请留下联系方式。\n【测试追加】先给结论再邀请留电。",
                "snippetOnly": "【测试追加】先给结论再邀请留电。",
                "replayTestMessage": "请问企业版怎么收费？",
                "confidence": 0.9,
            }
            content = json.dumps({"proposals": [proposal]}, ensure_ascii=False)
        else:
            content = "您好，已收到您的咨询，我们会尽快为您解答。"
        self._json(200, {
            "model": MODEL_ID,
            "choices": [{"message": {"role": "assistant", "content": content}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20},
        })


def load_env():
    vals = {}
    for line in open(os.path.join(ROOT, ".env")):
        line = line.strip()
        if line and not line.startswith("#") and "=" in line:
            k, v = line.split("=", 1)
            vals[k.strip()] = v.strip()
    return vals


VALS = load_env()


def b64url(raw: bytes) -> str:
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


import base64
import hashlib
import hmac


def sign_jwt(sub, tenant_id, role, username="u", name="u"):
    iat = int(time.time()); exp = iat + 3600
    header = b64url(json.dumps({"alg": "HS256", "typ": "JWT"}, separators=(",", ":")).encode())
    payload = b64url(json.dumps({
        "sub": sub, "username": username, "name": name, "role": role,
        "tenantId": tenant_id, "iat": iat, "exp": exp,
    }, ensure_ascii=False, separators=(",", ":")).encode())
    sig = hmac.new(VALS["JWT_SECRET"].encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest()
    return f"{header}.{payload}.{b64url(sig)}"


def psql(sql, db=DB):
    p = subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", db,
         "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(f"psql failed: {p.stderr}\nSQL: {sql[:800]}")
    return p.stdout.strip()


def db_url():
    return VALS["DATABASE_URL"].rsplit("/", 1)[0] + "/" + DB


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


def http(method, path, body=None, token=None, base=None):
    h = {"Content-Type": "application/json"}
    if token:
        h["Authorization"] = "Bearer " + token
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"{base}{path}", data=data, method=method, headers=h)
    try:
        r = urllib.request.urlopen(req, timeout=60)
        raw = r.read().decode()
        try:
            return r.status, json.loads(raw or "{}")
        except Exception:
            return r.status, raw
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, raw


def wait_ready(port):
    for _ in range(200):
        try:
            if urllib.request.urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1).status == 200:
                return
        except Exception:
            time.sleep(0.25)
    raise RuntimeError("server not ready")


def seed(llm_port):
    subprocess.run(
        ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB};"],
        check=True, capture_output=True,
    )
    env = dict(os.environ); env.update(VALS); env["DATABASE_URL"] = db_url(); env["SEED_DEMO_DATA"] = "false"
    subprocess.run([RUST_BIN, "--mode", "migrate"], cwd=ROOT, env=env, check=True, capture_output=True)
    pw_hash = psql("SELECT password_hash FROM admin_users WHERE username='admin' LIMIT 1")
    platform_admin = psql("SELECT id FROM admin_users WHERE username='admin' LIMIT 1")

    def conv(cid, tid, sid, vid, status, updated_expr, lead_cap, turns, objection=False, summary=""):
        return f"""INSERT INTO conversations (id, tenant_id, site_id, visitor_id, status, updated_at, lead_captured, visitor_turn_count, lead_card_shown_count, lead_objection_hit, last_visitor_message, summary)
          VALUES ('{cid}', '{tid}', '{sid}', '{vid}', '{status}', {updated_expr}, {str(lead_cap).lower()}, {turns}, 1, {str(objection).lower()}, '请问企业版怎么收费？', '{summary}');"""

    def msg(cid, sender, content, card=False, ts=0):
        return f"INSERT INTO messages (conversation_id, sender_type, content, lead_card_shown, created_at) VALUES ('{cid}', '{sender}', '{content}', {str(card).lower()}, NOW() - INTERVAL '{120 - ts} minutes');"

    def lead(lid, tid, sid, cid, vid, phone, summary="了解企业版报价"):
        return f"""INSERT INTO leads (id, tenant_id, site_id, conversation_id, visitor_id, phone, status, capture_channel, intent_level, lead_score, intent_summary)
          VALUES ('{lid}', '{tid}', '{sid}', '{cid}', '{vid}', '{phone}', 'new', 'inline_card', 'A', 88, '{summary}');"""

    stmts = [
        f"""INSERT INTO tenants (id, name, kind, status, company_name) VALUES
            ('{TENANT_A}', 'E公司A', 'customer', 'active', 'E公司A'),
            ('{TENANT_B}', 'E公司B', 'customer', 'active', 'E公司B');""",
        f"""INSERT INTO subscriptions (id, tenant_id, status, renewal_price_cents, included_conversations_per_period) VALUES
            (gen_random_uuid(), '{TENANT_A}', 'trial', 980000, 500),
            (gen_random_uuid(), '{TENANT_B}', 'trial', 980000, 500);""",
        f"""INSERT INTO billing_periods (id, tenant_id, kind, starts_at, quota_total) VALUES
            (gen_random_uuid(), '{TENANT_A}', 'trial', NOW() - INTERVAL '1 hour', 500),
            (gen_random_uuid(), '{TENANT_B}', 'trial', NOW() - INTERVAL '1 hour', 500);""",
        f"""INSERT INTO admin_users (id, tenant_id, username, email, name, password_hash, role, status) VALUES
            ('{USER_A_OWNER}', '{TENANT_A}', 'eowner', NULL, 'A管理员', '{pw_hash}', 'tenant_owner', 'active'),
            ('{USER_A_AGENT}', '{TENANT_A}', 'eagent', NULL, 'A坐席', '{pw_hash}', 'tenant_agent', 'active'),
            ('{USER_B_OWNER}', '{TENANT_B}', 'ebowner', NULL, 'B管理员', '{pw_hash}', 'tenant_owner', 'active');""",
        f"""INSERT INTO agent_prompts (id, tenant_id, name, slug, category, description, site_ids, is_default, enabled, version, role_prompt, knowledge_prompt, lead_guide_prompt, guardrail_prompt, output_style_prompt, variables_json, updated_by) VALUES
            ('{PROMPT_A}', '{TENANT_A}', 'A默认模板', 'a-default', 'hybrid', '', '{{}}'::uuid[], TRUE, TRUE, 1,
             '你是A站点的专业顾问', '基于知识库回答', '先回答客户问题，必要时邀请留下联系方式。', '绝不承诺100%效果', '简洁专业',
             '{{"objectionHandling":"原有异议话术","leadTriggerTiming":"inherit","phoneGuideEnabled":true,"phoneGuideLevel":"balanced","maxReplyChars":260,"valueHookOverride":"","slaTextOverride":""}}'::jsonb, 'system'),
            ('{PROMPT_B}', '{TENANT_B}', 'B默认模板', 'b-default', 'hybrid', '', '{{}}'::uuid[], TRUE, TRUE, 1,
             '你是B站点的专业顾问', '基于知识库回答', 'B站点引导留电。', '绝不承诺100%效果', '简洁专业',
             '{{"objectionHandling":"B异议话术","leadTriggerTiming":"inherit","phoneGuideEnabled":true,"phoneGuideLevel":"balanced","maxReplyChars":260,"valueHookOverride":"","slaTextOverride":""}}'::jsonb, 'system');""",
        f"""INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, status, service_status, prompt_id, chat_mode, marketing_config_json, faq_config_json) VALUES
            ('{SITE_A}', '{TENANT_A}', 'sk_evo_a', 'E站点A', ARRAY['a.example.test']::text[], 'active', 'ok', '{PROMPT_A}', 'hybrid',
             '{{"valueHook":"原钩子","leadTriggerTiming":"intent_or_turn2","highIntentKeywords":["价格","企业版"]}}'::jsonb, '{{"faqEnabled":true}}'::jsonb),
            ('{SITE_B}', '{TENANT_B}', 'sk_evo_b', 'E站点B', ARRAY['b.example.test']::text[], 'active', 'ok', '{PROMPT_B}', 'hybrid',
             '{{"valueHook":"B钩子","leadTriggerTiming":"intent_or_turn2","highIntentKeywords":["价格"]}}'::jsonb, '{{"faqEnabled":true}}'::jsonb);""",
        f"""INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, models_json, enabled)
            VALUES ('{PROVIDER_ID}', '{PLATFORM}', 'mock', 'openai_compatible', 'http://127.0.0.1:{llm_port}/v1', 'sk-mock', 'sk-***', '[{{"id":"{MODEL_ID}","capabilities":["chat","embedding"]}}]'::jsonb, TRUE);""",
        f"""UPDATE ai_scene_routes SET primary_provider_id = '{PROVIDER_ID}', primary_model = '{MODEL_ID}', enabled = TRUE
            WHERE tenant_id = '{PLATFORM}' AND site_id IS NULL AND scene IN ('chat_reply', 'auto_analysis', 'faq_generation');""",
    ]
    for vid, tid, sid in [
        (V_AGENT_A, TENANT_A, SITE_A), (V_HUMAN_A, TENANT_A, SITE_A), (V_AGENT2_A, TENANT_A, SITE_A),
        (V_SPONT_A, TENANT_A, SITE_A), (V_SETTLED_A, TENANT_A, SITE_A), (V_WORKER_A, TENANT_A, SITE_A),
        (V_B, TENANT_B, SITE_B),
    ]:
        stmts.append(f"INSERT INTO visitors (id, tenant_id, site_id, visitor_uid) VALUES ('{vid}', '{tid}', '{sid}', 'v-{vid[-6:]}');")
    stmts += [
        conv(CONV_AGENT_A, TENANT_A, SITE_A, V_AGENT_A, "resolved", "NOW() - INTERVAL '15 minutes'", True, 2, True),
        conv(CONV_HUMAN_A, TENANT_A, SITE_A, V_HUMAN_A, "resolved", "NOW() - INTERVAL '20 minutes'", True, 2, False),
        conv(CONV_AGENT2_A, TENANT_A, SITE_A, V_AGENT2_A, "resolved", "NOW() - INTERVAL '25 minutes'", True, 2, False),
        conv(CONV_SPONT_A, TENANT_A, SITE_A, V_SPONT_A, "resolved", "NOW() - INTERVAL '30 minutes'", True, 1, False),
        conv(CONV_SETTLED_A, TENANT_A, SITE_A, V_SETTLED_A, "resolved", "NOW() - INTERVAL '40 minutes'", False, 3, False),
        conv(CONV_B, TENANT_B, SITE_B, V_B, "resolved", "NOW() - INTERVAL '15 minutes'", True, 2, False),
        conv(CONV_SETTLED_OFF, TENANT_A, SITE_A, V_SETTLED_A, "resolved", "NOW() - INTERVAL '45 minutes'", False, 0, False),
    ]
    # messages
    stmts += [
        msg(CONV_AGENT_A, "visitor", "请问企业版怎么收费？", ts=1),
        msg(CONV_AGENT_A, "ai", "企业版按年度计费，我可以先给您报价区间，发您完整测算表需要留个电话或微信。", card=True, ts=2),
        msg(CONV_AGENT_A, "visitor", "好的，13800138001", ts=3),
        msg(CONV_AGENT_A, "ai", "已收到您的联系方式（13800138001），稍后发送报价测算表。", ts=4),
        msg(CONV_HUMAN_A, "visitor", "我想了解私有化部署报价", ts=5),
        msg(CONV_HUMAN_A, "agent", "您好，我是顾问王经理，我先帮您梳理私有化部署清单，留下电话即可发送报价。", card=True, ts=6),
        msg(CONV_HUMAN_A, "visitor", "13800138002", ts=7),
        msg(CONV_AGENT2_A, "visitor", "你们有哪些版本和价格？", ts=8),
        msg(CONV_AGENT2_A, "ai", "我们提供标准版与企业版，留下联系方式即可获取专属报价清单。", card=True, ts=9),
        msg(CONV_AGENT2_A, "visitor", "13800138003", ts=10),
        msg(CONV_SPONT_A, "visitor", "我手机13800138004 加微信联系我", ts=11),
        msg(CONV_SPONT_A, "ai", "已收到您的联系方式（13800138004），马上联系您。", ts=12),
        msg(CONV_SETTLED_A, "visitor", "企业版支持私有化部署吗？", ts=13),
        msg(CONV_SETTLED_A, "ai", "支持私有化部署，可按需定制。", ts=14),
        msg(CONV_SETTLED_A, "visitor", "那我们再考虑一下", ts=15),
        msg(CONV_SETTLED_A, "ai", "好的，有需要随时咨询。", ts=16),
        msg(CONV_B, "visitor", "B租户企业版怎么收费？", ts=17),
        msg(CONV_B, "ai", "B租户报价请留电话。", card=True, ts=18),
        msg(CONV_B, "visitor", "13800138005", ts=19),
        msg(CONV_SETTLED_OFF, "visitor", "自动提炼关闭测试问题", ts=20),
        msg(CONV_SETTLED_OFF, "ai", "自动提炼关闭测试回答", ts=21),
    ]
    stmts += [
        lead(LEAD_AGENT_A, TENANT_A, SITE_A, CONV_AGENT_A, V_AGENT_A, "13800138001"),
        lead(LEAD_HUMAN_A, TENANT_A, SITE_A, CONV_HUMAN_A, V_HUMAN_A, "13800138002"),
        lead(LEAD_AGENT2_A, TENANT_A, SITE_A, CONV_AGENT2_A, V_AGENT2_A, "13800138003"),
        lead(LEAD_SPONT_A, TENANT_A, SITE_A, CONV_SPONT_A, V_SPONT_A, "13800138004"),
        lead(LEAD_B, TENANT_B, SITE_B, CONV_B, V_B, "13800138005"),
    ]
    psql("\n".join(stmts))
    return platform_admin


def run():
    llm_port = free_port()
    server = HTTPServer(("127.0.0.1", llm_port), MockLlm)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    platform_admin = seed(llm_port)
    port = free_port()
    env = dict(os.environ); env.update(VALS)
    env["DATABASE_URL"] = db_url()
    env["API_PORT"] = str(port)
    env["RELEASES_DIR"] = f"/tmp/smart-evo-releases-{port}"
    env["STORAGE_DIR"] = f"/tmp/smart-evo-storage-{port}"
    os.makedirs(env["RELEASES_DIR"], exist_ok=True); os.makedirs(env["STORAGE_DIR"], exist_ok=True)
    env["SEED_DEMO_DATA"] = "false"; env["AUTH_DEV_BYPASS"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env["REDIS_URL"] = env["REDIS_URL"].rsplit("/", 1)[0] + "/12"
    base = f"http://127.0.0.1:{port}"
    log = open(f"/tmp/smart-evo-{port}.log", "w")
    proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
    failures = []

    def check(name, cond, detail=""):
        if cond:
            print(f"  ok   {name}")
        else:
            print(f"  FAIL {name} {detail}")
            failures.append(name)

    try:
        wait_ready(port)
        owner_a = sign_jwt(USER_A_OWNER, TENANT_A, "tenant_owner", "eowner", "A管理员")
        agent_a = sign_jwt(USER_A_AGENT, TENANT_A, "tenant_agent", "eagent", "A坐席")
        owner_b = sign_jwt(USER_B_OWNER, TENANT_B, "tenant_owner", "ebowner", "B管理员")

        # hide the pre-seeded off-switch conversation for now
        psql(f"UPDATE conversations SET updated_at = NOW() + INTERVAL '2 hours' WHERE id='{CONV_SETTLED_OFF}'")

        print("=== 1. watchtower sweep: auto FAQ pending + lead insights + auto proposal ===")
        st, sweep = http("POST", "/api/v1/evolution/sweep", {"siteId": SITE_A, "limit": 20, "autoPropose": True, "includeActiveConverted": True}, owner_a, base)
        check("sweep succeeds", st in (200, 201) and not sweep.get("skippedByLock"), f"{st} {sweep}")
        check("sweep processed 5 conversations", sweep.get("processedConversations") == 5, sweep)
        check("sweep extracted 4 insights", sweep.get("insightsExtracted") == 4, sweep)
        check("auto FAQ created", sweep.get("faqCreatedOrUpdated", 0) >= 5, sweep)
        check("auto proposal generated (3 teaching insights threshold)", sweep.get("proposalsGenerated") == 1, sweep)

        st, summary = http("GET", f"/api/v1/evolution/summary?siteId={SITE_A}", None, owner_a, base)
        check("summary pending proposal 1", st == 200 and summary["proposals"]["pending"] == 1, summary)
        check("summary insight attribution counts", summary["insights"]["total"] == 4 and summary["insights"]["humanCloserWin"] == 1 and summary["insights"]["agentPersuaded"] == 2 and summary["insights"]["spontaneousHighIntent"] == 1 and summary["insights"]["unusedTeachingCount"] == 0, summary)
        check("summary queue is drained", summary["queue"]["pendingConvertedConversations"] == 0 and summary["queue"]["pendingSettledConversations"] == 0, summary)

        st, insights = http("GET", f"/api/v1/evolution/insights?siteId={SITE_A}&limit=40", None, owner_a, base)
        by_conv = {i["conversationId"]: i for i in insights.get("items", [])}
        check("human closer attribution", by_conv.get(CONV_HUMAN_A, {}).get("attributionType") == "human_closer_win", by_conv.get(CONV_HUMAN_A))
        check("agent persuaded attribution", by_conv.get(CONV_AGENT_A, {}).get("attributionType") == "agent_persuaded", by_conv.get(CONV_AGENT_A))
        check("spontaneous attribution", by_conv.get(CONV_SPONT_A, {}).get("attributionType") == "spontaneous_high_intent", by_conv.get(CONV_SPONT_A))
        check("insight text sanitized (no phone)", "1380013800" not in json.dumps(insights, ensure_ascii=False), "phone leaked")
        check("insight used_in_proposal true for teaching", by_conv.get(CONV_AGENT_A, {}).get("usedInProposal") is True, by_conv.get(CONV_AGENT_A))

        st, conv_detail = http("GET", f"/api/v1/conversations/{CONV_HUMAN_A}", None, owner_a, base)
        check("conversation detail returns leadInsight", st == 200 and conv_detail.get("item", {}).get("leadInsight", {}).get("attributionType") == "human_closer_win", conv_detail.get("item", {}).get("leadInsight"))
        st, lead_detail = http("GET", f"/api/v1/leads/{LEAD_HUMAN_A}", None, owner_a, base)
        check("lead detail returns leadInsight", st == 200 and lead_detail.get("leadInsight", {}).get("attributionType") == "human_closer_win", lead_detail.get("leadInsight"))

        print("=== 2. FAQ forced pending + buyer flags + triggers ===")
        docs = psql(f"SELECT status || ',' || (SELECT count(*) FROM faq_generation_jobs j WHERE j.tenant_id='{TENANT_A}') FROM faq_documents WHERE tenant_id='{TENANT_A}' LIMIT 1")
        pending_cnt = int(psql(f"SELECT COUNT(*) FROM faq_documents WHERE tenant_id='{TENANT_A}' AND status='pending_review'"))
        published_cnt = int(psql(f"SELECT COUNT(*) FROM faq_documents WHERE tenant_id='{TENANT_A}' AND status='published'"))
        check("auto FAQs are forced pending_review", pending_cnt >= 5 and published_cnt == 0, f"pending={pending_cnt} published={published_cnt}")
        triggers = psql(f"SELECT string_agg(DISTINCT trigger_type, ',') FROM faq_generation_jobs WHERE tenant_id='{TENANT_A}'")
        check("new trigger types used", "auto_on_lead" in triggers and "auto_idle_sweep" in triggers, triggers)
        st, faq_list = http("GET", "/api/v1/faqs", None, owner_a, base)
        faqs_items = faq_list.get("items", []) if isinstance(faq_list, dict) else []
        check("faq list buyerSourced present", st == 200 and any(f.get("buyerSourced") is True for f in faqs_items), "no buyerSourced true")
        st, revs = http("GET", "/api/v1/faqs/reviews/pending", None, owner_a, base)
        rev_items = revs.get("items", []) if isinstance(revs, dict) else []
        check("pending revisions buyerConverted flag", bool(rev_items) and all("buyerConverted" in r for r in rev_items) and rev_items[0].get("buyerConverted") is True, rev_items[:2])
        # auto publish on but unattended must stay pending
        psql(f"UPDATE tenants SET model_policy_json = jsonb_set(coalesce(model_policy_json,'{{}}'::jsonb), '{{faqAutomation}}', '{{\"autoPublishEnabled\":true,\"autoPublishConfidence\":0.5,\"autoTriggerOnResolve\":true}}'::jsonb, true) WHERE id='{PLATFORM}'")
        psql(f"UPDATE conversations SET updated_at=NOW() - INTERVAL '50 minutes', visitor_turn_count=3, evolution_analyzed_at=NULL, evolution_analyzed_turn=0 WHERE id='{CONV_SETTLED_OFF}'")
        st, sweep_off = http("POST", "/api/v1/evolution/sweep", {"siteId": SITE_A, "limit": 20, "autoPropose": False}, owner_a, base)
        still_pending = int(psql(f"SELECT COUNT(*) FROM faq_documents WHERE tenant_id='{TENANT_A}' AND status='published'"))
        check("unattended sweep never auto publishes", still_pending == 0, f"published={still_pending} sweep={sweep_off}")

        # auto trigger switch off skips settled conversations
        psql(f"UPDATE tenants SET model_policy_json = jsonb_set(coalesce(model_policy_json,'{{}}'::jsonb), '{{faqAutomation}}', '{{\"autoPublishEnabled\":false,\"autoTriggerOnResolve\":false}}'::jsonb, true) WHERE id='{PLATFORM}'")
        psql(f"UPDATE conversations SET updated_at=NOW() - INTERVAL '50 minutes', visitor_turn_count=3, evolution_analyzed_at=NULL, evolution_analyzed_turn=0 WHERE id='{CONV_SETTLED_OFF}'")
        jobs_before = int(psql(f"SELECT COUNT(*) FROM faq_generation_jobs WHERE conversation_id='{CONV_SETTLED_OFF}'"))
        st, sweep_disabled = http("POST", "/api/v1/evolution/sweep", {"siteId": SITE_A, "limit": 20, "autoPropose": False}, owner_a, base)
        jobs_after = int(psql(f"SELECT COUNT(*) FROM faq_generation_jobs WHERE conversation_id='{CONV_SETTLED_OFF}'"))
        check("auto trigger off skips settled FAQ", st in (200, 201) and jobs_after == jobs_before and sweep_disabled.get("processedConversations") == 0, f"{sweep_disabled}")
        psql(f"UPDATE tenants SET model_policy_json = jsonb_set(coalesce(model_policy_json,'{{}}'::jsonb), '{{faqAutomation}}', '{{\"autoPublishEnabled\":false,\"autoTriggerOnResolve\":true}}'::jsonb, true) WHERE id='{PLATFORM}'")

        print("=== 3. manual extract, lock, dedup ===")
        lock_psql = subprocess.Popen(
            ["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", DB, "-c",
             f"SELECT pg_advisory_lock(hashtextextended('evolution:conv:{CONV_AGENT_A}',0)); SELECT pg_sleep(3);"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        time.sleep(0.6)
        st, locked = http("POST", f"/api/v1/evolution/conversations/{CONV_AGENT_A}/extract", {"force": True, "generateProposalImmediate": False}, owner_a, base)
        lock_psql.wait()
        check("conversation advisory lock returns skippedByLock", st in (200, 201) and locked.get("skippedByLock") is True, f"{st} {locked}")
        st, extracted = http("POST", f"/api/v1/evolution/conversations/{CONV_AGENT_A}/extract", {"force": True, "generateProposalImmediate": False}, owner_a, base)
        check("manual extract succeeds", st in (200, 201) and not extracted.get("skippedByLock") and extracted.get("insight", {}).get("attributionType") == "agent_persuaded", f"{st} {extracted}")
        ins_cnt = int(psql(f"SELECT COUNT(*) FROM lead_conversation_insights WHERE tenant_id='{TENANT_A}' AND conversation_id='{CONV_AGENT_A}'"))
        check("insight upsert keeps one row per conversation", ins_cnt == 1, ins_cnt)

        print("=== 4. proposal lifecycle: A/B, guardrails, fork, sequential reuse, reject, rollback ===")
        st, proplist = http("GET", f"/api/v1/evolution/proposals?siteId={SITE_A}&status=pending", None, owner_a, base)
        p1 = proplist["items"][0] if proplist.get("items") else None
        check("pending proposal listed", st == 200 and p1 is not None, proplist)
        p1_id = p1["id"]
        st, ab = http("POST", f"/api/v1/evolution/proposals/{p1_id}/ab-test", {"message": "请问企业版怎么收费？"}, owner_a, base)
        check("A/B preview returns before/after", st in (200, 201) and isinstance(ab.get("before"), dict) and isinstance(ab.get("after"), dict), ab)
        before_prompt = json.dumps(ab.get("before", {}).get("compiledSystemPrompt", ""), ensure_ascii=False)
        after_prompt = json.dumps(ab.get("after", {}).get("compiledSystemPrompt", ""), ensure_ascii=False)
        check("A/B after compiles suggested snippet", "测试追加" in after_prompt and "测试追加" not in before_prompt, f"before={before_prompt[:100]} after={after_prompt[:100]}")

        st, bad1 = http("POST", f"/api/v1/evolution/proposals/{p1_id}/apply", {"editedValue": "100%包过，绝对没有风险"}, owner_a, base)
        st2, bad2 = http("POST", f"/api/v1/evolution/proposals/{p1_id}/apply", {"editedValue": "联系我 13800138000"}, owner_a, base)
        st3, bad3 = http("POST", f"/api/v1/evolution/proposals/{p1_id}/apply", {"editedValue": "访问 https://evil.example/x"}, owner_a, base)
        check("guardrail rejects forbidden claim / phone / external URL", st == 400 and st2 == 400 and st3 == 400, f"{st} {st2} {st3}")

        st, applied1 = http("POST", f"/api/v1/evolution/proposals/{p1_id}/apply", {"forkSiteExclusive": True}, owner_a, base)
        it1 = applied1.get("item", {}) if isinstance(applied1, dict) else {}
        check("apply with fork succeeds", st in (200, 201) and it1.get("status") == "applied" and it1.get("promptId") != PROMPT_A, f"{st} {applied1}")
        fork_id = it1.get("promptId")
        site_prompt = psql(f"SELECT prompt_id FROM sites WHERE id='{SITE_A}'")
        check("site bound to forked prompt", site_prompt == fork_id, f"{site_prompt} vs {fork_id}")
        fork_version = psql(f"SELECT version FROM agent_prompts WHERE id='{fork_id}'")
        rev_cnt = int(psql(f"SELECT COUNT(*) FROM agent_prompt_revisions WHERE prompt_id='{fork_id}'"))
        check("fork v1 + revision created", fork_version == "1" and rev_cnt == 1, f"v={fork_version} rev={rev_cnt}")
        live_field = psql(f"SELECT lead_guide_prompt FROM agent_prompts WHERE id='{fork_id}'")
        check("fork contains appended snippet", "测试追加" in live_field and "先回答客户问题" in live_field, live_field)

        # second proposal: site_marketing valueHook -> apply -> manual edit -> rollback conflict -> restore -> rollback
        MOCK["proposal"] = {
            "targetScope": "site_marketing", "targetField": "valueHook", "patchMode": "update_value",
            "topicKey": "hook_upgrade", "title": "升级留电钩子", "diagnosisSummary": "实测高转化钩子",
            "expectedImpact": "提升留电率", "suggestedValue": "免费专属诊断报告", "snippetOnly": "免费专属诊断报告",
            "replayTestMessage": "请问企业版怎么收费？", "confidence": 0.88,
        }
        st, gen2 = http("POST", "/api/v1/evolution/proposals/generate", {"siteId": SITE_A, "maxProposals": 2}, owner_a, base)
        check("manual generate site_marketing proposal", st in (200, 201) and len(gen2.get("created", [])) == 1, f"{st} {gen2}")
        p2 = gen2["created"][0]
        st, applied2 = http("POST", f"/api/v1/evolution/proposals/{p2['id']}/apply", {}, owner_a, base)
        hook_val = psql(f"SELECT marketing_config_json->>'valueHook' FROM sites WHERE id='{SITE_A}'")
        check("site marketing proposal applied", st in (200, 201) and applied2.get("item", {}).get("status") == "applied" and hook_val == "免费专属诊断报告", f"{st} {hook_val}")
        psql(f"UPDATE sites SET marketing_config_json = jsonb_set(marketing_config_json, '{{valueHook}}', '\"手工改动值\"') WHERE id='{SITE_A}'")
        st, conflict_rb = http("POST", f"/api/v1/evolution/proposals/{p2['id']}/rollback", {}, owner_a, base)
        check("rollback conflict when field manually changed", st == 409, f"{st} {conflict_rb}")
        check("conflict does not overwrite manual value", psql(f"SELECT marketing_config_json->>'valueHook' FROM sites WHERE id='{SITE_A}'") == "手工改动值")
        psql(f"UPDATE sites SET marketing_config_json = jsonb_set(marketing_config_json, '{{valueHook}}', '\"免费专属诊断报告\"') WHERE id='{SITE_A}'")
        st, rb2 = http("POST", f"/api/v1/evolution/proposals/{p2['id']}/rollback", {}, owner_a, base)
        check("rollback restores site marketing field", st in (200, 201) and rb2.get("item", {}).get("status") == "rolled_back" and psql(f"SELECT marketing_config_json->>'valueHook' FROM sites WHERE id='{SITE_A}'") == "原钩子", f"{st} {rb2}")

        # reject + duplicate fingerprint on regeneration
        MOCK["proposal"] = {
            "targetScope": "agent_prompt", "targetField": "leadGuidePrompt", "patchMode": "append_snippet",
            "topicKey": "patch_reject", "title": "待拒绝提案", "diagnosisSummary": "用于拒绝测试",
            "expectedImpact": "无", "suggestedValue": "先回答客户问题，必要时邀请留下联系方式。\n【待拒绝片段】", "snippetOnly": "【待拒绝片段】",
            "replayTestMessage": "请问企业版怎么收费？", "confidence": 0.8,
        }
        st, gen3 = http("POST", "/api/v1/evolution/proposals/generate", {"siteId": SITE_A, "maxProposals": 1}, owner_a, base)
        p3 = gen3["created"][0] if gen3.get("created") else None
        check("generate reject proposal", st in (200, 201) and p3 is not None, f"{st} {gen3}")
        st, rej = http("POST", f"/api/v1/evolution/proposals/{p3['id']}/reject", {"reason": "不符合品牌调性"}, owner_a, base)
        check("reject pending proposal", st in (200, 201) and rej.get("item", {}).get("status") == "rejected" and rej.get("item", {}).get("rejectReason") == "不符合品牌调性", rej)
        st, rej_again = http("POST", f"/api/v1/evolution/proposals/{p3['id']}/reject", {"reason": "再次"}, owner_a, base)
        check("reject handled proposal fails", st == 400, f"{st} {rej_again}")
        st, gen3b = http("POST", "/api/v1/evolution/proposals/generate", {"siteId": SITE_A, "maxProposals": 1}, owner_a, base)
        check("duplicate fingerprint not recreated", st in (200, 201) and len(gen3b.get("created", [])) == 0, f"{st} {gen3b}")

        # clean fork rollback (fork remains v1 and untouched)
        st, rb1 = http("POST", f"/api/v1/evolution/proposals/{p1_id}/rollback", {}, owner_a, base)
        site_prompt2 = psql(f"SELECT prompt_id FROM sites WHERE id='{SITE_A}'")
        fork_enabled = psql(f"SELECT enabled FROM agent_prompts WHERE id='{fork_id}'")
        check("fork v1 rollback restores original prompt and disables fork", st in (200, 201) and rb1.get("item", {}).get("status") == "rolled_back" and site_prompt2 == PROMPT_A and fork_enabled == "f", f"{st} {site_prompt2} {fork_enabled} {rb1}")

        # agent_prompt surgical rollback after a later manual edit
        MOCK["proposal"] = {
            "targetScope": "agent_prompt", "targetField": "leadGuidePrompt", "patchMode": "append_snippet",
            "topicKey": "patch_surgical", "title": "字段级手术回滚测试", "diagnosisSummary": "测试",
            "expectedImpact": "提升", "suggestedValue": "先回答客户问题，必要时邀请留下联系方式。\n【术后片段】", "snippetOnly": "【术后片段】",
            "replayTestMessage": "请问企业版怎么收费？", "confidence": 0.8,
        }
        st, gen5 = http("POST", "/api/v1/evolution/proposals/generate", {"siteId": SITE_A, "maxProposals": 1}, owner_a, base)
        p5 = gen5["created"][0] if gen5.get("created") else None
        check("generate surgical proposal", st in (200, 201) and p5 is not None, f"{st} {gen5}")
        st, app5 = http("POST", f"/api/v1/evolution/proposals/{p5['id']}/apply", {}, owner_a, base)
        check("apply agent_prompt proposal on default prompt", st in (200, 201) and app5.get("item", {}).get("status") == "applied", f"{st} {app5}")
        psql(f"UPDATE agent_prompts SET lead_guide_prompt = lead_guide_prompt || E'\n【后续手动追加】', version = version + 1 WHERE id='{PROMPT_A}'")
        st, rb5 = http("POST", f"/api/v1/evolution/proposals/{p5['id']}/rollback", {}, owner_a, base)
        live_after = psql(f"SELECT lead_guide_prompt FROM agent_prompts WHERE id='{PROMPT_A}'")
        check("agent_prompt surgical rollback removes only own snippet", st in (200, 201) and rb5.get("item", {}).get("status") == "rolled_back" and "术后片段" not in live_after and "后续手动追加" in live_after, f"{st} {live_after}")

        print("=== 5. tenant isolation & billing gate ===")
        st, cross_summary = http("GET", f"/api/v1/evolution/summary?siteId={SITE_A}", None, owner_b, base)
        check("cross-tenant summary siteId rejected", st == 404, f"{st} {cross_summary}")
        st, cross_props = http("GET", f"/api/v1/evolution/proposals?siteId={SITE_A}", None, owner_b, base)
        check("cross-tenant proposals rejected", st == 404, f"{st} {cross_props}")
        st, cross_extract = http("POST", f"/api/v1/evolution/conversations/{CONV_AGENT_A}/extract", {}, owner_b, base)
        check("cross-tenant extract rejected", st == 404, f"{st} {cross_extract}")
        st, cross_apply = http("POST", f"/api/v1/evolution/proposals/{p2['id']}/apply", {}, owner_b, base)
        check("cross-tenant apply rejected", st == 404, f"{st} {cross_apply}")
        st, b_props = http("GET", "/api/v1/evolution/proposals?siteId=all", None, owner_b, base)
        check("tenant B sees no tenant A proposals", st == 200 and len(b_props.get("items", [])) == 0, b_props)
        st, anon = http("GET", "/api/v1/evolution/summary", None, None, base)
        check("unauthenticated summary 401", st == 401, st)
        st, agent_props = http("GET", f"/api/v1/evolution/proposals?siteId={SITE_A}", None, agent_a, base)
        check("tenant agent can read in own tenant", st == 200, f"{st} {agent_props}")

        # prepare a pending proposal for suspended-tenant non-AI apply test
        MOCK["proposal"] = {
            "targetScope": "site_marketing", "targetField": "valueHook", "patchMode": "update_value",
            "topicKey": "hook_suspended", "title": "暂停期非AI采纳测试", "diagnosisSummary": "测试",
            "expectedImpact": "提升", "suggestedValue": "免费方案清单2", "snippetOnly": "免费方案清单2",
            "replayTestMessage": "请问企业版怎么收费？", "confidence": 0.8,
        }
        st, gen4 = http("POST", "/api/v1/evolution/proposals/generate", {"siteId": SITE_A, "maxProposals": 1}, owner_a, base)
        p4 = gen4["created"][0] if gen4.get("created") else None
        check("prepare pending proposal before suspension", st in (200, 201) and p4 is not None, f"{st} {gen4}")
        psql(f"UPDATE tenants SET status='suspended' WHERE id='{TENANT_A}'")
        calls_before = len(MOCK["calls"])
        st1, r1 = http("POST", "/api/v1/evolution/sweep", {"siteId": SITE_A, "limit": 1, "autoPropose": False}, owner_a, base)
        st2, r2 = http("POST", f"/api/v1/evolution/conversations/{CONV_AGENT_A}/extract", {}, owner_a, base)
        st3, r3 = http("POST", "/api/v1/evolution/proposals/generate", {"siteId": SITE_A}, owner_a, base)
        st4, r4 = http("POST", f"/api/v1/evolution/proposals/{p4['id']}/ab-test", {"message": "你好"}, owner_a, base)
        calls_after = len(MOCK["calls"])
        check("billing gate blocks all AI evolution endpoints with 403 SUBSCRIPTION_REQUIRED",
              all(x == 403 and isinstance(b, dict) and b.get("code") == "SUBSCRIPTION_REQUIRED" for x, b in [(st1, r1), (st2, r2), (st3, r3), (st4, r4)]),
              f"{st1} {r1} | {st2} {r2} | {st3} {r3} | {st4} {r4}")
        check("blocked calls made zero model calls", calls_after == calls_before, f"{calls_before} -> {calls_after}")
        st, sum_susp = http("GET", f"/api/v1/evolution/summary?siteId={SITE_A}", None, owner_a, base)
        check("non-AI summary works while suspended", st == 200, st)
        st, app_susp = http("POST", f"/api/v1/evolution/proposals/{p4['id']}/apply", {}, owner_a, base)
        st2r, rb_susp = http("POST", f"/api/v1/evolution/proposals/{p4['id']}/rollback", {}, owner_a, base)
        check("non-AI apply/rollback work while suspended", st in (200, 201) and app_susp.get("item", {}).get("status") == "applied" and st2r in (200, 201) and rb_susp.get("item", {}).get("status") == "rolled_back", f"{st} {st2r}")
        psql(f"UPDATE tenants SET status='active' WHERE id='{TENANT_A}'")

        print("=== 6. audit logs ===")
        actions = set(psql(f"SELECT DISTINCT action FROM audit_logs WHERE tenant_id='{TENANT_A}'").splitlines())
        need = {"evolution.sweep", "evolution.conversation.extract", "evolution.proposals.generate", "evolution.proposal.apply", "evolution.proposal.reject", "evolution.proposal.rollback"}
        check("all key evolution actions audited", need.issubset(actions), f"missing={need - actions}")

        print("=== 7. worker watchtower loop ===")
        psql(f"""INSERT INTO conversations (id, tenant_id, site_id, visitor_id, status, updated_at, lead_captured, visitor_turn_count, lead_card_shown_count, high_intent_hit)
            VALUES ('{CONV_WORKER_A}', '{TENANT_A}', '{SITE_A}', '{V_WORKER_A}', 'resolved', NOW() - INTERVAL '15 minutes', TRUE, 2, 1, FALSE);
            INSERT INTO messages (conversation_id, sender_type, content, lead_card_shown, created_at) VALUES
              ('{CONV_WORKER_A}', 'visitor', 'worker 自动巡检问题 企业版报价', FALSE, NOW() - INTERVAL '30 minutes'),
              ('{CONV_WORKER_A}', 'ai', '留下电话给您发送方案。', TRUE, NOW() - INTERVAL '29 minutes'),
              ('{CONV_WORKER_A}', 'visitor', '13800138009', FALSE, NOW() - INTERVAL '28 minutes');
            INSERT INTO leads (id, tenant_id, site_id, conversation_id, visitor_id, phone, status, capture_channel, intent_level, lead_score, intent_summary)
              VALUES ('{LEAD_WORKER_A}', '{TENANT_A}', '{SITE_A}', '{CONV_WORKER_A}', '{V_WORKER_A}', '13800138009', 'new', 'inline_card', 'A', 80, 'worker 巡检线索');""")
        wenv = dict(env)
        wenv["EVOLUTION_WATCHTOWER_ENABLED"] = "true"
        wenv["EVOLUTION_SWEEP_INITIAL_DELAY_SEC"] = "1"
        wenv["EVOLUTION_SWEEP_INTERVAL_SEC"] = "2"
        wlog = open(f"/tmp/smart-evo-worker-{port}.log", "w")
        worker = subprocess.Popen([RUST_BIN, "--mode", "worker"], cwd=ROOT, env=wenv, stdout=wlog, stderr=subprocess.STDOUT)
        analyzed = False
        for _ in range(40):
            time.sleep(0.5)
            if psql(f"SELECT evolution_analyzed_at IS NOT NULL FROM conversations WHERE id='{CONV_WORKER_A}'") == "t":
                analyzed = True
                break
        worker.terminate()
        try:
            worker.wait(timeout=5)
        except Exception:
            worker.kill()
        wlog.close()
        check("worker watchtower sweeps new converted conversation", analyzed, "worker did not analyze conv")
        worker_ins = psql(f"SELECT COUNT(*) FROM lead_conversation_insights WHERE conversation_id='{CONV_WORKER_A}'")
        check("worker created worker-conversation insight", worker_ins == "1", worker_ins)

    finally:
        try:
            proc.terminate()
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        log.close()

    if failures:
        print(f"\nFAILED ({len(failures)}): {failures}")
        sys.exit(1)
    print("\nALL EVOLUTION CHECKS PASSED")


if __name__ == "__main__":
    run()
