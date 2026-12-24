#!/usr/bin/env python3
"""Task 4.6: Console full-page regression against the Rust backend.

Starts a real Rust API (port 3100, as Vite proxy expects), the unchanged Console app
via Vite dev server, and drives headless Google Chrome over CDP:
- logs in through the real /login form
- visits every Console route (Overview / Analytics / Inbox / Leads / Sites / Sandbox /
  AI Providers / Prompts / AI Ops / Knowledge / FAQs / Keywords / CLI Release / Users)
- asserts page-specific content rendered, no uncaught JS exceptions, no console errors,
  and no failed API/static requests.
"""
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import time
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
RUST_BIN = os.path.join(ROOT, "rust", "target", "debug", "omnidesk-server")
CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
DB = "omnidesk_console_rust"
REDIS_DB = "15"
API_PORT = 3100
VITE_PORT = 5178
CDP_PORT = 9333
STORAGE = "/tmp/omnidesk-console-storage"
RELEASES = "/tmp/omnidesk-console-releases"

VALS = {}
for line in open(os.path.join(ROOT, ".env")):
    line = line.strip()
    if line and not line.startswith("#") and "=" in line:
        k, v = line.split("=", 1)
        VALS[k.strip()] = v.strip()

ADMIN_USER = "admin"
ADMIN_PW = "ConsolePassw0rd!1"

try:
    from websockets.sync.client import connect as ws_connect
except Exception as exc:  # pragma: no cover
    raise SystemExit(f"python websockets required: {exc}")


def psql(sql, db=DB):
    p = subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", db,
         "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(p.stderr)
    return p.stdout.strip()


def redis_flush():
    p = subprocess.run(
        ["docker", "exec", "-e", f"REDISCLI_AUTH={VALS['REDIS_PASSWORD']}", "omnidesk-redis",
         "redis-cli", "-n", REDIS_DB, "FLUSHDB"],
        capture_output=True, text=True,
    )
    if p.returncode:
        raise RuntimeError(p.stderr)


def http_ok(url, timeout=2):
    try:
        with urllib.request.urlopen(url, timeout=timeout) as r:
            return r.status == 200
    except Exception:
        return False


def wait_http(url, timeout=40, desc="http"):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if http_ok(url):
            return
        time.sleep(0.25)
    raise RuntimeError(f"timeout waiting for {desc}: {url}")


class CDP:
    def __init__(self, ws_url):
        self.ws = ws_connect(ws_url, max_size=None, ping_interval=None)
        self.next_id = 0
        self.events = []

    def close(self):
        try:
            self.ws.close()
        except Exception:
            pass

    def _pump_one(self, timeout):
        try:
            raw = self.ws.recv(timeout=timeout)
        except TimeoutError:
            return False
        msg = json.loads(raw)
        self.events.append(msg)
        return True

    def send(self, method, params=None, timeout=40):
        self.next_id += 1
        rid = self.next_id
        self.ws.send(json.dumps({"id": rid, "method": method, "params": params or {}}))
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                raw = self.ws.recv(timeout=max(0.05, deadline - time.time()))
            except TimeoutError:
                break
            msg = json.loads(raw)
            if msg.get("id") == rid:
                if "error" in msg:
                    raise RuntimeError(f"CDP {method} failed: {msg['error']}")
                return msg.get("result", {})
            self.events.append(msg)
        raise TimeoutError(f"CDP {method} timed out")

    def pump(self, seconds=0.0):
        deadline = time.time() + seconds
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                break
            if not self._pump_one(min(0.15, remaining)):
                time.sleep(0.02)

    def eval_js(self, expr, timeout=20):
        res = self.send("Runtime.evaluate", {
            "expression": expr, "returnByValue": True, "awaitPromise": True,
        }, timeout=timeout)
        if "exceptionDetails" in res:
            raise RuntimeError(f"JS eval exception: {res['exceptionDetails']}")
        return res.get("result", {}).get("value")

    def wait_js(self, expr, timeout=20, desc="js condition"):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                last = self.eval_js(expr, timeout=5)
                if last:
                    return last
            except Exception as exc:
                last = exc
            self.pump(0.15)
        raise AssertionError(f"timeout waiting for {desc}; last={last!r}")

    def navigate(self, url, timeout=25):
        self.send("Page.navigate", {"url": url})
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                state = self.eval_js("document.readyState", timeout=3)
                href = self.eval_js("location.href", timeout=3)
                if state == "complete" and href.startswith(url.split("#")[0]):
                    return
            except Exception:
                pass
            self.pump(0.15)
        raise AssertionError(f"navigation timeout: {url}")


