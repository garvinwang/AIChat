#!/usr/bin/env python3
"""E2E + Node parity test for task 2.8 (/chat/:siteKey standalone chat page SSR).

Covers:
- full HTML parity with ChatPageController.renderStandalonePage (default docs site, query passthrough)
- boot payload (window.__OMNIDESK_CHAT_BOOT__) fields: apiBase, chatMode, quickPrompts, sidebarFaqs,
  chatPageConfig defaults/normalized, context (sanitize/slice/entryChannel)
- one-time handoff ticket consumption: fromUrl/fromTitle/visitorUid/prefill/entryChannel, handoffUser
  (incl. hmacVerified + handoff authToken HMAC), handoffConversation syncToken/messages
- disabled (404) / paused (503) unavailable pages parity
- platform_path forcePrimaryDomain redirect 302 with full query preservation
- rich config (fullscreen/layout/logo/quickPrompts/slides) parity
- custom chat domain via /_portal (chat host -> standalone page, robots, favicon, fallback redirect)
- unknown site 404 parity
"""
import hashlib
import hmac as py_hmac
import json
import os
import re
import subprocess
import time
import urllib.parse
import http.client

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_chat_rust"
NODE_DB = "omnidesk_chat_node"
REDIS_RUST = "13"
REDIS_NODE = "14"
PORT = 3108

DOCS_SITE = "22222222-2222-4222-8222-222222222203"
SHOP_SITE = "22222222-2222-4222-8222-222222222204"
CORP_SITE = "22222222-2222-4222-8222-222222222201"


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


def psql(sql, db):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db, "-At", "-F", "\t", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode != 0:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def exec_both(sql):
    psql(sql, RUST_DB)
    psql(sql, NODE_DB)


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
    env["RELEASES_DIR"] = "/tmp/nonexistent-releases-for-parity"
    env["STORAGE_DIR"] = "/tmp/omnidesk-p0-storage"
    env["SEED_DEMO_DATA"] = "false"
    env["AI_ENGINE_URL"] = "http://127.0.0.1:9"
    return env


def run_node(payload):
    p = subprocess.run(
        ["npx", "tsx", "--tsconfig", "apps/api/tsconfig.json", "rust/scripts/parity_chat_page.ts"],
        cwd=ROOT, env=env_for("node"), input=json.dumps(payload), capture_output=True, text=True, timeout=180,
    )
    for line in reversed(p.stdout.strip().splitlines()):
        if line.strip().startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"node probe failed: {p.stdout}\n{p.stderr}")


def http_req(method, path, headers=None, payload=None):
    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
    body = json.dumps(payload).encode() if payload is not None else None
    h = dict(headers or {})
    if payload is not None:
        h["Content-Type"] = "application/json"
    conn.request(method, path, body=body, headers=h)
    resp = conn.getresponse()
    text = resp.read().decode("utf-8")
    hdrs = {k.lower(): v for k, v in resp.getheaders()}
    conn.close()
    return resp.status, hdrs, text


def extract_boot(html):
    m = re.search(r"window\.__OMNIDESK_CHAT_BOOT__ = (.*?);\n    </script>", html, re.S)
    assert m, "boot payload not found"
    return json.loads(m.group(1))


def diff_text(name, rust_text, node_text):
    if rust_text == node_text:
        print(f"  OK   {name} ({len(rust_text)} chars)")
        return True
    print(f"  DIFF {name}: rust {len(rust_text)} vs node {len(node_text)} chars")
    for i in range(min(len(rust_text), len(node_text))):
        if rust_text[i] != node_text[i]:
            print("   rust:", repr(rust_text[max(0, i - 80):i + 160]))
            print("   node:", repr(node_text[max(0, i - 80):i + 160]))
            break
    else:
        print("   rust tail:", repr(rust_text[len(node_text):len(node_text) + 200]))
        print("   node tail:", repr(node_text[len(rust_text):len(rust_text) + 200]))
    return False


