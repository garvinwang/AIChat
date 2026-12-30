#!/usr/bin/env python3
"""E2E test for task 2.9: Nginx RUST_UPSTREAM gray routing + seamless rollback.

Part A: run the real infra/nginx/default.conf.template inside nginx:1.27-alpine with two mock
        upstreams (api vs rust) and verify which upstream receives each public / admin / custom-domain
        request; then restart with RUST_UPSTREAM pointed at API_UPSTREAM (config-only rollback) and
        verify all public traffic returns to the legacy API.
Part B: verify the Rust /api/v1/public/site-assets endpoint directly.
"""
import http.client
import json
import os
import shutil
import subprocess
import tempfile
import threading
import time
import urllib.parse
import uuid
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "smart-server")
NGINX_PORT = 18080
API_MOCK = 18201
RUST_MOCK = 18202
AI_MOCK = 18203
RUST_PORT = 3109
DB_NAME = "smart_gray_rust"
DOCS_SITE = "22222222-2222-4222-8222-222222222203"
SITE_FIXTURE = tempfile.mkdtemp(prefix="smart-nginx-releases-")
os.makedirs(os.path.join(SITE_FIXTURE, "site", "current"), exist_ok=True)
with open(os.path.join(SITE_FIXTURE, "site", "current", "index.html"), "w", encoding="utf-8") as _f:
    _f.write("<!doctype html><html><body>小海智能客服 官网测试</body></html>")
os.makedirs(os.path.join(SITE_FIXTURE, "console", "current"), exist_ok=True)
with open(os.path.join(SITE_FIXTURE, "console", "current", "index.html"), "w", encoding="utf-8") as _f:
    _f.write("<!doctype html><html><body>console shell</body></html>")


