#!/usr/bin/env python3
"""E2E test for task 2.5: POST /api/v1/widget/lead + AI /v1/leads/clean + local fallback.

Covers:
- T1 phone lead (inline_card): response == Node submitLead parity, DB row + background AI clean
  via mock /v1/leads/clean, lead_activities created + ai_cleaned, visitor attrs.
- T2 lead with conversationId (quick_button, custom summary, email lowercase): confirm message
  inserted as normal `ai` message (visible via sync endpoint), conversation lead_captured/sentiment.
- T3 AI unreachable + wechat-only (standalone_bar): local fallback clean (api-local-fallback).
- T4 validation errors: no phone/wechat 400; bad captureChannel 400; origin denied 403.
"""
import json
import os
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_lead_rust"
NODE_DB = "omnidesk_lead_node"
REDIS_RUST = "7"
REDIS_NODE = "8"
PORT = 3103
MOCK_PORT = 8124
BASE = f"http://127.0.0.1:{PORT}"

clean_requests = []
llm_calls = []


class MockAi(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, obj):
        out = json.dumps(obj, ensure_ascii=False).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        body = json.loads(raw or b"{}")
        if self.path == "/v1/leads/clean":
            clean_requests.append(body)
            existing = body.get("existingLead") or {}
            result = {
                "phone": existing.get("phone", ""),
                "wechat": existing.get("wechat", ""),
                "name": "沈先生",
                "company": "测试公司",
                "email": existing.get("email", ""),
                "city": "上海",
                "budget": "",
                "intentSummary": "客户咨询私有化部署报价",
                "intentLevel": "A",
                "leadScore": 82,
                "tags": ["高意向", "私有化部署"],
                "customFields": {"industry": "制造"},
                "cleanStatus": "cleaned",
                "confidence": 0.9,
                "cleanNotes": "AI 清洗：高意向企业客户",
                "cleanMode": "ai:chat-model",
            }
            self._json(result)
        elif self.path == "/v1/chat/completions":
            llm_calls.append(body)
            if body.get("stream"):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.end_headers()
                payload = json.dumps({"choices": [{"delta": {"content": "好的"}}]}, ensure_ascii=False)
                self.wfile.write(f"data: {payload}\n\ndata: [DONE]\n\n".encode())
                self.wfile.flush()
                self.close_connection = True
                return
            clean_json = {
                "name": "沈先生",
                "company": "测试公司",
                "city": "上海",
                "intentSummary": "客户咨询私有化部署报价",
                "intentLevel": "A",
                "leadScore": 82,
                "tags": ["高意向", "私有化部署"],
                "customFields": {"industry": "制造"},
                "cleanStatus": "cleaned",
                "confidence": 0.9,
                "cleanNotes": "AI 清洗：高意向企业客户",
            }
            self._json({
                "choices": [{"message": {"content": json.dumps(clean_json, ensure_ascii=False)}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 20},
            })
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
              "ADMIN_INIT_PASSWORD", "ADMIN_INIT_NAME", "TENANT_NAME", "PUBLIC_CHAT_URL", "CHAT_CNAME_TARGET",
              "FAQ_CNAME_TARGET"]:
        if k in VALS:
            env[k] = VALS[k]
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    redis_base = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + (NODE_DB if which == "node" else RUST_DB)
    env["REDIS_URL"] = redis_base + "/" + (REDIS_NODE if which == "node" else REDIS_RUST)
    env["AI_ENGINE_URL"] = f"http://127.0.0.1:{MOCK_PORT}"
    env["STORAGE_DIR"] = "/tmp/omnidesk-p0-storage"
    env["SEED_DEMO_DATA"] = "false"
    return env


def run_node_submit(body, request):
    payload = {"body": body, "request": request}
    p = subprocess.run(
        ["npx", "tsx", "--tsconfig", "apps/api/tsconfig.json", "rust/scripts/parity_submit_lead.ts"],
        cwd=ROOT, env=env_for("node"), input=json.dumps(payload), capture_output=True, text=True, timeout=120,
    )
    for line in reversed(p.stdout.strip().splitlines()):
        if line.strip().startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"node probe failed: {p.stdout}\n{p.stderr}")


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


def wait_for(db, sql, expected, timeout=4.0):
    end = time.time() + timeout
    last = None
    while time.time() < end:
        last = psql(sql, db)
        if last == expected:
            return last
        time.sleep(0.15)
    return last


def norm_resp(resp):
    r = json.loads(json.dumps(resp))
    if "lead" in r:
        r["lead"]["id"] = "<id>"
    return r


