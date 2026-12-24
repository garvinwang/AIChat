#!/usr/bin/env python3
"""Parity harness: runs Node WidgetController.prepareChatSession and the Rust port
on cloned databases with identical inputs, then compares session JSON and DB side effects.

Prerequisites:
  - postgres containers omnidesk-postgres / omnidesk-redis running on host ports
  - two cloned DBs (same seed): omnidesk_parity_node, omnidesk_parity_rust
"""
import copy
import json
import os
import subprocess
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
NODE_DB = "omnidesk_parity_node"
RUST_DB = "omnidesk_parity_rust"


def load_env():
    vals = {}
    with open(os.path.join(ROOT, ".env")) as f:
        for line in f:
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, v = line.split("=", 1)
                vals[k.strip()] = v.strip()
    return vals


def base_env(vals):
    env = os.environ.copy()
    for k in [
        "NODE_ENV", "APP_MASTER_KEY", "JWT_SECRET", "INTERNAL_API_TOKEN",
        "ADMIN_INIT_USERNAME", "ADMIN_INIT_PASSWORD", "ADMIN_INIT_NAME",
        "TENANT_NAME", "PUBLIC_CHAT_URL", "PUBLIC_BASE_URL", "FAQ_CNAME_TARGET",
        "CHAT_CNAME_TARGET",
    ]:
        if k in vals:
            env[k] = vals[k]
    env["AI_ENGINE_URL"] = "http://127.0.0.1:9"
    return env


def env_for(vals, which):
    env = base_env(vals)
    db_url = vals["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388")
    base = db_url.rsplit("/", 1)[0]
    redis = vals["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388")
    redis_base = redis.rsplit("/", 1)[0]
    if which == "node":
        env["DATABASE_URL"] = base + "/" + NODE_DB
        env["REDIS_URL"] = redis_base + "/1"
    else:
        env["DATABASE_URL"] = base + "/" + RUST_DB
        env["REDIS_URL"] = redis_base + "/2"
    return env


def flush_redis(vals, db_index):
    pw = vals.get("REDIS_PASSWORD", "")
    subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={pw}", "omnidesk-redis", "redis-cli", "-n", str(db_index), "FLUSHDB"],
        check=True, capture_output=True, text=True,
    )


def run_node(payload, env):
    p = subprocess.run(
        ["npx", "tsx", "--tsconfig", "apps/api/tsconfig.json", "rust/scripts/parity_prepare_session.ts"],
        cwd=ROOT, env=env, input=json.dumps(payload), capture_output=True, text=True, timeout=120,
    )
    out = p.stdout.strip().splitlines()
    if not out:
        raise SystemExit(f"node produced no output\n{p.stderr}")
    # last JSON line
    for line in reversed(out):
        line = line.strip()
        if line.startswith("{"):
            return json.loads(line)
    raise SystemExit(f"node output not JSON: {p.stdout}\n{p.stderr}")


def run_rust(payload, env):
    p = subprocess.run(
        [RUST_BIN, "--mode", "session-parity"],
        cwd=ROOT, env=env, input=json.dumps(payload), capture_output=True, text=True, timeout=120,
    )
    out = p.stdout.strip().splitlines()
    for line in reversed(out):
        line = line.strip()
        if line.startswith("{"):
            return json.loads(line)
    raise SystemExit(f"rust produced no JSON: {p.stdout}\n{p.stderr}")


def q(db, sql):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db, "-At", "-F", "\t", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise SystemExit(p.stderr)
    return [line for line in p.stdout.splitlines()]


def diff(name, a, b):
    if a == b:
        print(f"  OK   {name}")
        return True
    print(f"  DIFF {name}")
    for i in range(max(len(a), len(b))):
        av = a[i] if i < len(a) else "<missing>"
        bv = b[i] if i < len(b) else "<missing>"
        if av != bv:
            print(f"    line {i} rust: {av[:400]}")
            print(f"    line {i} node: {bv[:400]}")
            break
    return False


