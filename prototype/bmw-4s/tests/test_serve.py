import http.client
import sys
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from serve import make_server


def _start_site(directory=None):
    srv = make_server("127.0.0.1", 0, directory=directory)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def _stop(srv):
    srv.shutdown()
    srv.server_close()


def _get(site, path):
    host, port = site.server_address[:2]
    conn = http.client.HTTPConnection(host, port, timeout=5)
    conn.request("GET", path)
    resp = conn.getresponse()
    body = resp.read()
    conn.close()
    return resp.status, body


class ServeTests(unittest.TestCase):
    def test_static_index_served(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "index.html").write_text("<title>BMW</title>", encoding="utf-8")
            site = _start_site(directory=tmp)
            try:
                status, body = _get(site, "/")
                self.assertEqual(status, 200)
                self.assertIn(b"<title>BMW</title>", body)
            finally:
                _stop(site)

    def test_directory_listing_disabled(self):
        with tempfile.TemporaryDirectory() as tmp:
            sub = Path(tmp) / "sub"
            sub.mkdir()
            (sub / "a.txt").write_text("x", encoding="utf-8")
            site = _start_site(directory=tmp)
            try:
                status, _body = _get(site, "/sub/")
                self.assertEqual(status, 404)
            finally:
                _stop(site)

    def test_api_and_widget_paths_are_not_proxied(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "index.html").write_text("ok", encoding="utf-8")
            site = _start_site(directory=tmp)
            try:
                status, _body = _get(site, "/api/v1/widget/bootstrap")
                self.assertEqual(status, 404)
                status2, _body2 = _get(site, "/widget/omnidesk.js")
                self.assertEqual(status2, 404)
            finally:
                _stop(site)


if __name__ == "__main__":
    unittest.main()