def collect_errors(cdp):
    errs = []
    for ev in cdp.events:
        method = ev.get("method")
        params = ev.get("params", {})
        if method == "Runtime.exceptionThrown":
            det = params.get("exceptionDetails", {})
            desc = (det.get("exception") or {}).get("description") or det.get("text")
            errs.append(f"exception: {desc}")
        elif method == "Runtime.consoleAPICalled" and params.get("type") == "error":
            args = params.get("args", [])
            text = " ".join(str(a.get("value") if "value" in a else a.get("description", "")) for a in args)
            errs.append(f"console.error: {text[:400]}")
        elif method == "Log.entryAdded":
            ent = params.get("entry", {})
            if ent.get("level") == "error":
                if "favicon.ico" in (ent.get("text", "") + ent.get("url", "")):
                    continue
                errs.append(f"log.error[{ent.get('source')}]: {ent.get('text')} ({ent.get('url','')})")
        elif method == "Network.responseReceived":
            resp = params.get("response", {})
            status = resp.get("status", 0)
            url = resp.get("url", "")
            if status >= 400 and "favicon.ico" not in url:
                errs.append(f"http {status}: {url}")
        elif method == "Network.loadingFailed":
            et = params.get("errorText", "")
            if et not in ("net::ERR_ABORTED",):
                errs.append(f"loadingFailed: {et} {params.get('requestId')}")
    return errs


