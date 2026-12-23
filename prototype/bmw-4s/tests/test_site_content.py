import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def read(name: str) -> str:
    return (ROOT / name).read_text(encoding="utf-8")


class SiteContentTests(unittest.TestCase):
    def test_widget_embed_and_no_hardcoded_port(self):
        html = read("index.html")
        self.assertIn('src="https://aichat.mychat.online/widget/omnidesk.js"', html)
        self.assertIn('data-site-key="sk_live_102fa8f1"', html)
        self.assertIn('data-api-base="https://aichat.mychat.online/api/v1"', html)
        self.assertNotIn("sk_bmw_baoyue_sh_01", html)
        self.assertNotIn("8788", html)
        self.assertNotIn("127.0.0.1", html)

    def test_home_nav_and_sections(self):
        html = read("index.html")
        for href in [
            "./index.html",
            "./models.html",
            "./finance.html",
            "./service.html",
            "./store.html",
            "./faq.html",
        ]:
            self.assertIn(href, html)
        for text in ["上海宝悦", "试驾", "3系", "5系", "X3", "iX1", "年终回馈", "模拟示例"]:
            self.assertIn(text, html)

    def test_shared_assets_exist(self):
        self.assertTrue((ROOT / "assets/site.css").is_file())
        self.assertTrue((ROOT / "assets/site.js").is_file())
        css = read("assets/site.css").replace(" ", "")
        self.assertIn("--bmw-blue:#0066B1", css)
        js = read("assets/site.js")
        self.assertIn("window.OmniDesk", js)
        self.assertIn("open()", js)

    def test_models_page_categories_and_ix1_route(self):
        html = read("models.html")
        for t in ["国产", "纯电", "进口", "M 高性能", "3系", "5系", "X5", "iX1", "i3", "i5", "M2", "M3"]:
            self.assertIn(t, html)
        self.assertIn('data-model-id="ix1"', html)
        self.assertTrue('#/models/ix1' in html or '#/models/<id>' in read("assets/site.js"))
        self.assertIn('data-model-filter="domestic-ev"', html)
        self.assertNotIn("8788", html)
        self.assertNotIn("127.0.0.1", html)

    def test_finance_page_tables(self):
        html = read("finance.html")
        for t in ["指导价", "落地", "325Li", "29.99", "525Li", "36.99", "悦贷", "悦享", "0 首付", "置换补贴", "购置税", "保险", "模拟示例"]:
            self.assertIn(t, html)
        self.assertNotIn("8788", html)
        self.assertNotIn("127.0.0.1", html)

    def test_service_page_content(self):
        html = read("service.html")
        for t in ["3 年", "10 万公里", "8 年", "16 万公里", "机油", "900", "1,400", "400-188-8888", "延保", "官方认证二手车", "12 个月", "问保养"]:
            self.assertIn(t, html)
        self.assertNotIn("8788", html)
        self.assertNotIn("127.0.0.1", html)

    def test_store_page_content(self):
        html = read("store.html")
        for t in ["川沙路 5555 号", "021-6888 6666", "021-6888 7777", "8:30", "19:30", "8:00", "18:00", "静安", "虹桥", "预约试驾", "驾驶证", "模拟示例"]:
            self.assertIn(t, html)
        self.assertNotIn("8788", html)
        self.assertNotIn("127.0.0.1", html)

    def test_faq_page_17_items_and_jsonld(self):
        html = read("faq.html")
        self.assertEqual(html.count("data-faq-item"), 17)
        self.assertGreaterEqual(html.count('type="application/ld+json"'), 1)
        m = re.search(r'<script type="application/ld\+json">(.*?)</script>', html, re.S)
        self.assertIsNotNone(m)
        data = json.loads(m.group(1))
        self.assertEqual(data["@type"], "FAQPage")
        self.assertEqual(len(data["mainEntity"]), 17)
        for q in data["mainEntity"]:
            self.assertEqual(q["@type"], "Question")
            self.assertEqual(q["acceptedAnswer"]["@type"], "Answer")
        for t in ["全新 BMW 3系 和 5系 现在多少钱", "首保", "0 首付", "官方认证二手车", "道路救援", "试驾"]:
            self.assertIn(t, html)
        self.assertIn("data-faq-search", html)
        self.assertIn('data-faq-category-filter="all"', html)
        self.assertNotIn("8788", html)
        self.assertNotIn("127.0.0.1", html)

    def test_every_page_has_widget_and_chat_trigger(self):
        for name in ["index.html", "models.html", "finance.html", "service.html", "store.html", "faq.html"]:
            html = read(name)
            with self.subTest(page=name):
                self.assertIn('src="https://aichat.mychat.online/widget/omnidesk.js"', html)
                self.assertIn('data-site-key="sk_live_102fa8f1"', html)
                self.assertIn('data-api-base="https://aichat.mychat.online/api/v1"', html)
                self.assertIn("data-open-chat", html)


if __name__ == "__main__":
    unittest.main()