def norm_html_for_ts(html):
    # handoff authToken has an exp timestamp; normalize for parity if present
    return re.sub(r'"authToken":"\d+\.[a-f0-9]+"', '"authToken":"<token>"', html)


def main():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                        "-c", f"DROP DATABASE IF EXISTS {db};", "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
                       check=True, capture_output=True)
        psql(
            "INSERT INTO site_chat_domains (tenant_id, site_id, domain, is_primary, protocol, verification_status) VALUES "
            f"('11111111-1111-4111-8111-111111111111', '{DOCS_SITE}', 'help-chat.docs.test', true, 'https', 'verified')",
            db,
        )
    for idx in (REDIS_RUST, REDIS_NODE):
        pw = VALS.get("REDIS_PASSWORD", "")
        subprocess.run(["docker", "exec", "-e", f"REDISCLI_AUTH={pw}", "omnidesk-redis",
                        "redis-cli", "-n", idx, "FLUSHDB"], check=True, capture_output=True)

    env = env_for("rust")
    env["API_PORT"] = str(PORT)
    proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(60):
            try:
                st, _, _ = http_req("GET", "/api/health")
                if st == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("server not ready")

        ok = True
        H = {"Host": "127.0.0.1:8788"}

        # ---- T1 default docs chat page parity ----
        print("=== T1 default standalone page parity ===")
        st, hdrs, html = http_req("GET", "/chat/sk_live_docs_7e1d", H)
        assert st == 200, (st, html[:300])
        assert hdrs.get("content-type") == "text/html; charset=utf-8"
        assert hdrs.get("cache-control") == "no-cache, no-store, must-revalidate"
        assert hdrs.get("x-robots-tag") == "noindex, nofollow"
        node = run_node({"siteKey": "sk_live_docs_7e1d", "mode": "platform_path", "query": {},
                         "request": {"host": "127.0.0.1:8788"}})
        ok &= diff_text("docs /chat page", html, node["body"])
        boot = extract_boot(html)
        assert boot["apiBase"] == "http://127.0.0.1:8788/api/v1"
        assert boot["siteKey"] == "sk_live_docs_7e1d" and boot["chatMode"] == "hybrid"
        assert boot["quickPrompts"] == ["HMAC 验签如何计算？", "错误码 429 限流说明", "React 接入 SPA 路由监听"], boot["quickPrompts"]
        assert boot["chatPageConfig"]["poweredByText"] == "客服提供智能咨询支持"
        assert boot["chatPageConfig"]["layoutMode"] == "centered_card"
        assert boot["context"]["entryChannel"] == "standalone_direct"
        assert boot["context"]["hadTicket"] is False
        assert boot["handoffConversation"] is None and boot["handoffUser"] is None
        assert len(boot["sidebarFaqs"]) == 1 and boot["sidebarFaqs"][0]["slug"] == "nextjs-spa-route-context-tracking"
        assert boot["sidebarFaqs"][0]["url"] == "http://127.0.0.1:8788/faq/site/sk_live_docs_7e1d/p/nextjs-spa-route-context-tracking", boot["sidebarFaqs"]
        print("  OK boot payload defaults + sidebarFaqs")

        # ---- T2 query passthrough parity ----
        print("=== T2 query passthrough parity ===")
        qs = urllib.parse.urlencode({"from": "https://example.com/a?b=1&c=2", "title": "标题", "vid": "vu_123456",
                                     "entry": "widget_redirect", "q": "预填问题"})
        st, _, html = http_req("GET", f"/chat/sk_live_docs_7e1d?{qs}", H)
        assert st == 200
        node = run_node({"siteKey": "sk_live_docs_7e1d", "mode": "platform_path",
                         "query": {"from": "https://example.com/a?b=1&c=2", "title": "标题", "vid": "vu_123456",
                                   "entry": "widget_redirect", "q": "预填问题"},
                         "request": {"host": "127.0.0.1:8788"}})
        ok &= diff_text("query passthrough", html, node["body"])
        boot = extract_boot(html)
        c = boot["context"]
        assert c["fromUrl"] == "https://example.com/a?b=1&c=2" and c["fromTitle"] == "标题"
        assert c["visitorUid"] == "vu_123456" and c["prefill"] == "预填问题" and c["entryChannel"] == "widget_redirect"
        # sanitize javascript: URL + slice title/visitorUid
        long_title = "长" * 130
        qs2 = urllib.parse.urlencode({"from": "javascript:alert(1)", "title": long_title, "vid": "v" * 130, "q": "x" * 320})
        st, _, html = http_req("GET", f"/chat/sk_live_docs_7e1d?{qs2}", H)
        node = run_node({"siteKey": "sk_live_docs_7e1d", "mode": "platform_path",
                         "query": {"from": "javascript:alert(1)", "title": long_title, "vid": "v" * 130, "q": "x" * 320},
                         "request": {"host": "127.0.0.1:8788"}})
        ok &= diff_text("sanitize/slice", html, node["body"])
        boot = extract_boot(html)
        assert boot["context"]["fromUrl"] == "" and len(boot["context"]["fromTitle"]) == 120
        assert len(boot["context"]["visitorUid"]) == 120 and len(boot["context"]["prefill"]) == 300
        print("  OK sanitize javascript URL + slice lengths")

        # ---- T3 handoff ticket consumption ----
        print("=== T3 handoff ticket consumption ===")
        OH = {"Host": "docs.liekan.ai", "Origin": "https://docs.liekan.ai", "X-Forwarded-For": "10.0.3.1"}
        st, _, body = http_req("POST", "/api/v1/widget/handoff-ticket", OH, {
            "siteKey": "sk_live_docs_7e1d",
            "visitorUid": "vu_chat_ticket1",
            "fromUrl": "https://docs.liekan.ai/sdk/quickstart",
            "fromTitle": "SDK 快速接入",
            "prefill": "你好，请介绍接入方式",
            "entryChannel": "widget_popout",
            "externalUserId": "user-1",
            "visitorName": "张三",
        })
        res = json.loads(body)
        assert st == 200 and res.get("ok"), res
        ticket = res["ticket"]
        st, _, html = http_req("GET", f"/chat/sk_live_docs_7e1d?ticket={ticket}", H)
        assert st == 200
        boot = extract_boot(html)
        c = boot["context"]
        assert boot["context"]["hadTicket"] is True
        assert c["fromUrl"] == "https://docs.liekan.ai/sdk/quickstart"
        assert c["fromTitle"] == "SDK 快速接入"
        assert c["visitorUid"] == "vu_chat_ticket1"
        assert c["prefill"] == "你好，请介绍接入方式"
        assert c["entryChannel"] == "widget_popout"
        assert boot["handoffUser"] == {"externalUserId": "user-1", "name": "张三", "hmacVerified": False}, boot["handoffUser"]
        # second consumption rejected -> falls back to empty context
        st, _, html2 = http_req("GET", f"/chat/sk_live_docs_7e1d?ticket={ticket}", H)
        boot2 = extract_boot(html2)
        assert boot2["context"]["hadTicket"] is True
        assert boot2["context"]["entryChannel"] == "standalone_direct"
        assert boot2["context"]["visitorUid"] == "" and boot2["context"]["fromUrl"] == ""
        assert boot2["handoffUser"] is None
        print("  OK ticket fields + one-time consumption")

        # hmacVerified ticket -> handoffUser.authToken
        ts = int(time.time())
        secret = psql("SELECT hmac_secret_enc FROM sites WHERE site_key='sk_live_docs_7e1d'", RUST_DB)
        sig = py_hmac.new(secret.encode(), f"user-hmac:{ts}".encode(), hashlib.sha256).hexdigest()
        st, _, body = http_req("POST", "/api/v1/widget/handoff-ticket", {**OH, "X-Forwarded-For": "10.0.3.2"}, {
            "siteKey": "sk_live_docs_7e1d", "visitorUid": "vu_chat_ticket2",
            "externalUserId": "user-hmac", "hmac": sig, "timestamp": ts, "visitorEmail": "u@example.com",
        })
        res = json.loads(body)
        assert st == 200, res
        st, _, html = http_req("GET", f"/chat/sk_live_docs_7e1d?ticket={res['ticket']}", H)
        boot = extract_boot(html)
        hu = boot["handoffUser"]
        assert hu["hmacVerified"] is True and hu["email"] == "u@example.com" and hu["externalUserId"] == "user-hmac"
        auth = hu["authToken"]
        exp, sig2 = auth.split(".")
        expected = py_hmac.new(VALS["JWT_SECRET"].encode(), f"hauth:sk_live_docs_7e1d:user-hmac:{exp}".encode(),
                               hashlib.sha256).hexdigest()
        assert sig2 == expected, (sig2, expected)
        assert abs(int(exp) - (int(time.time()) + 7200)) < 30
        print("  OK hmacVerified handoffUser + authToken HMAC verified")

        # ticket with conversationId -> handoffConversation
        st, _, sse = http_req("POST", "/api/v1/widget/chat/stream", {
            "Host": "docs.liekan.ai", "Origin": "https://docs.liekan.ai", "X-Forwarded-For": "10.0.3.3",
        }, {"siteKey": "sk_live_docs_7e1d", "message": "我要转人工", "visitorUid": "vu_chat_conv"})
        blocks = [b for b in sse.split("\n\n") if b.strip()]
        def ev_data(b):
            ev, data = None, []
            for line in b.splitlines():
                if line.startswith("event:"): ev = line[6:].strip()
                elif line.startswith("data:"): data.append(line[5:].strip())
            return ev, json.loads("\n".join(data))
        meta = ev_data(blocks[0])[1]
        conv_id = meta["conversationId"]
        st, _, body = http_req("POST", "/api/v1/widget/handoff-ticket", {**OH, "X-Forwarded-For": "10.0.3.4"}, {
            "siteKey": "sk_live_docs_7e1d", "visitorUid": "vu_chat_conv", "conversationId": conv_id,
            "fromUrl": "https://docs.liekan.ai/chat",
        })
        res = json.loads(body)
        st, _, html = http_req("GET", f"/chat/sk_live_docs_7e1d?ticket={res['ticket']}", H)
        boot = extract_boot(html)
        hc = boot["handoffConversation"]
        assert hc is not None and hc["conversationId"] == conv_id
        assert hc["status"] == "handoff_pending" and hc["leadCaptured"] is False and hc["assigneeAgentName"] is None
        expected_sync = py_hmac.new(VALS["JWT_SECRET"].encode(),
                                    f"sync:sk_live_docs_7e1d:{conv_id}:vu_chat_conv".encode(), hashlib.sha256).hexdigest()
        assert hc["syncToken"] == expected_sync
        senders = [m["sender"] for m in hc["messages"]]
        assert senders == ["visitor", "ai"], senders
        assert all("internal_note" not in m for m in hc["messages"])
        print("  OK handoffConversation (status/syncToken/messages, internal notes filtered)")

        # ---- T4 disabled / T5 paused parity ----
        print("=== T4/T5 disabled & paused parity ===")
        exec_both(f"UPDATE sites SET chat_page_config_json='{{\"enabled\": false}}'::jsonb WHERE id='{CORP_SITE}'")
        st, hdrs, html = http_req("GET", "/chat/sk_live_corp_9f2a", H)
        assert st == 404 and hdrs.get("content-type") == "text/html; charset=utf-8"
        node = run_node({"siteKey": "sk_live_corp_9f2a", "mode": "platform_path", "query": {},
                         "request": {"host": "127.0.0.1:8788"}})
        ok &= diff_text("disabled page", html, node["body"])
        assert "独立对话页尚未开启" in html
        exec_both(f"UPDATE sites SET status='paused' WHERE id='{SHOP_SITE}'")
        st, _, html = http_req("GET", "/chat/sk_live_shop_2b5f", H)
        assert st == 503 and "在线客服当前暂休" in html
        node = run_node({"siteKey": "sk_live_shop_2b5f", "mode": "platform_path", "query": {},
                         "request": {"host": "127.0.0.1:8788"}})
        ok &= diff_text("paused page", html, node["body"])

        # ---- T6 platform_path forcePrimaryDomain redirect ----
        print("=== T6 platform_path redirect ===")
        exec_both(f"UPDATE sites SET chat_page_config_json='{{\"forcePrimaryDomain\": true}}'::jsonb WHERE id='{CORP_SITE}'")
        exec_both("INSERT INTO site_chat_domains (tenant_id, site_id, domain, is_primary, protocol, verification_status) VALUES "
                  f"('11111111-1111-4111-8111-111111111111', '{CORP_SITE}', 'chat.corp.test', true, 'https', 'verified')")
        q = {"from": "a", "vid": "v1234", "q": "hi", "ticket": "tk"}
        st, hdrs, _ = http_req("GET", "/chat/sk_live_corp_9f2a?" + urllib.parse.urlencode(q), H)
        assert st == 302, (st, hdrs)
        assert hdrs.get("location") == "https://chat.corp.test/?from=a&vid=v1234&q=hi&ticket=tk", hdrs.get("location")
        node = run_node({"siteKey": "sk_live_corp_9f2a", "mode": "platform_path", "query": q,
                         "request": {"host": "127.0.0.1:8788"}})
        assert node["redirectTo"] == hdrs.get("location") and node["statusCode"] == 302, node
        print("  OK 302 redirect preserves query params:", hdrs.get("location"))

        # ---- T7 rich config + fullscreen parity ----
        print("=== T7 rich config / fullscreen parity ===")
        rich = {
            "enabled": True, "launchMode": "responsive_hybrid", "openTarget": "popup_window",
            "mobileLaunchMode": "new_tab", "showPopoutButtonInWidget": False, "domainMode": "platform",
            "customUrl": "javascript:bad", "allowPlatformPathAccess": True, "forcePrimaryDomain": False,
            "layoutMode": "fullscreen", "pageTitle": "企业官网 - 专属客服", "headerTitle": "企业官网顾问",
            "headerColor": "#123456",
            "logoUrl": "/api/v1/public/site-assets/11111111-1111-1111-1111-111111111111/22222222-2222-4222-8222-222222222222.png",
            "hotlinePhone": "400-123-4567", "soundEnabledDefault": False, "showPoweredBy": False,
            "poweredByText": "自定义版权", "showNoticeBanner": False, "noticeText": "公告",
            "showStatusTip": False, "statusTipText": "提示", "openingMessage": "欢迎语",
            "showQuickPromptsBar": False, "quickPrompts": ["问1", "问2", "  ", "问3", "问4", "问5", "问6", "问7"],
            "showInlinePhoneBar": False, "inlinePhonePlaceholder": "手机号", "inlinePhoneButtonText": "呼叫",
            "showSidebar": False,
            "sidebarSlides": [{"id": "s1", "imageUrl": "https://example.com/a.png", "caption": "图1", "linkUrl": "https://example.com"}],
            "companyIntro": "公司简介", "wechatQrUrl": "https://example.com/qr.png", "wechatQrCaption": "扫码",
            "showSidebarHotline": False, "showSidebarFaqs": False,
        }
        exec_both(f"UPDATE sites SET chat_page_config_json='{json.dumps(rich, ensure_ascii=False)}'::jsonb WHERE id='{CORP_SITE}'")
        # make corp use platform path again by removing chat domain & allowPlatformPathAccess true; forcePrimaryDomain false already
        exec_both(f"DELETE FROM site_chat_domains WHERE site_id='{CORP_SITE}' AND domain='chat.corp.test'")
        st, _, html = http_req("GET", "/chat/sk_live_corp_9f2a", H)
        assert st == 200
        node = run_node({"siteKey": "sk_live_corp_9f2a", "mode": "platform_path", "query": {},
                         "request": {"host": "127.0.0.1:8788"}})
        ok &= diff_text("rich config fullscreen", html, node["body"])
        boot = extract_boot(html)
        assert 'class="od-chat-body is-fullscreen"' in html
        cfg = boot["chatPageConfig"]
        assert cfg["launchMode"] == "responsive_hybrid" and cfg["openTarget"] == "popup_window"
        assert cfg["mobileLaunchMode"] == "new_tab" and cfg["headerColor"] == "#123456"
        assert cfg["customUrl"] == "" and cfg["poweredByText"] == "自定义版权"
        assert cfg["quickPrompts"] == ["问1", "问2", "问3", "问4", "问5", "问6"], cfg["quickPrompts"]
        assert cfg["sidebarSlides"] == [{"id": "s1", "imageUrl": "https://example.com/a.png", "caption": "图1", "linkUrl": "https://example.com/"}], cfg["sidebarSlides"]
        assert cfg["logoUrl"].startswith("/api/v1/public/site-assets/")
        assert boot["sidebarFaqs"] == []
        print("  OK rich config normalized + fullscreen class")

        # ---- T8 custom chat domain via _portal ----
        print("=== T8 custom chat domain via _portal ===")
        CH = {"Host": "help-chat.docs.test", "X-Forwarded-Host": "help-chat.docs.test", "X-Forwarded-Proto": "https"}
        q = {"entry": "widget_redirect", "q": "hi"}
        st, hdrs, html = http_req("GET", "/_portal?" + urllib.parse.urlencode(q), CH)
        assert st == 200 and hdrs.get("content-type") == "text/html; charset=utf-8", (st, hdrs)
        node = run_node({"siteKey": "sk_live_docs_7e1d", "mode": "custom_domain", "query": q,
                         "request": {"host": "help-chat.docs.test", "xForwardedHost": "help-chat.docs.test", "xForwardedProto": "https"}})
        ok &= diff_text("custom chat domain page", html, node["body"])
        boot = extract_boot(html)
        assert boot["apiBase"] == "https://help-chat.docs.test/api/v1"
        assert boot["context"]["entryChannel"] == "widget_redirect" and boot["context"]["prefill"] == "hi"
        # robots / favicon / fallback on chat host
        st, hdrs, txt = http_req("GET", "/_portal/robots.txt", CH)
        assert st == 200 and txt == "User-agent: *\nDisallow: /\n" and hdrs.get("content-type") == "text/plain; charset=utf-8"
        st, _, _ = http_req("GET", "/_portal/favicon.ico", CH)
        assert st == 204
        st, hdrs, _ = http_req("GET", "/_portal/unknown-path?a=1", CH)
        assert st == 302 and hdrs.get("location") == "/?a=1", (st, hdrs)
        print("  OK _portal chat host: page / robots disallow / favicon 204 / fallback 302")

        # ---- T9 unknown site 404 parity ----
        print("=== T9 unknown site 404 parity ===")
        st, hdrs, body = http_req("GET", "/chat/sk_nope", H)
        err = json.loads(body)
        node = run_node({"siteKey": "sk_nope", "mode": "platform_path", "query": {}, "request": {"host": "127.0.0.1:8788"}})
        assert st == 404 and err.get("message") == "Site not found"
        assert node["error"]["statusCode"] == 404 and node["error"]["message"] == "Site not found"
        assert hdrs.get("x-robots-tag") == "noindex, nofollow" and node["headers"].get("x-robots-tag") == "noindex, nofollow"
        print("  OK unknown site 404 + X-Robots-Tag parity")

        print("\nPARITY OK:", ok)
        assert ok, "HTML parity mismatch with Node"
        print("CHAT PAGE E2E: ALL PASS")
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
