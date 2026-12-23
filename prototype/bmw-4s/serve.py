#!/usr/bin/env python3
"""BMW 4S simulated official site static server (Python stdlib only).

Usage:
    python3 prototype/bmw-4s/serve.py --port <port>

Serves prototype/bmw-4s/ on the specified port. No gateway/proxy: the page
loads the AIChat widget and API directly from https://aichat.mychat.online.
"""
from __future__ import annotations

import argparse
import functools
import http.server
import os
import sys

SITE_DIR = os.path.dirname(os.path.abspath(__file__))


class SiteRequestHandler(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, fmt, *args):
        sys.stderr.write("[bmw-4s] %s - %s\n" % (self.address_string(), fmt % args))

    def list_directory(self, path):
        self.send_error(404, "Directory listing is disabled")
        return None


def make_server(host: str, port: int, directory: str | None = None):
    """Create a ThreadingHTTPServer serving the static site."""
    directory = directory or SITE_DIR
    handler = functools.partial(SiteRequestHandler, directory=directory)
    return http.server.ThreadingHTTPServer((host, port), handler)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="BMW 4S simulated official site (static only)")
    parser.add_argument("--port", type=int, required=True, help="Port to listen on")
    parser.add_argument("--host", default="127.0.0.1", help="Host to bind (default 127.0.0.1)")
    args = parser.parse_args(argv)

    server = make_server(args.host, args.port)
    print("BMW 4S simulated site: http://%s:%d/" % (args.host, args.port), flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
