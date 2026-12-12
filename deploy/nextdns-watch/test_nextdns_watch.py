import json, os, stat, tempfile, unittest
from pathlib import Path
import nextdns_watch as w


def e(ts, domain="a.example", status="default", reasons=(), device=None):
    d = {"timestamp": ts, "domain": domain, "root": domain, "status": status, "type": "A",
         "reasons": [{"id": r, "name": r} for r in reasons]}
    if device:
        d["device"] = {"id": device, "name": device}
    return d


class Fake:
    def __init__(self, pages):
        self.pages, self.calls = list(pages), []

    def __call__(self, params):
        self.calls.append(dict(params))
        return self.pages.pop(0)


def page(rows, cursor=None):
    return {"data": rows, "meta": {"pagination": {"cursor": cursor}}}


class Watch(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())

    def test_follows_pagination_cursor(self):
        f = Fake([page([e("2026-12-10T10:00:00.000Z")], "c1"), page([e("2026-12-10T10:00:01.000Z", "b.example")])])
        s = w.run_once(f, self.dir)
        self.assertEqual(s["total"], 2)
        self.assertEqual(f.calls[1]["cursor"], "c1")

    def test_second_run_neither_misses_nor_double_counts(self):
        first = e("2026-12-10T10:00:00.000Z")
        w.run_once(Fake([page([first])]), self.dir)
        f = Fake([page([first, e("2026-12-10T09:59:59.000Z", "late.example"), e("2026-12-10T10:05:00.000Z")])])
        s = w.run_once(f, self.dir)
        self.assertEqual(s["total"], 2)
        self.assertEqual(f.calls[0]["from"], "2026-12-10T09:59:00.000Z")

    def test_threat_and_error_alerts_without_domain_names_in_message(self):
        rows = [e("2026-12-10T10:00:00.000Z", "evil.example", "blocked", ["security:threat-intelligence-feeds"]),
                e("2026-12-10T10:00:01.000Z", "x.example", "error")]
        s = w.run_once(Fake([page(rows)]), self.dir)
        msg = w.alert_message(s)
        self.assertIn("hrozby: 1", msg)
        self.assertNotIn("evil.example", msg)
        self.assertNotIn("x.example", msg)

    def test_ordinary_blocks_do_not_alert(self):
        rows = [e("2026-12-10T10:00:00.000Z", "ad.example", "blocked", ["blocklist:adguard-dns-filter"])]
        self.assertIsNone(w.alert_message(w.run_once(Fake([page(rows)]), self.dir)))

    def test_unknown_device_alerts_only_when_known_list_set(self):
        rows = [e("2026-12-10T10:00:00.000Z", device="stranger")]
        self.assertIsNone(w.alert_message(w.run_once(Fake([page(rows)]), self.dir)))
        s = w.run_once(Fake([page([e("2026-12-10T11:00:00.000Z", device="stranger")])]), self.dir, known={"pixel"})
        self.assertIn("neznámá zařízení: 1", w.alert_message(s))

    def test_files_are_private(self):
        w.run_once(Fake([page([e("2026-12-10T10:00:00.000Z")])]), self.dir)
        for p in self.dir.iterdir():
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o600, p)

    def test_api_error_keeps_state(self):
        w.run_once(Fake([page([e("2026-12-10T10:00:00.000Z")])]), self.dir)
        before = (self.dir / "state.json").read_text()
        with self.assertRaises(RuntimeError):
            w.run_once(Fake([{"errors": [{"code": "x"}]}]), self.dir)
        self.assertEqual((self.dir / "state.json").read_text(), before)


if __name__ == "__main__":
    unittest.main()
