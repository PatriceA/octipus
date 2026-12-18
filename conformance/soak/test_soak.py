"""Checks the soak verdict rules. Run: python3 -m unittest conformance/soak/test_soak.py"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import soak  # noqa: E402

COST = {"cost_log_rows": "1", "cost_total": "0", "cost_tokens": "0"}


def write_run(root: Path, rust_ms: int = 20, rows: dict | None = None, kv: dict | None = None,
              rust_shape: str = "o{a}", rust_statuses: tuple = (), kv_before: dict | None = None) -> Path:
    rows = rows or {}
    kv_before = kv_before or {}
    before = {**COST, "jobs": {}, "rows": {t: 100 for t in rows}, "kv": kv_before}
    after = {k: {**COST, "jobs": {}, "rows": {t: 100 + d[i] for t, d in rows.items()},
                 "kv": {p: kv_before.get(p, 0) + d[i] for p, d in (kv or {}).items()}} for i, k in enumerate(("node", "rust"))}
    (root / "meta.json").write_text(json.dumps(
        {"run_id": "t", "driver_exits": {"node": 0, "rust": 0}, "before": before, "after": after}))
    for kind, ms, shape, extra in (("node", 20, "o{a}", ()), ("rust", rust_ms, rust_shape, rust_statuses)):
        d = root / kind
        d.mkdir()
        (d / "driver.json").write_text(json.dumps({"alive_at_end": True}))
        statuses = [200] * (30 - len(extra)) + list(extra)
        (d / "requests.jsonl").write_text("".join(
            json.dumps({"op": "/api/x", "status": c, "ms": ms, "shape": shape}) + "\n" for c in statuses))
    return root


class Verdict(unittest.TestCase):
    def verdict(self, **kw) -> dict:
        with tempfile.TemporaryDirectory() as t:
            return soak.compare(write_run(Path(t), **kw))

    def test_equal_runs_are_green(self):
        self.assertEqual(self.verdict()["verdict"], "green")

    def test_shape_difference_is_red(self):
        self.assertEqual(self.verdict(rust_shape="o{b}")["verdict"], "red")

    def test_minority_status_code_on_one_side_is_red(self):
        for codes in ((404,), (403, 403), (500,)):
            with self.subTest(codes=codes):
                r = self.verdict(rust_statuses=codes)
                self.assertEqual(r["verdict"], "red")
                self.assertEqual(r["status_diffs"][0]["op"], "/api/x")

    def test_route_latency_regression_is_red(self):
        r = self.verdict(rust_ms=400)
        self.assertEqual(r["verdict"], "red")
        self.assertEqual(r["latency_regressions"][0]["op"], "/api/x")

    def test_route_latency_threshold_and_minimum_sample_count(self):
        for node_ms, rust_ms, samples, regresses in (
            (20, 121, 19, False),
            (20, 120, 20, False),
            (20, 121, 20, True),
            (150, 300, 20, False),
            (150, 301, 20, True),
        ):
            with self.subTest(node_ms=node_ms, rust_ms=rust_ms, samples=samples):
                node = {"route": {"n": 30, "p95_ms": node_ms}}
                rust = {"route": {"n": samples, "p95_ms": rust_ms}}
                self.assertEqual(bool(soak.latency_regressions(node, rust)), regresses)

    def test_accepted_row_delta_in_same_direction_is_green(self):
        self.assertEqual(self.verdict(rows={"context_turns": (3, 2), "agent_events": (-40, -38)})["verdict"], "green")

    def test_missing_rust_writer_is_red(self):
        r = self.verdict(rows={"context_turns": (3, 0)})
        self.assertIn("context_turns", r["unexpected_row_deltas"])

    def test_unlisted_table_is_red(self):
        self.assertEqual(self.verdict(rows={"users": (1, 0)})["verdict"], "red")

    def test_kv_store_needs_explained_prefixes(self):
        rows = {"kv_store": (3, 1)}
        ok = {"health:provider": (2, 0), "session:aa": (1, 0), "session:bb": (0, 1)}
        self.assertEqual(self.verdict(rows=rows, kv=ok)["verdict"], "green")
        self.assertEqual(self.verdict(rows=rows, kv={**ok, "vault:key": (1, 0)})["verdict"], "red")
        self.assertEqual(self.verdict(rows=rows, kv={**ok, "session:cc": (1, 0)})["verdict"], "red")

    def test_kv_store_rejects_offsetting_drift_on_existing_session_keys(self):
        rows = {"kv_store": (1, 1)}
        new_keys = {"session:new1": (1, 0), "session:new2": (0, 1)}
        self.assertEqual(self.verdict(rows=rows, kv=new_keys)["verdict"], "green")
        # Rust drops a session that existed before the soak; a new Rust key hides it in the totals.
        drift = {"session:old": (0, -1), "session:new1": (1, 0), "session:new2": (0, 2)}
        r = self.verdict(rows=rows, kv=drift, kv_before={"session:old": 1})
        self.assertEqual(r["verdict"], "red")
        self.assertIn("session:old", r["unexpected_row_deltas"]["kv_store"]["kv_unexplained"])

    def test_kv_store_rejects_empty_or_incomplete_prefix_evidence(self):
        for kv in ({}, {"health:provider": (1, 0)}, {"health:provider": (3, 0)}):
            with self.subTest(kv=kv):
                result = self.verdict(rows={"kv_store": (3, 1)}, kv=kv)
                self.assertEqual(result["verdict"], "red")
                self.assertIn("kv_store", result["unexpected_row_deltas"])

    def test_kv_store_rejects_legacy_report_without_prefix_evidence(self):
        with tempfile.TemporaryDirectory() as t:
            root = write_run(Path(t), rows={"kv_store": (3, 1)})
            path = root / "meta.json"
            meta = json.loads(path.read_text())
            del meta["before"]["kv"]
            path.write_text(json.dumps(meta))

            result = soak.compare(root)
            self.assertEqual(result["verdict"], "red")
            self.assertEqual(result["unexpected_row_deltas"]["kv_store"]["kv_unexplained"],
                             "no key-prefix record")

    def test_report_command_fails_when_prefix_counts_do_not_explain_row_difference(self):
        with tempfile.TemporaryDirectory() as t:
            root = write_run(Path(t), rows={"kv_store": (3, 1)}, kv={"health:provider": (1, 0)})
            result = subprocess.run(
                [sys.executable, str(Path(soak.__file__).resolve()), "report", str(root)],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("unexpected_row_deltas=1", result.stdout)
            self.assertEqual(json.loads((root / "report.json").read_text())["verdict"], "red")


if __name__ == "__main__":
    unittest.main()
