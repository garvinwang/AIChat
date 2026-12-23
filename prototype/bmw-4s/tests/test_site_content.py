import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def read(name: str) -> str:
    return (ROOT / name).read_text(encoding="utf-8")


class SiteContentTests(unittest.TestCase):
    def test_widget_embed_and_no_hardcoded_port(self):
        html = read("index.html")
        self.assertIn('src="/widget/omnidesk.js"', html)
        self.assertIn('data-site-key="sk_bmw_baoyue_sh_01"', html)
        self.assertIn('data-api-base="/api/v1"', html)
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


if __name__ == "__main__":
    unittest.main()
