#!/usr/bin/env python3
"""BMW 4S simulated official site dev server (Python stdlib only).

Usage:
    python3 prototype/bmw-4s/serve.py --port <port> --gateway http://<gateway-host>:<gateway-port>

Serves prototype/bmw-4s/ on the specified port and reverse-proxies /widget/*
and /api/* to the AIChat gateway so the real omnidesk.js widget can be tested
on any port (same-origin, SSE streaming preserved).
"""
from __future__ import annotations

import argparse
import functools
import http.client
import http.server
import os
import sys
import urllib.parse

SITE_DIR = os.path.dirname(os.path.abspath(__file__))

HOP_BY_HOP = {
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
}

PROXY_PREFIXES = ("/widget/", "/api/")


class SiteRequestHandler(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def __init__(self, *args, directory=None, gateway=None, **kwargs):
        self.gateway = gateway
        super().__init__(*args, directory=directory, **kwargs)

    def log_message(self, fmt, *args):
        sys.stderr.write("[bmw-4s] %s - %s\n" % (self.address_string(), fmt % args))

    def list_directory(self, path):
        self.send_error(404, "Directory listing is disabled")
        return None

    # ---- dispatch ----
    def _is_proxy_path(self):
        return self.path.startswith(PROXY_PREFIXES)

    def _handle(self, method):
        if self._is_proxy_path():
            self._proxy(method)
            return
        handler = getattr(super(), "do_" + method, None)
        if handler is None:
            self.send_error(501, "Unsupported method")
            return
        handler()

    def do_GET(self):
        self._handle("GET")

    def do_HEAD(self):
        self._handle("HEAD")

    def do_POST(self):
        self._handle("POST")

    def do_PUT(self):
        self._handle("PUT")

    def do_DELETE(self):
        self._handle("DELETE")

    def do_PATCH(self):
        self._handle("PATCH")

    def do_OPTIONS(self):
        self._handle("OPTIONS")

    # ---- proxy ----
    def _read_request_body(self):
        raw_len = self.headers.get("Content-Length")
        if not raw_len:
            return None
        try:
            length = int(raw_len)
        except ValueError:
            return None
        if length <= 0:
            return b""
        return self.rfile.read(length)

    def _send_502(self, message):
        body = (message + "\n").encode("utf-8")
        self.send_response(502)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def _proxy(self, method):
        if not self.gateway:
            self._send_502(
                "No AIChat gateway configured. Start with --gateway http://<host>:<port> "
                "or set OMNIDESK_GATEWAY."
            )
            return

        try:
            target = urllib.parse.urlsplit(self.gateway)
            upstream_port = target.port or (443 if target.scheme == "https" else 80)
        except ValueError:
            self._send_502(
                "Invalid --gateway URL. Use e.g. --gateway http://<gateway-host>:<gateway-port>"
            )
            return
        if target.scheme not in ("http", "https") or not target.hostname:
            self._send_502(
                "Invalid --gateway URL. Use e.g. --gateway http://<gateway-host>:<gateway-port>"
            )
            return

        conn_cls = (
            http.client.HTTPSConnection
            if target.scheme == "https"
            else http.client.HTTPConnection
        )
        upstream = conn_cls(target.hostname, upstream_port, timeout=60)
        headers_sent = False
        try:
            body = self._read_request_body()
            headers = {}
            for key, value in self.headers.items():
                if key.lower() in HOP_BY_HOP:
                    continue
                headers[key] = value
            headers["Host"] = target.netloc
            headers["Connection"] = "close"

            upstream.request(method, self.path, body=body, headers=headers)
            resp = upstream.getresponse()

            self.send_response(resp.status, resp.reason)
            headers_sent = True
            for key, value in resp.getheaders():
                lk = key.lower()
                if lk in HOP_BY_HOP or lk in ("content-length", "server", "date"):
                    continue
                self.send_header(key, value)
            content_length = resp.getheader("Content-Length")
            if content_length:
                self.send_header("Content-Length", content_length)
            self.end_headers()

            if method != "HEAD":
                # Stream chunk-by-chunk so SSE (/api/v1/widget/chat/stream)
                # reaches the browser immediately instead of being buffered.
                while True:
                    chunk = resp.read1(4096)
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    self.wfile.flush()
        except (OSError, http.client.HTTPException) as exc:
            if not headers_sent:
                try:
                    self._send_502(
                        "AIChat gateway unreachable (%s). Check --gateway / OMNIDESK_GATEWAY." % exc
                    )
                except OSError:
                    pass
        finally:
            upstream.close()


def make_server(host: str, port: int, gateway: str | None, directory: str | None = None):
    """Create a ThreadingHTTPServer serving the static site + gateway proxy."""
    directory = directory or SITE_DIR
    handler = functools.partial(SiteRequestHandler, directory=directory, gateway=gateway)
    return http.server.ThreadingHTTPServer((host, port), handler)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="BMW 4S simulated official site (static + AIChat widget/api proxy)"
    )
    parser.add_argument("--port", type=int, required=True, help="Port to listen on")
    parser.add_argument("--host", default="127.0.0.1", help="Host to bind (default 127.0.0.1)")
    parser.add_argument(
        "--gateway",
        default=None,
        help="AIChat gateway base URL, e.g. http://<gateway-host>:<gateway-port> (or env OMNIDESK_GATEWAY)",
    )
    args = parser.parse_args(argv)

    gateway = args.gateway or os.environ.get("OMNIDESK_GATEWAY") or None
    server = make_server(args.host, args.port, gateway)
    print("BMW 4S simulated site: http://%s:%d/" % (args.host, args.port), flush=True)
    if gateway:
        print("AIChat gateway proxy target: %s" % gateway, flush=True)
    else:
        print("No --gateway configured: /widget/* and /api/* will return 502.", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