def main():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                        "-c", f"DROP DATABASE IF EXISTS {db};", "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
                       check=True, capture_output=True)
    for idx in (REDIS_RUST, REDIS_NODE):
        subprocess.run(["docker", "exec", "-e", f"REDISCLI_AUTH={REDIS_PW}", "omnidesk-redis",
                        "redis-cli", "-n", idx, "FLUSHDB"], check=True, capture_output=True)

    psql(f"DELETE FROM ai_providers WHERE tenant_id='11111111-1111-4111-8111-111111111111'", RUST_DB)
    models = json.dumps([{"id": "chat-model", "capabilities": ["chat"]}]).replace("'", "''")
    psql(
        "INSERT INTO ai_providers (id, tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked, "
        "models_json, extra_headers_enc, timeout_ms, max_retries, enabled, health_status) VALUES ("
        f"'ffffffff-ffff-4fff-8fff-000000000002', '11111111-1111-4111-8111-111111111111', 'MockLLM', 'openai_compatible', "
        f"'http://127.0.0.1:{MOCK_PORT}/v1', '', 'masked', '{models}'::jsonb, NULL, 8000, 0, true, 'healthy')",
        RUST_DB,
    )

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

        H = lambda xff="10.0.1.1": {"Origin": "https://www.liekan.ai", "Host": "www.liekan.ai", "X-Forwarded-For": xff}

        # ---- T1 phone lead (inline_card default) with Node parity ----
        print("=== T1 phone lead (inline_card) Rust vs Node parity ===")
        body = {
            "siteKey": "sk_live_corp_9f2a",
            "visitorUid": "vu_lead_1",
            "phone": "138 0013 8000",
            "name": "沈先生",
            "company": "测试公司",
            "customFields": {"industry": "制造", "note": "   "},
        }
        st, r = http_json("POST", "/api/v1/widget/lead", body, H())
        print("  rust:", st, r)
        assert st == 201 and r["ok"] is True
        assert len(r["lead"]["id"]) == 36
        assert r["lead"]["phone"] == "138****8000" and r["lead"]["wechat"] == ""
        assert r["lead"]["name"] == "沈先生" and r["lead"]["submitCount"] == 1
        assert r["maskedPhone"] == "138****8000"
        assert r["confirmText"] == "已收到您的联系方式（138****8000）！我已第一时间同步给资深专属方案顾问，预计 **10 分钟内专属专家回电**，为您提供 **免费 1 对 1 专属诊断与方案评估**。", r["confirmText"]

        node_req = {"origin": "https://www.liekan.ai", "host": "www.liekan.ai", "xForwardedFor": "10.0.1.2"}
        node_out = run_node_submit(body, node_req)
        assert "ok" in node_out, node_out
        assert json.dumps(norm_resp(r), sort_keys=True, ensure_ascii=False) == \
               json.dumps(norm_resp(node_out["ok"]), sort_keys=True, ensure_ascii=False), (r, node_out)
        print("  OK response parity with Node")

        # wait background AI clean
        cleaned = wait_for(RUST_DB,
                           "SELECT clean_status||'|'||intent_level||'|'||lead_score||'|'||tags_json::text||'|'||custom_fields_json::text||'|'||coalesce(ai_confidence::text,'')||'|'||clean_mode||'|'||clean_notes FROM leads l JOIN visitors v ON v.id=l.visitor_id WHERE v.visitor_uid='vu_lead_1'",
                           "cleaned|A|82|[\"高意向\", \"私有化部署\"]|{\"industry\": \"制造\"}|0.900|ai:chat-model|AI 清洗：高意向企业客户")
        print("  db cleaned:", cleaned)
        assert cleaned == 'cleaned|A|82|["高意向", "私有化部署"]|{"industry": "制造"}|0.900|ai:chat-model|AI 清洗：高意向企业客户'
        node_cleaned = wait_for(NODE_DB,
                                "SELECT clean_status||'|'||intent_level||'|'||lead_score||'|'||tags_json::text||'|'||custom_fields_json::text||'|'||coalesce(ai_confidence::text,'')||'|'||clean_mode||'|'||clean_notes FROM leads l JOIN visitors v ON v.id=l.visitor_id WHERE v.visitor_uid='vu_lead_1'",
                                cleaned)
        assert node_cleaned == cleaned, node_cleaned
        print("  OK AI clean parity with Node (invoked /v1/leads/clean %d times)" % len(clean_requests))
        assert len(clean_requests) >= 1 and len(llm_calls) >= 1  # Node probe hits /v1/leads/clean; Rust calls local AI gateway
        last_req = clean_requests[0]
        assert last_req["tenantId"] == "11111111-1111-4111-8111-111111111111"
        assert last_req["siteName"] == "企业官网" and last_req["messages"] == []
        assert last_req["rawForm"]["phone"] == "13800138000"
        assert last_req["existingLead"]["company"] == "测试公司"

        # lead rows parity (core columns)
        lead_cols = ("l.phone, l.wechat, l.name, l.company, l.email, l.city, l.budget, l.source_url, "
                     "l.capture_channel, l.entry_channel, l.intent_summary, l.intent_level, l.lead_score, "
                     "l.tags_json::text, l.custom_fields_json::text, l.clean_status, l.clean_notes, l.clean_mode, "
                     "l.status, l.submit_count")
        q = f"SELECT {lead_cols} FROM leads l JOIN visitors v ON v.id=l.visitor_id WHERE v.visitor_uid='vu_lead_1'"
        lead_rust = psql(q, RUST_DB)
        lead_node = psql(q, NODE_DB)
        assert lead_rust == lead_node, (lead_rust, lead_node)
        act_sql = "SELECT a.activity_type||'|'||a.actor_label||'|'||a.summary FROM lead_activities a JOIN leads l ON l.id=a.lead_id JOIN visitors v ON v.id=l.visitor_id WHERE v.visitor_uid='vu_lead_1' ORDER BY a.created_at"
        assert psql(act_sql, RUST_DB) == psql(act_sql, NODE_DB)
        vis_sql = "SELECT visit_count, hmac_verified, name, email, attributes_json::text, coalesce(last_page_url,'') FROM visitors WHERE visitor_uid='vu_lead_1'"
        assert psql(vis_sql, RUST_DB) == psql(vis_sql, NODE_DB), (psql(vis_sql, RUST_DB), psql(vis_sql, NODE_DB))
        print("  OK DB parity (leads, activities, visitors)")
        print("  activities:", psql(act_sql, RUST_DB).splitlines())
        assert "ai_cleaned|AI 自动清洗|AI 结构化清洗完成（A 类 / 82 分）：AI 清洗：高意向企业客户" in psql(act_sql, RUST_DB)

        # ---- T2 lead with conversationId -> confirm message + conversation update ----
        print("=== T2 lead with conversationId (quick_button + email lowercase) ===")
        # create a conversation via chat/stream fallback (AI mock does not implement chat/stream -> 404 -> fallback)
        req = urllib.request.Request(BASE + "/api/v1/widget/chat/stream",
                                     data=json.dumps({"siteKey": "sk_live_corp_9f2a", "message": "想了解报价",
                                                      "visitorUid": "vu_lead_conv"}).encode(),
                                     headers={"Content-Type": "application/json", **H("10.0.1.3")}, method="POST")
        resp = urllib.request.urlopen(req, timeout=30)
        raw = resp.read().decode()
        blocks = [b for b in raw.split("\n\n") if b.strip()]
        def parse_block(b):
            ev, data = None, []
            for line in b.splitlines():
                if line.startswith("event:"): ev = line[6:].strip()
                elif line.startswith("data:"): data.append(line[5:].strip())
            return ev, json.loads("\n".join(data))
        meta = parse_block(blocks[0])[1]
        conv_id = meta["conversationId"]
        sync_token = meta["syncToken"]

        lead_body = {
            "siteKey": "sk_live_corp_9f2a",
            "conversationId": conv_id,
            "phone": "13900139000",
            "email": "  TEST@Example.com ",
            "captureChannel": "quick_button",
            "intentSummary": "自定义摘要",
        }
        st, r2 = http_json("POST", "/api/v1/widget/lead", lead_body, H("10.0.1.4"))
        assert st == 201, r2
        assert r2["lead"]["phone"] == "139****9000"
        assert r2["confirmText"].startswith("已收到您的联系方式（139****9000）！")
        # DB checks on message + conversation
        msgs = psql(f"SELECT sender_type||'|'||content||'|'||tool_calls_json::text||'|'||confidence::text||'|'||internal_note||'|'||citations_json::text FROM messages WHERE conversation_id='{conv_id}' ORDER BY created_at", RUST_DB)
        print("  conversation messages:", msgs.splitlines())
        assert "ai|" + r2["confirmText"] in msgs
        assert "lead_card_submit" in msgs and "channel='quick_button', contact='139****9000'" in msgs
        assert msgs.splitlines()[-1].endswith("|0.980|false|[]"), msgs.splitlines()[-1]
        conv_row = psql(f"SELECT c.lead_captured||'|'||c.sentiment||'|'||l.capture_channel||'|'||l.entry_channel||'|'||l.intent_summary||'|'||l.email FROM conversations c JOIN leads l ON l.conversation_id=c.id WHERE c.id='{conv_id}'", RUST_DB)
        print("  conversation+lead:", conv_row)
        assert conv_row == "true|高意向|quick_button|widget_embedded|客户咨询私有化部署报价|test@example.com", conv_row  # intent_summary refreshed by background AI clean
        # message visible via sync endpoint (no internal_note leak)
        qs = urllib.parse.urlencode({"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_lead_conv", "syncToken": sync_token})
        st, sync = http_json("GET", f"/api/v1/widget/conversations/{conv_id}/messages?{qs}", None, H("10.0.1.5"))
        assert st == 200, sync
        ai_msgs = [m for m in sync["messages"] if m["senderType"] == "ai"]
        assert any(r2["confirmText"] in m["content"] for m in ai_msgs), ai_msgs
        # internal_note rows are never returned: the ai_cleaned activity/notes live outside messages;
        # messages endpoint returns no internalNote field and filters internal_note=TRUE rows.
        assert all("cleanNotes" not in m for m in sync["messages"])
        print("  OK confirm message + conversation update + visible via sync; internal notes not exposed")

        # dedup merge: second submit same phone -> same lead submit_count=2
        st, r3 = http_json("POST", "/api/v1/widget/lead", {
            "siteKey": "sk_live_corp_9f2a", "phone": "13900139000", "visitorUid": "vu_lead_1",
            "company": "新公司",
        }, H("10.0.1.6"))
        assert st == 201 and r3["lead"]["submitCount"] == 2, r3
        assert r3["lead"]["id"] == r2["lead"]["id"], "dedup by phone should merge into same lead"
        print("  OK duplicate phone merges (submit_count=2)")

        # ---- T3 AI unreachable + wechat only (standalone_bar) -> local fallback clean ----
        print("=== T3 AI unreachable + wechat-only standalone_bar -> local fallback ===")
        mock.shutdown()
        mock.server_close()
        st, r4 = http_json("POST", "/api/v1/widget/lead", {
            "siteKey": "sk_live_corp_9f2a",
            "visitorUid": "vu_lead_3",
            "wechat": "wx_test_001",
            "captureChannel": "standalone_bar",
        }, H("10.0.1.7"))
        assert st == 201, r4
        assert r4["lead"]["phone"] == "wx_test_001" and r4["maskedPhone"] == "wx_test_001"
        assert r4["lead"]["wechat"] == "wx_test_001"
        assert "（wx_test_001）" in r4["confirmText"] and "免费 1 对 1 专属诊断与方案评估" in r4["confirmText"], r4["confirmText"]
        expected_fb = 'cleaned|B|61|["潜在线索"]|deterministic-rules|已提取规范微信号|通过独立对话页极速留电栏提交联系方式'
        fb = wait_for(RUST_DB,
                      "SELECT clean_status||'|'||intent_level||'|'||lead_score||'|'||tags_json::text||'|'||clean_mode||'|'||clean_notes||'|'||intent_summary FROM leads l JOIN visitors v ON v.id=l.visitor_id WHERE v.visitor_uid='vu_lead_3'",
                      expected_fb, timeout=8.0)
        print("  db fallback clean:", fb)
        assert fb == expected_fb, fb

        # ---- T4 validation errors ----
        print("=== T4 validation errors ===")
        st, er = http_json("POST", "/api/v1/widget/lead", {"siteKey": "sk_live_corp_9f2a", "visitorUid": "vu_lead_4"}, H("10.0.1.8"))
        assert st == 400 and er.get("message") == "请输入正确的 11 位中国大陆手机号或微信号", (st, er)
        st, er = http_json("POST", "/api/v1/widget/lead", {"siteKey": "sk_live_corp_9f2a", "phone": "13800138000", "captureChannel": "nope"}, H("10.0.1.9"))
        assert st == 400, (st, er)
        st, er = http_json("POST", "/api/v1/widget/lead", {"siteKey": "sk_live_corp_9f2a", "phone": "13800138000"},
                           {**H("10.0.1.10"), "Origin": "https://evil.example.com"})
        assert st == 403 and er.get("code") == "ORIGIN_NOT_ALLOWED", (st, er)
        print("  OK invalid input / origin errors")

        print("\nWIDGET LEAD E2E: ALL PASS")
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