SCENARIOS = [
    {
        "name": "A: new visitor, corp site, high-intent message (no contact)",
        "payload": {
            "session": {
                "siteKey": "sk_live_corp_9f2a",
                "message": "你们支持私有化部署吗？我们大概 120 人团队",
                "visitorUid": "vu_parity_a1",
                "currentUrl": "https://www.liekan.ai/pricing",
                "entryChannel": "widget_embedded",
            },
            "request": {
                "origin": "https://www.liekan.ai",
                "host": "www.liekan.ai",
                "xForwardedFor": "10.0.0.11",
                "remoteIp": "10.0.0.11",
            },
        },
        "new_ids": True,
        "visitor_uid": "vu_parity_a1",
    },
    {
        "name": "B: new visitor, saas site, phone detected -> lead upsert",
        "payload": {
            "session": {
                "siteKey": "sk_live_saas_4c8b",
                "message": "你好，我姓沈，手机 13800138000，想了解私有化部署报价",
                "visitorUid": "vu_parity_b1",
                "currentUrl": "https://app.liekan.ai/billing",
                "entryChannel": "widget_embedded",
            },
            "request": {
                "origin": "https://app.liekan.ai",
                "host": "app.liekan.ai",
                "xForwardedFor": "10.0.0.12",
                "remoteIp": "10.0.0.12",
            },
        },
        "new_ids": True,
        "visitor_uid": "vu_parity_b1",
        "has_lead": True,
    },
    {
        "name": "C: existing seeded conversation (conv c4, handoff_pending)",
        "payload": {
            "session": {
                "siteKey": "sk_live_corp_9f2a",
                "message": "补充一下，我们有 6 个品牌官网",
                "conversationId": "44444444-4444-4444-8444-444444444404",
                "visitorUid": "vu_parity_c1",
                "entryChannel": "widget_embedded",
            },
            "request": {
                "origin": "https://www.liekan.ai",
                "host": "www.liekan.ai",
                "xForwardedFor": "10.0.0.13",
                "remoteIp": "10.0.0.13",
            },
        },
        "new_ids": False,
        "fixed_conv": "44444444-4444-4444-8444-444444444404",
    },
    {
        "name": "D: origin not allowed",
        "payload": {
            "session": {"siteKey": "sk_live_corp_9f2a", "message": "你好"},
            "request": {"origin": "https://evil.example.com", "host": "www.liekan.ai", "remoteIp": "10.0.0.14"},
        },
        "expect_error": True,
    },
    {
        "name": "E: unknown site",
        "payload": {
            "session": {"siteKey": "sk_live_nope", "message": "你好"},
            "request": {"origin": "https://www.liekan.ai", "host": "www.liekan.ai", "remoteIp": "10.0.0.15"},
        },
        "expect_error": True,
    },
]


def norm_ok(obj, new_ids):
    obj = copy.deepcopy(obj)
    if new_ids:
        obj["conversationId"] = "<new>"
        obj["visitorId"] = "<new>"
        obj["syncToken"] = "<new>"
    return obj