def make_mock(name):
    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def _respond(self):
            length = int(self.headers.get("Content-Length", "0") or "0")
            if length:
                self.rfile.read(length)
            out = json.dumps({
                "upstream": name,
                "method": self.command,
                "path": self.path,
                "host": self.headers.get("Host"),
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)

        do_GET = _respond
        do_POST = _respond
    return H


def start_nginx(rust_upstream, ai_upstream):
    subprocess.run(["docker", "rm", "-f", "smart-nginx-gray-test"], capture_output=True)
    cmd = [
        "docker", "run", "-d", "--name", "smart-nginx-gray-test",
        "-p", f"127.0.0.1:{NGINX_PORT}:80",
        "--add-host", "host.docker.internal:host-gateway",
        "-v", os.path.join(ROOT, "infra/nginx") + ":/etc/nginx/templates:ro",
        "-v", SITE_FIXTURE + ":/data/releases:ro",
        "-e", "CONSOLE_HOST_REGEX=^(localhost|127\\.0\\.0\\.1|\\[::1\\])(:[0-9]+)?$",
        "-e", "OFFICIAL_SITE_HOST_REGEX=^(ics\\.mychat\\.online)(:[0-9]+)?$",
        "-e", f"API_UPSTREAM=host.docker.internal:{API_MOCK}",
        "-e", f"RUST_UPSTREAM={rust_upstream}",
        "-e", f"AI_UPSTREAM={ai_upstream}",
        "nginx:1.27-alpine",
    ]
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.returncode != 0:
        raise RuntimeError(f"nginx start failed: {p.stdout}\n{p.stderr}")
    for _ in range(40):
        try:
            st, _, _ = req("GET", "/healthz", {"Host": "localhost"})
            if st == 200:
                return
        except Exception:
            time.sleep(0.25)
    logs = subprocess.run(["docker", "logs", "smart-nginx-gray-test"], capture_output=True, text=True).stderr
    raise RuntimeError(f"nginx not ready: {logs[-800:]}")


def stop_nginx():
    subprocess.run(["docker", "rm", "-f", "smart-nginx-gray-test"], capture_output=True)


def req(method, path, headers=None, port=NGINX_PORT, body=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
    conn.request(method, path, body=body, headers=headers or {})
    resp = conn.getresponse()
    data = resp.read()
    hdrs = {k.lower(): v for k, v in resp.getheaders()}
    conn.close()
    return resp.status, hdrs, data


def upstream_of(path, host="localhost", method="GET"):
    st, _, data = req(method, path, {"Host": host, "Content-Type": "application/json"}, body=b"{}" if method == "POST" else None)
    if st != 200:
        return st, None, data
    return st, json.loads(data)["upstream"], data


def main():
    mocks = []
    for port, name in ((API_MOCK, "api"), (RUST_MOCK, "rust"), (AI_MOCK, "ai")):
        srv = HTTPServer(("127.0.0.1", port), make_mock(name))
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        mocks.append(srv)

    try:
        # ================= Part A: nginx gray routing =================
        print("=== Part A: nginx RUST_UPSTREAM routing ===")
        start_nginx(f"host.docker.internal:{RUST_MOCK}", f"host.docker.internal:{RUST_MOCK}")

        public_cases = [
            ("GET", "/api/v1/widget/ping"),
            ("POST", "/api/v1/widget/chat/stream"),
            ("POST", "/api/v1/widget/lead"),
            ("POST", "/api/v1/widget/handoff-ticket"),
            ("GET", "/api/v1/public/faqs"),
            ("GET", "/api/v1/public/site-assets/22222222-2222-4222-8222-222222222201/22222222-2222-4222-8222-222222222222.png"),
            ("GET", "/api/v1/public/custom-domain/allow-tls?domain=x.test"),
            ("GET", "/chat/sk_live_docs_7e1d"),
            ("GET", "/faq"),
            ("GET", "/faq/list"),
            ("GET", "/faq/site/sk_live_docs_7e1d/p/nextjs-spa-route-context-tracking"),
            ("GET", "/sitemap-faq.xml"),
            ("GET", "/ws"),
        ]
        for method, path in public_cases:
            st, up, _ = upstream_of(path, "localhost", method)
            assert st == 200 and up == "rust", (method, path, st, up)
            print(f"  rust <- {method} {path}")

        api_cases = [
            ("GET", "/api/health"),
            ("POST", "/api/v1/knowledge/search"),
            ("POST", "/api/v1/system/status"),
            ("GET", "/api/v1/sites"),
            ("GET", "/socket.io/?EIO=4&transport=polling"),
        ]
        for method, path in api_cases:
            st, up, _ = upstream_of(path, "localhost", method)
            assert st == 200 and up == "api", (method, path, st, up)
            print(f"  api <- {method} {path}")
        # AI prefix switched to Rust (with AI_UPSTREAM defaulting to rust upstream)
        st, up, _ = upstream_of("/ai-engine/health", "localhost", "GET")
        assert st == 200 and up == "rust", (st, up)
        print("  rust <- GET /ai-engine/health (AI prefix switched)")
        st, _, _ = req("GET", "/ai-engine/health", {"Host": "help.docs.test"})
        assert st == 404, st

        # custom FAQ domain: @faq_portal -> /_portal -> rust; admin API blocked 404; widget public allowed
        for method, path in [("GET", "/"), ("GET", "/p/nextjs-spa-route-context-tracking"), ("GET", "/faq"),
                             ("GET", "/api/v1/widget/ping"), ("GET", "/api/v1/public/faqs")]:
            st, up, _ = upstream_of(path, "help.docs.test", method)
            assert st == 200 and up == "rust", (path, st, up)
        st, _, data = req("GET", "/api/health", {"Host": "help.docs.test"})
        assert st == 404, st
        st, _, data = req("GET", "/api/v1/sites", {"Host": "help.docs.test"})
        assert st == 404, st
        st, _, data = req("GET", "/ws", {"Host": "help.docs.test"})
        assert st == 404, st
        print("  custom domain @faq_portal -> rust; admin /api and /ws blocked 404")

        # official SaaS site host: static site only; console assets/API blocked; unknown host unchanged
        st, _, data = req("GET", "/", {"Host": "ics.mychat.online"})
        assert st == 200 and "小海智能客服".encode() in data, (st, data[:80])
        st, _, _ = req("GET", "/api/v1/dashboard/overview", {"Host": "ics.mychat.online"})
        assert st == 404, st
        st, _, _ = req("GET", "/assets/index.js", {"Host": "ics.mychat.online"})
        assert st == 404, st
        st, _, data = req("GET", "/", {"Host": "localhost:8788"})
        assert st == 200 and b"console shell" in data, (st, data[:80])
        st, _, data = req("GET", "/", {"Host": "unknown.example"})
        assert "小海智能客服".encode() not in data, data[:80]
        print("  official host ics.mychat.online -> static site; admin /api and /assets blocked 404")

        # ---- Rollback: RUST_UPSTREAM := API_UPSTREAM, AI_UPSTREAM := legacy ai-engine ----
        print("=== Part A rollback: RUST_UPSTREAM=API_UPSTREAM, AI_UPSTREAM=legacy AI ===")
        stop_nginx()
        start_nginx(f"host.docker.internal:{API_MOCK}", f"host.docker.internal:{AI_MOCK}")
        for method, path in public_cases:
            st, up, _ = upstream_of(path, "localhost", method if method == "POST" else "GET")
            assert st == 200 and up == "api", (method, path, st, up)
        for method, path in [("GET", "/"), ("GET", "/p/nextjs-spa-route-context-tracking")]:
            st, up, _ = upstream_of(path, "help.docs.test", method)
            assert st == 200 and up == "api", (path, st, up)
        st, up, _ = upstream_of("/ai-engine/health", "localhost", "GET")
        assert st == 200 and up == "ai", (st, up)
        print("  rollback OK: public prefixes -> legacy API and AI prefix -> legacy ai-engine after env change")
        stop_nginx()

        # ================= Part B: Rust site-assets handler =================
        print("=== Part B: Rust /api/v1/public/site-assets ===")
        storage_dir = "/tmp/smart-gray-storage"
        subprocess.run(["rm", "-rf", storage_dir], capture_output=True)
        asset_uuid = str(uuid.uuid4())
        asset_dir = os.path.join(storage_dir, "sites", DOCS_SITE, "brand")
        os.makedirs(asset_dir, exist_ok=True)
        png_bytes = b"\x89PNG\r\n\x1a\n" + b"gray-test-png-bytes"
        with open(os.path.join(asset_dir, f"{asset_uuid}.png"), "wb") as f:
            f.write(png_bytes)
        subprocess.run(["docker", "exec", "smart-postgres", "psql", "-U", "smart", "-d", "postgres",
                        "-c", f"DROP DATABASE IF EXISTS {DB_NAME};", "-c", f"CREATE DATABASE {DB_NAME} TEMPLATE smart_demo_rust;"],
                       check=True, capture_output=True)
        vals = {}
        for line in open(os.path.join(ROOT, ".env")):
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, v = line.split("=", 1)
                vals[k.strip()] = v.strip()
        env = os.environ.copy()
        env["DATABASE_URL"] = vals["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0] + "/" + DB_NAME
        env["REDIS_URL"] = vals["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0] + "/15"
        env["API_PORT"] = str(RUST_PORT)
        env["STORAGE_DIR"] = storage_dir
        env["RELEASES_DIR"] = "/tmp/nonexistent-releases-for-parity"
        env["SEED_DEMO_DATA"] = "false"
        proc = subprocess.Popen([RUST_BIN, "--mode", "serve"], cwd=ROOT, env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            for _ in range(60):
                try:
                    st, _, _ = req("GET", "/api/health", port=RUST_PORT)
                    if st == 200:
                        break
                except Exception:
                    time.sleep(0.25)
            else:
                raise RuntimeError("rust server not ready")
            url = f"/api/v1/public/site-assets/{DOCS_SITE}/{asset_uuid}.png"
            st, hdrs, data = req("GET", url, port=RUST_PORT)
            assert st == 200 and data == png_bytes, (st, data[:40])
            assert hdrs.get("content-type") == "image/png"
            assert hdrs.get("x-content-type-options") == "nosniff"
            assert hdrs.get("cache-control") == "public, max-age=604800, immutable"
            st, hdrs, data = req("GET", f"/api/v1/public/site-assets/not-a-uuid/{asset_uuid}.png", port=RUST_PORT)
            assert st == 404
            st, hdrs, data = req("GET", f"/api/v1/public/site-assets/{DOCS_SITE}/{uuid.uuid4()}.png", port=RUST_PORT)
            assert st == 404
            st, hdrs, data = req("GET", f"/api/v1/public/site-assets/{DOCS_SITE}/{uuid.uuid4()}.svg", port=RUST_PORT)
            assert st == 404
            st, hdrs, data = req("GET", f"/api/v1/public/site-assets/{DOCS_SITE}/..%2F..%2Fetc%2Fpasswd", port=RUST_PORT)
            assert st == 404
            print("  OK site-assets served with headers; invalid/nonexistent/svg/traversal -> 404")
        finally:
            proc.terminate()
            try:
                proc.communicate(timeout=5)
            except Exception:
                proc.kill()

        print("\nNGINX GRAY ROUTING + ROLLBACK E2E: ALL PASS")
    finally:
        stop_nginx()
        shutil.rmtree(SITE_FIXTURE, ignore_errors=True)
        for s in mocks:
            s.shutdown()


if __name__ == "__main__":
    main()