def main():
    subprocess.run(
        ["docker", "exec", "omnidesk-postgres", "psql", "-U", "omnidesk", "-d", "postgres",
         "-c", f"DROP DATABASE IF EXISTS {DB};", "-c", f"CREATE DATABASE {DB} TEMPLATE omnidesk_demo_rust;"],
        check=True, capture_output=True,
    )
    redis_flush()
    salt = "00112233445566778899aabbccddeeff"
    dk = hashlib.scrypt(ADMIN_PW.encode(), salt=salt.encode(), n=16384, r=8, p=1,
                        dklen=64, maxmem=64 * 1024 * 1024)
    pw_hash = f"scrypt:{salt}:{dk.hex()}"
    psql(f"UPDATE admin_users SET password_hash='{pw_hash}', status='active' WHERE username='{ADMIN_USER}'")
    shutil.rmtree(STORAGE, ignore_errors=True)
    shutil.rmtree(RELEASES, ignore_errors=True)
    os.makedirs(STORAGE, exist_ok=True)
    os.makedirs(os.path.join(RELEASES, "system"), exist_ok=True)
    user_data = tempfile.mkdtemp(prefix="omnidesk-chrome-")

    env = os.environ.copy()
    env.update(VALS)
    db_base = VALS["DATABASE_URL"].replace("@postgres:5432", "@127.0.0.1:54388").rsplit("/", 1)[0]
    rb = VALS["REDIS_URL"].replace("@redis:6379", "@127.0.0.1:6388").rsplit("/", 1)[0]
    env["DATABASE_URL"] = db_base + "/" + DB
    env["REDIS_URL"] = rb + "/" + REDIS_DB
    env["API_HOST"] = "127.0.0.1"
    env["API_PORT"] = str(API_PORT)
    env["STORAGE_DIR"] = STORAGE
    env["RELEASES_DIR"] = RELEASES
    env["PUBLIC_API_URL"] = "https://api.example.test"
    env["PUBLIC_WEB_URL"] = "https://console.example.test"
    env["SWAGGER_ENABLED"] = "false"
    env["SEED_DEMO_DATA"] = "false"
    env["ALLOW_PRIVATE_AI_ENDPOINTS"] = "true"
    env["JOB_QUEUE_CONSUMER_ENABLED"] = "true"
    env.pop("AUTH_DEV_BYPASS", None)

    procs = []
    logs = []

    def start(name, args, cwd=ROOT, extra_env=None):
        log = open(f"/tmp/omnidesk-console-{name}.log", "w")
        logs.append(log)
        e = dict(env)
        if extra_env:
            e.update(extra_env)
        p = subprocess.Popen(args, cwd=cwd, env=e, stdout=log, stderr=subprocess.STDOUT)
        procs.append(p)
        return p

    try:
        start("api", [RUST_BIN, "--mode", "serve"])
        wait_http(f"http://127.0.0.1:{API_PORT}/api/health", desc="rust api")
        start("worker", [RUST_BIN, "--mode", "worker"])
        vite = start("vite", ["npm", "run", "dev", "-w", "apps/console"])
        wait_http(f"http://127.0.0.1:{VITE_PORT}/", timeout=60, desc="vite console")

        chrome = start("chrome", [
            CHROME, "--headless=new", "--disable-gpu", "--no-sandbox",
            "--disable-dev-shm-usage", "--disable-background-networking",
            "--no-first-run", "--no-default-browser-check",
            f"--remote-debugging-port={CDP_PORT}",
            f"--user-data-dir={user_data}",
            "--window-size=1440,1000", "about:blank",
        ], extra_env={})
        wait_http(f"http://127.0.0.1:{CDP_PORT}/json/version", timeout=30, desc="chrome cdp")
        targets = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{CDP_PORT}/json/list").read())
        page = next(t for t in targets if t.get("type") == "page")
        cdp = CDP(page["webSocketDebuggerUrl"])
        cdp.send("Page.enable")
        cdp.send("Runtime.enable")
        cdp.send("Log.enable")
        cdp.send("Network.enable")
        cdp.send("Network.setCacheDisabled", {"cacheDisabled": True})
        cdp.send("Emulation.setDeviceMetricsOverride", {
            "width": 1440, "height": 1000, "deviceScaleFactor": 1, "mobile": False,
        })

        base = f"http://127.0.0.1:{VITE_PORT}"
        print("=== T1 Console login form against Rust auth ===")
        cdp.events.clear()
        cdp.navigate(f"{base}/login")
        cdp.wait_js("!!document.querySelector('input[type=text]') && !!document.querySelector('input[type=password]')",
                    desc="login form inputs")
        cdp.eval_js("""(() => {
          const setVal = (el, v) => {
            const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
            setter.call(el, v);
            el.dispatchEvent(new Event('input', { bubbles: true }));
          };
          const u = document.querySelector('input[type=text]');
          const p = document.querySelector('input[type=password]');
          setVal(u, %s); setVal(p, %s);
          document.querySelector('button[type=submit]').click();
          return true;
        })()""" % (json.dumps(ADMIN_USER), json.dumps(ADMIN_PW)))
        cdp.wait_js("location.pathname === '/' && !!localStorage.getItem('omnidesk_admin_token')", timeout=20,
                    desc="login redirect")
        cdp.wait_js("document.body && document.body.innerText.includes('运营总览')", timeout=20,
                    desc="overview after login")
        cdp.pump(1.0)
        errs = collect_errors(cdp)
        assert not errs, "\n".join(errs)
        print("  OK login form + token storage + post-login overview")

        routes = [
            ("/", ["运营总览", "接入站点运行台账"]),
            ("/analytics", ["质检分析", "知识缺口榜单"]),
            ("/inbox", ["会话协同", "实时上下文 & Copilot"]),
            ("/leads", ["线索管理", "线索池总量"]),
            ("/sites", ["站点接入", "站点配置"]),
            ("/sandbox", ["嵌入沙盒"]),
            ("/ai-providers", ["AI API 供应商", "8 大场景路由"]),
            ("/prompts", ["提示词模板库"]),
            ("/ai", ["AOP 业务流程", "安全护栏阈值", "MCP / REST 连接器"]),
            ("/knowledge", ["知识库台账"]),
            ("/faqs", ["FAQ 文档总数"]),
            ("/keywords", ["业务关键词台账"]),
            ("/cli", ["页面发版与回滚", "CLI 设备"]),
            ("/users", ["系统用户总数", "用户账号", "登录与操作日志"]),
        ]
        print("=== T2 Console all pages render with real Rust API data ===")
        for path, expected in routes:
            cdp.events.clear()
            cdp.navigate(f"{base}{path}")
            for text in expected:
                cdp.wait_js(f"document.body && document.body.innerText.includes({json.dumps(text)})",
                            timeout=25, desc=f"{path} contains {text}")
            cdp.pump(1.2)
            errs = collect_errors(cdp)
            # Ignore a benign missing favicon if any; all real API errors remain fatal.
            errs = [e for e in errs if "favicon.ico" not in e]
            if errs:
                raise AssertionError(f"{path} errors:\n" + "\n".join(errs[:20]))
            body_len = cdp.eval_js("document.body.innerText.length")
            assert body_len and body_len > 200, (path, body_len)
            print(f"  OK {path} ({body_len} chars)")

        # T3 verify route-level interactions: search/filter and site scope still go to Rust
        print("=== T3 Console interactions (site scope + search + realtime WS) ===")
        cdp.events.clear()
        cdp.navigate(f"{base}/inbox")
        cdp.wait_js("document.body && document.body.innerText.includes('会话协同')", timeout=20, desc="inbox")
        # select a conversation row and ensure detail loads from Rust API
        clicked = cdp.eval_js("""(() => {
          const rows = [...document.querySelectorAll('button, [role=button], div')].filter(
            el => el.className && typeof el.className === 'string' &&
                  el.className.includes('conversation') && el.innerText && el.innerText.length > 8);
          if (rows[0]) { rows[0].click(); return true; }
          const textEl = [...document.querySelectorAll('div')].find(
            el => (el.innerText || '').includes('AI 会话摘要与自动质检'));
          return !!textEl;
        })()""")
        cdp.wait_js("document.body && (document.body.innerText.includes('AI 会话摘要与自动质检') || document.body.innerText.includes('暂'))",
                    timeout=15, desc="inbox detail panel")
        cdp.pump(1.0)
        errs = [e for e in collect_errors(cdp) if "favicon.ico" not in e]
        assert not errs, "\n".join(errs)
        # WebSocket endpoint must be reachable (native /ws via Vite proxy): evaluate direct handshake in page
        ws_ok = cdp.eval_js("""new Promise((resolve) => {
          const tok = localStorage.getItem('omnidesk_admin_token');
          const ws = new WebSocket(`ws://127.0.0.1:${location.port}/ws?token=${tok}`);
          const timer = setTimeout(() => { try { ws.close(); } catch(e) {} resolve(false); }, 5000);
          ws.onopen = () => { clearTimeout(timer); ws.close(); resolve(true); };
          ws.onerror = () => { clearTimeout(timer); resolve(false); };
        })""")
        assert ws_ok is True, "console realtime /ws handshake failed"
        print("  OK inbox detail + native /ws handshake via proxy")

        def click_tab(label):
            ok = cdp.eval_js("""((label) => {
              const btn = [...document.querySelectorAll('button')].find(
                (b) => (b.innerText || '').includes(label));
              if (!btn) return false;
              btn.click();
              return true;
            })(%s)""" % json.dumps(label))
            assert ok, f"button not found: {label}"

        cdp.events.clear()
        print("=== T4 Console secondary tabs against Rust API ===")
        # AI providers: routes + usage tabs
        cdp.navigate(f"{base}/ai-providers")
        cdp.wait_js("document.body.innerText.includes('AI API 供应商')", desc="ai-providers")
        click_tab("8 大场景路由")
        cdp.wait_js("document.body.innerText.includes('场景化模型路由')", desc="ai routes tab")
        click_tab("Token 与调用日志")
        cdp.wait_js("document.body.innerText.includes('总调用次数')", desc="ai usage tab")
        cdp.pump(0.6)
        # AI ops: guardrails + connectors tabs
        cdp.navigate(f"{base}/ai")
        cdp.wait_js("document.body.innerText.includes('AOP 业务流程')", desc="ai ops")
        click_tab("安全护栏阈值")
        cdp.wait_js("document.body.innerText.includes('Supervisor 安全护栏与转人工阈值')", desc="guardrails tab")
        click_tab("MCP / REST 连接器")
        cdp.wait_js("document.body.innerText.includes('注册连接器')", desc="connectors tab")
        cdp.pump(0.6)
        # Knowledge: candidate + hybrid search tabs
        cdp.navigate(f"{base}/knowledge")
        cdp.wait_js("document.body.innerText.includes('知识库台账')", desc="knowledge")
        click_tab("问答候选挖掘")
        cdp.wait_js("document.body.innerText.includes('问答候选挖掘池')", desc="knowledge candidates tab")
        click_tab("Hybrid 检索测试")
        cdp.wait_js("document.body.innerText.includes('Hybrid Search 检索测试台')", desc="knowledge search tab")
        cdp.pump(0.6)
        # FAQ tabs: reviews + decision audit
        cdp.navigate(f"{base}/faqs")
        cdp.wait_js("document.body.innerText.includes('FAQ 文档总数')", desc="faqs")
        click_tab("待审核更新队列")
        cdp.wait_js("[...document.querySelectorAll('.seg-tab.on')].some(b => b.innerText.includes('待审核更新队列'))",
                    desc="faq reviews tab active")
        click_tab("AI 查重与决策日志")
        cdp.wait_js("document.body.innerText.includes('AI 查重与新增/完善决策审计日志')", desc="faq jobs tab")
        cdp.pump(0.6)
        # CLI release tabs: devices + releases + audit
        cdp.navigate(f"{base}/cli")
        cdp.wait_js("document.body.innerText.includes('Skill 下载与连接引导')", desc="cli release")
        click_tab("CLI 设备授权")
        cdp.wait_js("document.body.innerText.includes('已授权绑定 CLI 设备台账')", desc="cli devices tab")
        click_tab("页面发版与回滚")
        cdp.wait_js("document.body.innerText.includes('页面发版与回滚') && document.body.innerText.includes('发布')",
                    desc="cli releases tab")
        click_tab("操作审计日志")
        cdp.wait_js("[...document.querySelectorAll('h2')].some(h => h.innerText.includes('操作审计日志'))",
                    desc="cli audit tab")
        cdp.pump(0.8)
        # Users: logs tab
        cdp.navigate(f"{base}/users")
        cdp.wait_js("document.body.innerText.includes('用户账号')", desc="users")
        click_tab("登录与操作日志")
        cdp.wait_js("document.body.innerText.includes('用户登录与操作日志')", desc="users logs tab")
        cdp.pump(0.8)
        errs = [e for e in collect_errors(cdp) if "favicon.ico" not in e]
        assert not errs, "secondary tabs errors:\n" + "\n".join(errs[:20])
        print("  OK secondary tabs (AI routes/usage, guardrails/connectors, knowledge FAQ/search, FAQ reviews/jobs, CLI devices/releases/audit, users logs)")

        # Logout via UI button (if present) or storage clear; verify login redirect for unauth call
        cdp.events.clear()
        cdp.send("Network.clearBrowserCookies")
        cdp.eval_js("localStorage.removeItem('omnidesk_admin_token'); location.href='/leads'; true")
        cdp.wait_js("location.pathname === '/login'", timeout=15, desc="401 redirect to login")
        print("  OK unauthenticated API access redirects to /login")

        cdp.close()
        print("CONSOLE FULL-PAGE REGRESSION: ALL PASS")
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except Exception:
                    p.kill()
        for log in logs:
            try:
                log.close()
            except Exception:
                pass
        shutil.rmtree(user_data, ignore_errors=True)


if __name__ == "__main__":
    main()
