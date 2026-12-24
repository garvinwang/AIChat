#!/usr/bin/env python3
"""E2E + Node parity test for task 2.7 (FAQ public read + portal SSR).

Covers:
- HTML parity with FaqPortalRenderService for global hub / site path / list / filters / detail
- detail key fields: answerHtml (code block/lists/headings), TOC anchors, JSON-LD (FAQPage + Breadcrumb)
- custom domain (/_portal) home/list/detail/sitemap/robots/llms + unknown host 404 + legacy redirect
- global/site sitemaps
- public JSON /api/v1/public/faqs, feedback counters + custom-domain isolation, allow-tls
"""
import json
import os
import subprocess
import time
import urllib.parse
import http.client

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
RUST_DB = "omnidesk_faq_rust"
NODE_DB = "omnidesk_faq_node"
REDIS_RUST = "10"
REDIS_NODE = "11"
PORT = 3107
BASE = f"127.0.0.1:{PORT}"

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
    return env


def run_node(payload):
    p = subprocess.run(
        ["npx", "tsx", "--tsconfig", "apps/api/tsconfig.json", "rust/scripts/parity_faq_portal.ts"],
        cwd=ROOT, env=env_for("node"), input=json.dumps(payload), capture_output=True, text=True, timeout=180,
    )
    for line in reversed(p.stdout.strip().splitlines()):
        if line.strip().startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"node probe failed: {p.stdout}\n{p.stderr}")


