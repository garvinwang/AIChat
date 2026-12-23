import http.client
import http.server
import socket
import sys
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from serve import make_server


class _UpstreamHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args):
        pass

    def do_GET(self):
        self.server.requests.append((self.path, dict(self.headers)))
        if self.path.startswith("/api/v1/widget/chat/stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b"data: first\n\n")
            self.wfile.flush()
            self.server.stream_started.set()
            self.server.release.wait(5)
            self.wfile.write(b"data: second\n\n")
            self.wfile.flush()
            return
        body = b'{"ok":true}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def _start_upstream():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _UpstreamHandler)
    srv.requests = []
    srv.stream_started = threading.Event()
    srv.release = threading.Event()
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def _start_site(gateway=None, directory=None):
    srv = make_server("127.0.0.1", 0, gateway, directory=directory)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def _stop(srv):
    srv.shutdown()
    srv.server_close()


class ServeTests(unittest.TestCase):
    def test_static_index_served(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "index.html").write_text("<title>BMW</title>", encoding="utf-8")
            site = _start_site(directory=tmp)
            try:
                host, port = site.server_address[:2]
                conn = http.client.HTTPConnection(host, port, timeout=5)
                conn.request("GET", "/")
                resp = conn.getresponse()
                body = resp.read()
                conn.close()
                self.assertEqual(resp.status, 200)
                self.assertIn(b"<title>BMW</title>", body)
            finally:
                _stop(site)

    def test_proxy_passes_path_query_and_origin(self):
        upstream = _start_upstream()
        site = _start_site(gateway=f"http://127.0.0.1:{upstream.server_address[1]}")
        try:
            host, port = site.server_address[:2]
            conn = http.client.HTTPConnection(host, port, timeout=5)
            conn.request(
                "GET",
                "/api/v1/widget/bootstrap?siteKey=sk_bmw_baoyue_sh_01",
                headers={"Origin": "http://127.0.0.1:9123"},
            )
            resp = conn.getresponse()
            body = resp.read()
            conn.close()
            self.assertEqual(resp.status, 200)
            self.assertEqual(body, b'{"ok":true}')
            self.assertEqual(len(upstream.requests), 1)
            path, headers = upstream.requests[0]
            self.assertEqual(path, "/api/v1/widget/bootstrap?siteKey=sk_bmw_baoyue_sh_01")
            origin = headers.get("Origin") or headers.get("origin")
            self.assertEqual(origin, "http://127.0.0.1:9123")
        finally:
            _stop(site)
            _stop(upstream)

    def test_sse_streams_before_upstream_finishes(self):
        upstream = _start_upstream()
        site = _start_site(gateway=f"http://127.0.0.1:{upstream.server_address[1]}")
        sock = None
        try:
            sock = socket.create_connection(("127.0.0.1", site.server_address[1]), timeout=3)
            sock.sendall(
                b"GET /api/v1/widget/chat/stream HTTP/1.0\r\n"
                b"Host: 127.0.0.1\r\n\r\n"
            )
            buf = b""
            while b"data: first" not in buf:
                chunk = sock.recv(4096)
                if not chunk:
                    break
                buf += chunk
            self.assertIn(b"data: first", buf)
            upstream.release.set()
            while True:
                chunk = sock.recv(4096)
                if not chunk:
                    break
                buf += chunk
            self.assertIn(b"data: second", buf)
        finally:
            upstream.release.set()
            if sock is not None:
                sock.close()
            _stop(site)
            _stop(upstream)

    def test_missing_gateway_returns_502_hint(self):
        site = _start_site(gateway=None)
        try:
            host, port = site.server_address[:2]
            conn = http.client.HTTPConnection(host, port, timeout=5)
            conn.request("GET", "/widget/omnidesk.js")
            resp = conn.getresponse()
            body = resp.read()
            conn.close()
            self.assertEqual(resp.status, 502)
            self.assertIn(b"--gateway", body)
        finally:
            _stop(site)

    def test_malformed_gateway_returns_502_hint(self):
        site = _start_site(gateway="http://127.0.0.1:abc")
        try:
            host, port = site.server_address[:2]
            conn = http.client.HTTPConnection(host, port, timeout=5)
            conn.request("GET", "/api/v1/widget/bootstrap")
            resp = conn.getresponse()
            body = resp.read()
            conn.close()
            self.assertEqual(resp.status, 502)
            self.assertIn(b"--gateway", body)
        finally:
            _stop(site)

    def test_unreachable_gateway_returns_502(self):
        site = _start_site(gateway="http://127.0.0.1:1")
        try:
            host, port = site.server_address[:2]
            conn = http.client.HTTPConnection(host, port, timeout=5)
            conn.request("GET", "/api/v1/widget/bootstrap")
            resp = conn.getresponse()
            resp.read()
            conn.close()
            self.assertEqual(resp.status, 502)
        finally:
            _stop(site)


if __name__ == "__main__":
    unittest.main()