def main():
    vals = load_env()
    flush_redis(vals, 1)
    flush_redis(vals, 2)
    env_node = env_for(vals, "node")
    env_rust = env_for(vals, "rust")
    all_ok = True

    for sc in SCENARIOS:
        print(f"=== {sc['name']} ===")
        node_out = run_node(sc["payload"], env_node)
        rust_out = run_rust(sc["payload"], env_rust)

        if sc.get("expect_error"):
            ne = node_out.get("error", {})
            re_ = rust_out.get("error", {})
            ok = ne.get("statusCode") == re_.get("statusCode") and ne.get("message") == re_.get("message")
            all_ok = all_ok and ok
            print(f"  {'OK  ' if ok else 'DIFF'} error status/message: node={ne} rust={re_}")
            if not ok:
                continue
        else:
            if "ok" not in node_out or "ok" not in rust_out:
                print(f"  DIFF unexpected output: node={node_out} rust={rust_out}")
                all_ok = False
                continue
            n = norm_ok(node_out["ok"], sc.get("new_ids", False))
            r = norm_ok(rust_out["ok"], sc.get("new_ids", False))
            for key in sorted(set(list(n.keys()) + list(r.keys()))):
                all_ok &= diff(key, [json.dumps(r.get(key), ensure_ascii=False, sort_keys=True)],
                               [json.dumps(n.get(key), ensure_ascii=False, sort_keys=True)])

        uid = sc.get("visitor_uid")
        if uid:
            conv_filter = f"c.id = '{sc['fixed_conv']}'" if sc.get("fixed_conv") else f"v.visitor_uid = '{uid}'"
            # visitors
            if not sc.get("fixed_conv"):
                # NOTE: background lead cleaning now runs the Rust port of Python lead_cleaner
                # (which also extracts/updates visitor name) while the Node probe runs with
                # ai-engine unreachable and uses its simpler local fallback; compare fields
                # unaffected by the background cleaner.
                sql = f"SELECT site_id::text, coalesce(external_user_id,'<null>'), visit_count, hmac_verified, coalesce(email,'<null>'), attributes_json::text, coalesce(last_page_url,'<null>') FROM visitors WHERE visitor_uid='{uid}'"
                all_ok &= diff("db visitors", q(RUST_DB, sql), q(NODE_DB, sql))
            # conversations
            sql = f"SELECT c.site_id::text, c.status, coalesce(c.assignee_agent_id,'<null>'), coalesce(c.ai_confidence_avg::text,'<null>'), coalesce(c.sentiment,'<null>'), coalesce(c.summary,'<null>'), c.lead_captured, c.entry_channel, c.visitor_turn_count, c.high_intent_hit, c.lead_objection_hit, c.last_visitor_message, c.ai_turn_count, c.lead_card_shown_count FROM conversations c JOIN visitors v ON v.id=c.visitor_id WHERE {conv_filter} ORDER BY c.created_at"
            all_ok &= diff("db conversations", q(RUST_DB, sql), q(NODE_DB, sql))
            # messages
            sql = f"SELECT m.sender_type, m.content, m.citations_json::text, m.tool_calls_json::text, coalesce(m.confidence::text,''), m.internal_note, m.lead_card_shown FROM messages m JOIN conversations c ON c.id=m.conversation_id JOIN visitors v ON v.id=c.visitor_id WHERE {conv_filter} ORDER BY m.created_at, m.id"
            all_ok &= diff("db messages", q(RUST_DB, sql), q(NODE_DB, sql))
            if sc.get("has_lead"):
                sql = f"SELECT l.phone, l.wechat, l.source_url, l.capture_channel, l.entry_channel, l.custom_fields_json::text, l.submit_count, l.status, l.raw_payload_json->'latest'->>'rawText', l.raw_payload_json->'latest'->>'phone', l.raw_payload_json->'latest'->>'channel', jsonb_array_length(l.raw_payload_json->'submissions') FROM leads l JOIN visitors v ON v.id=l.visitor_id WHERE v.visitor_uid='{uid}'"
                all_ok &= diff("db leads", q(RUST_DB, sql), q(NODE_DB, sql))
                sql = f"SELECT a.activity_type, a.actor_label, a.summary FROM lead_activities a JOIN leads l ON l.id=a.lead_id JOIN visitors v ON v.id=l.visitor_id WHERE v.visitor_uid='{uid}' AND a.activity_type IN ('created','merged') ORDER BY a.created_at"
                all_ok &= diff("db lead_activities", q(RUST_DB, sql), q(NODE_DB, sql))

    print("\nPARITY RESULT:", "ALL PASS" if all_ok else "FAILED")
    sys.exit(0 if all_ok else 1)


if __name__ == "__main__":
    main()