def http_get(path, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
    conn.request("GET", path, headers=headers or {})
    resp = conn.getresponse()
    body = resp.read().decode("utf-8")
    hdrs = {k.lower(): v for k, v in resp.getheaders()}
    conn.close()
    return resp.status, hdrs, body


def http_post(path, payload, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
    body = json.dumps(payload).encode() if payload is not None else b""
    h = {"Content-Type": "application/json", **(headers or {})}
    conn.request("POST", path, body=body, headers=h)
    resp = conn.getresponse()
    text = resp.read().decode("utf-8")
    hdrs = {k.lower(): v for k, v in resp.getheaders()}
    conn.close()
    try:
        data = json.loads(text)
    except Exception:
        data = text
    return resp.status, hdrs, data


def diff_text(name, rust_text, node_text):
    if rust_text == node_text:
        print(f"  OK   {name} ({len(rust_text)} chars)")
        return True
    print(f"  DIFF {name}: rust {len(rust_text)} vs node {len(node_text)} chars")
    # show first difference
    for i in range(min(len(rust_text), len(node_text))):
        if rust_text[i] != node_text[i]:
            print("   rust:", repr(rust_text[max(0, i-80):i+160]))
            print("   node:", repr(node_text[max(0, i-80):i+160]))
            break
    else:
        print("   rust tail:", repr(rust_text[len(node_text):len(node_text)+200]))
        print("   node tail:", repr(node_text[len(rust_text):len(rust_text)+200]))
    return False


def extract_jsonld(html):
    marker = '<script type="application/ld+json">'
    out = []
    idx = 0
    while True:
        i = html.find(marker, idx)
        if i < 0:
            break
        j = html.find("</script>", i)
        out.append(json.loads(html[i + len(marker):j]))
        idx = j
    return out


def main():
    for db in (RUST_DB, NODE_DB):
        subprocess.run(["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
                        "-c", f"DROP DATABASE IF EXISTS {db};", "-c", f"CREATE DATABASE {db} TEMPLATE omnidesk_demo_rust;"],
                       check=True, capture_output=True)
        psql(
            f"INSERT INTO site_faq_domains (tenant_id, site_id, domain, is_primary, protocol, verification_status) VALUES "
            f"('11111111-1111-4111-8111-111111111111', '{DOCS_SITE}', 'help.docs.test', true, 'https', 'verified'),"
            f"('11111111-1111-4111-8111-111111111111', '{SHOP_SITE}', 'help.shop.test', true, 'https', 'verified')",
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
                st, _, _ = http_get("/api/health")
                if st == 200:
                    break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("server not ready")

        ok = True
        GH = {"Host": "127.0.0.1:8788"}

        def req_meta(mode, path="/", qs="", host="127.0.0.1:8788", proto="http"):
            return {"mode": mode, "host": host, "protocol": proto, "requestPath": path, "queryString": qs}

        # ---- T1 home parity (global hub + site path) ----
        print("=== T1 home SSR parity ===")
        st, hdrs, rust_html = http_get("/faq", GH)
        assert st == 200 and hdrs.get("content-type") == "text/html; charset=utf-8" and hdrs.get("cache-control") == "no-cache"
        node = run_node({"action": "home", "reqMeta": req_meta("global_hub", "/faq"), "siteKey": None})
        ok &= diff_text("global /faq", rust_html, node["ok"]["html"])
        # JSON-LD FAQPage present on global home
        ld = extract_jsonld(rust_html)
        assert len(ld) == 1 and ld[0]["@type"] == "FAQPage" and len(ld[0]["mainEntity"]) == 3, ld

        st, _, rust_html = http_get("/faq/site/sk_live_docs_7e1d", GH)
        node = run_node({"action": "home", "reqMeta": req_meta("site_path", "/faq/site/sk_live_docs_7e1d"), "siteKey": "sk_live_docs_7e1d"})
        ok &= diff_text("site /faq/site/docs", rust_html, node["ok"]["html"])
        assert "sk_live_docs_7e1d" in rust_html  # widget embed script site-key

        # ---- T2 list / filters parity ----
        print("=== T2 list / category / tag / search parity ===")
        cases = [
            ("/faq/list", "global_hub", None, "/faq/list", "", {}),
            ("/faq/site/sk_live_corp_9f2a/list?sort=newest", "site_path", "sk_live_corp_9f2a", "/faq/site/sk_live_corp_9f2a/list", "sort=newest",
             {"sort": "newest"}),
            ("/faq/tag/" + urllib.parse.quote("私有化部署"), "global_hub", None, "/faq/tag/" + urllib.parse.quote("私有化部署"), "", {"tag": "私有化部署"}),
            ("/faq/site/sk_live_docs_7e1d/category/" + urllib.parse.quote("技术接入"), "site_path", "sk_live_docs_7e1d",
             "/faq/site/sk_live_docs_7e1d/category/" + urllib.parse.quote("技术接入"), "", {"category": "技术接入"}),
            ("/faq?q=" + urllib.parse.quote("私有化部署"), "global_hub", None, "/faq", "q=" + urllib.parse.quote("私有化部署"), {"q": "私有化部署"}),
            ("/faq/site/sk_live_shop_2b5f/list?q=" + urllib.parse.quote("退款") + "&sort=helpful", "site_path", "sk_live_shop_2b5f",
             "/faq/site/sk_live_shop_2b5f/list", "q=" + urllib.parse.quote("退款") + "&sort=helpful", {"q": "退款", "sort": "helpful"}),
        ]
        for url, mode, site_key, mpath, qs, query in cases:
            st, hdrs, html = http_get(url, GH)
            assert st == 200, (url, st)
            node = run_node({"action": "list", "reqMeta": req_meta(mode, mpath, qs), "siteKey": site_key, "query": query})
            ok &= diff_text(f"list {url}", html, node["ok"]["html"])
            if query.get("q"):
                assert 'content="noindex,follow"' in html, url
            if "q=" in url:
                # search page has BreadcrumbList JSON-LD
                assert any(x.get("@type") == "BreadcrumbList" for x in extract_jsonld(html)), url

        # ---- T3 detail parity + key fields (answerHtml / TOC / JSON-LD) ----
        print("=== T3 detail parity + TOC / JSON-LD / answerHtml ===")
        details = [
            ("/faq/site/sk_live_docs_7e1d/p/nextjs-spa-route-context-tracking", "site_path", "sk_live_docs_7e1d",
             "/faq/site/sk_live_docs_7e1d/p/nextjs-spa-route-context-tracking", "nextjs-spa-route-context-tracking"),
            ("/faq/site/sk_live_shop_2b5f/p/order-logistics-textbook-delivery-guide", "site_path", "sk_live_shop_2b5f",
             "/faq/site/sk_live_shop_2b5f/p/order-logistics-textbook-delivery-guide", "order-logistics-textbook-delivery-guide"),
            ("/faq/p/multi-brand-private-deployment-pricing", "global_hub", None,
             "/faq/p/multi-brand-private-deployment-pricing", "multi-brand-private-deployment-pricing"),
        ]
        docs_html = None
        for url, mode, site_key, mpath, slug in details:
            before_views = psql(f"SELECT page_views FROM faq_documents WHERE slug='{slug}'", RUST_DB)
            st, _, html = http_get(url, GH)
            if slug == "nextjs-spa-route-context-tracking":
                docs_html = html
            assert st == 200, (url, st)
            node = run_node({"action": "detail", "reqMeta": req_meta(mode, mpath), "siteKey": site_key, "slug": slug})
            ok &= diff_text(f"detail {slug}", html, node["ok"]["html"])
            after_views = psql(f"SELECT page_views FROM faq_documents WHERE slug='{slug}'", RUST_DB)
            assert int(after_views) == int(before_views) + 1, (slug, before_views, after_views)
            # key fields
            ld = extract_jsonld(html)
            assert len(ld) == 2 and ld[0]["@type"] == "FAQPage" and ld[1]["@type"] == "BreadcrumbList", (slug, [x["@type"] for x in ld])
            assert ld[1]["itemListElement"][2]["item"].endswith(f"/p/{slug}"), ld
            assert 'rel="canonical"' in html
        # specific TOC/answerHtml assertions for docs FAQ (reuse fetched html; avoid extra view increment)
        assert '<h2 id="sec-1">核心结论</h2>' in docs_html
        assert '<h2 id="sec-2">传递自定义业务上下文</h2>' in docs_html
        assert 'data-toc-id="sec-1"' in docs_html and 'data-toc-id="sec-2"' in docs_html and 'data-toc-id="sec-3"' in docs_html
        assert 'data-lang="javascript"' in docs_html
        assert "&#39;project&#39;" in docs_html
        assert "window.OmniDesk?.setContext" in docs_html
        ld = extract_jsonld(docs_html)
        assert ld[0]["mainEntity"][0]["name"] == "React / Next.js 单页应用接入客服 Widget 后，切换路由时上下文会自动同步吗？"
        assert ld[0]["mainEntity"][0]["acceptedAnswer"]["text"].startswith("支持自动同步。")
        print("  OK   TOC anchors, answerHtml code/lang/escaping, JSON-LD structure verified")

        # cross-site isolation on site path
        st, _, body = http_get("/faq/site/sk_live_shop_2b5f/p/nextjs-spa-route-context-tracking", GH)
        assert st == 404 and "FAQ does not belong to this site" in body, (st, body)

        # ---- T4 custom domain (/_portal) ----
        print("=== T4 custom domain _portal parity ===")
        CH = {"Host": "help.docs.test", "X-Forwarded-Host": "help.docs.test", "X-Forwarded-Proto": "https"}
        st, _, html = http_get("/_portal", CH)
        assert st == 200, st
        node = run_node({"action": "home", "reqMeta": req_meta("custom_domain", "/", "", "help.docs.test", "https"), "siteKey": "sk_live_docs_7e1d"})
        ok &= diff_text("custom domain home", html, node["ok"]["html"])
        assert "https://help.docs.test" in html and 'rel="canonical" href="https://help.docs.test/"' in html

        st, _, html = http_get("/_portal/list", CH)
        node = run_node({"action": "list", "reqMeta": req_meta("custom_domain", "/list", "", "help.docs.test", "https"), "siteKey": "sk_live_docs_7e1d", "query": {}})
        ok &= diff_text("custom domain list", html, node["ok"]["html"])

        st, _, html = http_get("/_portal/p/nextjs-spa-route-context-tracking", CH)
        node = run_node({"action": "detail", "reqMeta": req_meta("custom_domain", "/p/nextjs-spa-route-context-tracking", "", "help.docs.test", "https"), "siteKey": "sk_live_docs_7e1d", "slug": "nextjs-spa-route-context-tracking"})
        ok &= diff_text("custom domain detail", html, node["ok"]["html"])

        st, _, xml = http_get("/_portal/sitemap.xml", CH)
        assert st == 200
        node = run_node({"action": "sitemap", "reqMeta": req_meta("custom_domain", "/sitemap.xml", "", "help.docs.test", "https"), "siteKey": "sk_live_docs_7e1d"})
        ok &= diff_text("custom domain sitemap", xml, node["ok"]["xml"])

        st, _, robots = http_get("/_portal/robots.txt", CH)
        assert st == 200
        node = run_node({"action": "robots", "reqMeta": req_meta("custom_domain", "/robots.txt", "", "help.docs.test", "https"), "siteKey": "sk_live_docs_7e1d"})
        ok &= diff_text("custom domain robots", robots, node["ok"]["text"])

        st, _, llms = http_get("/_portal/llms.txt", CH)
        assert st == 200
        node = run_node({"action": "llms", "reqMeta": req_meta("custom_domain", "/llms.txt", "", "help.docs.test", "https"), "siteKey": "sk_live_docs_7e1d"})
        ok &= diff_text("custom domain llms", llms, node["ok"]["text"])
        assert "# 开发者文档中心 · 帮助中心" in llms

        # legacy redirect + fallback + unknown host
        st, hdrs, _ = http_get("/_portal/faq/p/nextjs-spa-route-context-tracking", CH)
        assert st == 301 and hdrs.get("location") == "/p/nextjs-spa-route-context-tracking", (st, hdrs)
        st, hdrs, body = http_get("/_portal/unknown-page", CH)
        assert st == 404 and "Page not found on FAQ portal" in body, (st, body)
        st, hdrs, body = http_get("/_portal", {"Host": "nope.test", "X-Forwarded-Host": "nope.test"})
        assert st == 404 and "No FAQ site bound to this domain" in body, (st, body)
        print("  OK legacy redirect 301, fallback 404, unknown host 404")

        # ---- T5 global / site sitemaps parity ----
        print("=== T5 sitemap parity ===")
        st, hdrs, xml = http_get("/sitemap-faq.xml", GH)
        assert st == 200 and hdrs.get("content-type", "").startswith("application/xml")
        node = run_node({"action": "sitemap", "reqMeta": req_meta("global_hub", "/sitemap-faq.xml"), "siteKey": None})
        ok &= diff_text("global sitemap", xml, node["ok"]["xml"])
        st, _, xml = http_get("/faq/site/sk_live_docs_7e1d/sitemap.xml", GH)
        node = run_node({"action": "sitemap", "reqMeta": req_meta("site_path", "/faq/site/sk_live_docs_7e1d/sitemap.xml"), "siteKey": "sk_live_docs_7e1d"})
        ok &= diff_text("site sitemap", xml, node["ok"]["xml"])

        # ---- T6 public JSON list + feedback + allow-tls ----
        print("=== T6 public JSON / feedback / allow-tls ===")
        st, _, raw = http_get("/api/v1/public/faqs", GH)
        data = json.loads(raw)
        assert st == 200 and len(data["items"]) == 3, data
        assert [it["slug"] for it in data["items"]] == [
            "order-logistics-textbook-delivery-guide",
            "multi-brand-private-deployment-pricing",
            "nextjs-spa-route-context-tracking",
        ], [it["slug"] for it in data["items"]]
        assert data["items"][0]["url"].startswith("/faq/p/")
        assert data["items"][0]["question"].startswith("严选课程订单")

        st, _, raw = http_get("/api/v1/public/faqs?siteKey=sk_live_docs_7e1d", GH)
        data = json.loads(raw)
        assert st == 200 and len(data["items"]) == 1 and data["items"][0]["url"].startswith("https://help.docs.test/p/"), (st, data)
        st, _, raw = http_get("/api/v1/public/faqs?q=" + urllib.parse.quote("教材"), GH)
        data = json.loads(raw)
        assert st == 200 and [it["slug"] for it in data["items"]] == ["order-logistics-textbook-delivery-guide"], data
        st, _, raw = http_get("/api/v1/public/faqs?siteKey=nope", GH)
        err = json.loads(raw)
        assert st == 404 and err.get("message") == "Site not found"

        # feedback
        st, _, r = http_post("/api/v1/public/faqs/nextjs-spa-route-context-tracking/feedback", {"helpful": True}, GH)
        assert st == 201 and r == {"ok": True, "helpfulYes": 25, "helpfulNo": 1}, r
        st, _, r = http_post("/api/v1/public/faqs/nextjs-spa-route-context-tracking/feedback", {"helpful": False}, GH)
        assert st == 201 and r == {"ok": True, "helpfulYes": 25, "helpfulNo": 2}, r
        row = psql("SELECT helpful_yes||'|'||helpful_no FROM faq_documents WHERE slug='nextjs-spa-route-context-tracking'", RUST_DB)
        assert row == "25|2", row
        st, _, err = http_post("/api/v1/public/faqs/nope/feedback", {"helpful": True}, GH)
        assert st == 404 and err.get("message") == "FAQ not found"
        st, _, err = http_post("/api/v1/public/faqs/nextjs-spa-route-context-tracking/feedback", {"helpful": "yes"}, GH)
        assert st == 400
        # custom domain isolation: docs domain submitting shop FAQ -> 404
        st, _, err = http_post("/api/v1/public/faqs/order-logistics-textbook-delivery-guide/feedback", {"helpful": True},
                               {"Host": "help.docs.test", "X-Forwarded-Host": "help.docs.test"})
        assert st == 404 and err.get("message") == "FAQ not found for this domain", (st, err)
        print("  OK public list / feedback counters / isolation")

        # allow-tls
        st, _, raw = http_get("/api/v1/public/custom-domain/allow-tls?domain=help.docs.test", GH)
        r = json.loads(raw)
        assert st == 200 and r == {"allowed": True, "domain": "help.docs.test"}, r
        st, _, raw = http_get("/api/v1/public/faq-domain/allow-tls?domain=help.docs.test:443", GH)
        r = json.loads(raw)
        assert st == 200 and r["allowed"] is True, r
        st, _, raw = http_get("/api/v1/public/custom-domain/allow-tls?domain=nope.test", GH)
        r = json.loads(raw)
        assert st == 404 and r == {"allowed": False}, r
        print("  OK allow-tls bound/unbound + port strip")

        print("\nPARITY OK:", ok)
        assert ok, "HTML/XML/text parity mismatch with Node"
        print("FAQ PORTAL E2E: ALL PASS")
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
