"""python3 -m unittest discover eval/review-panel (no network, no paid calls)"""

import contextlib
import io
import json
import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import review_panel as rp

CASES = {c["id"]: c for c in rp.load_cases()}


def finding(line, issue, file="a.py", severity="major", fix=""):
    return {
        "severity": severity, "file": file, "lines": rp.line_range(line),
        "issue": issue, "evidence": "", "fix": fix,
    }


def block(findings, checked=("all",)):
    return "Text.\n```json\n" + json.dumps({"findings": findings, "checked": list(checked)}) + "\n```"


class FakeModel:
    """An OpenAI-compatible server. `answer(body)` gives text, or (status, text)."""

    def __init__(self, answer, usage=(1000, 100)):
        self.requests, lock = [], threading.Lock()
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                with lock:
                    outer.requests.append((dict(self.headers), body))
                got = answer(body)
                status, text = got if isinstance(got, tuple) else (200, got)
                data = {"choices": [{"message": {"content": text}}]}
                if usage:
                    data["usage"] = {"prompt_tokens": usage[0], "completion_tokens": usage[1]}
                raw = json.dumps(data).encode()
                self.send_response(status)
                self.send_header("content-length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}/v1"
        self.thread = threading.Thread(target=self.server.serve_forever)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()


class Cases(unittest.TestCase):
    def test_every_case_is_sound(self):
        self.assertEqual({c: p for c in CASES if (p := rp.check_case(CASES[c]))}, {})

    def test_prompts_do_not_give_the_answers(self):
        prompts = rp.load_prompts()
        for case in CASES.values():
            for reviewer in ("single", *rp.PANEL):
                text = "\n".join(m["content"] for m in rp.messages_for(prompts, case, reviewer))
                self.assertNotIn("{{", text.replace("={{", ""), case["id"])
                self.assertNotIn(case["id"], text)
                for d in case["defects"]:
                    self.assertNotIn(d["id"], text)
                    self.assertNotIn(d["what"], text)

    def test_arms_differ_only_in_role_and_focus(self):
        prompts, case = rp.load_prompts(), CASES["02-sales-report"]
        single = rp.messages_for(prompts, case, "single")
        for key in rp.PANEL:
            system, user = rp.messages_for(prompts, case, key)
            kept = [p for p in user["content"].split("\n\n") if not p.startswith(("YOUR FOCUS", "OTHER REV"))]
            self.assertEqual("\n\n".join(kept), single[1]["content"])
            self.assertEqual(system == single[0], rp.PANEL[key][0] == "review")


    def test_a_failing_proof_is_reported(self):
        case = CASES["10-volume-discount"]
        broken = {**case, "proof": {**case["proof"], "code": "assert order_total(100, 10) == 900"}}
        self.assertIn("AssertionError", rp.check_case(broken)[0])

    def test_only_web_addresses_are_accepted(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "run.toml"
            path.write_text('[models.main]\nbase_url = "file:///etc"\n')
            with self.assertRaisesRegex(SystemExit, "must start with http"):
                rp.load_config(path)


class Reports(unittest.TestCase):
    def test_reads_the_last_block(self):
        text = block([]) + "\n" + block([{"severity": "Major", "file": "./a.py", "line": "4-6", "issue": "x"}])
        (f,) = rp.parse_report(text)
        self.assertEqual((f["severity"], f["file"], f["lines"]), ("major", "a.py", (4, 6)))

    def test_refuses_unusable_reports(self):
        bad = {"severity": "huge", "file": "a.py", "line": 1, "issue": "x"}
        for text in ("no block", "```json\n{\n```", block([], checked=[]), block([bad]), block(["x"])):
            with self.assertRaises(rp.BadReport):
                rp.parse_report(text)

    def test_merge_joins_neighbours_of_different_reviewers_and_keeps_both_texts(self):
        merged = rp.merge({
            "correctness": [finding(10, "one", severity="minor"), finding(11, "two")],
            "security": [finding(13, "three", severity="critical"), finding(13, "far", file="b.py")],
        })
        texts = [sorted(f["issue"] for _, f in m["members"]) for m in merged]
        self.assertEqual(len(merged), 3)
        self.assertIn(["one", "three"], texts)
        self.assertEqual(merged[0]["severity"], "critical")
        self.assertEqual(sum(map(len, texts)), 4)


class Scoring(unittest.TestCase):
    case = CASES["02-sales-report"]
    path = "reports/sales.py"

    def test_a_hit_needs_the_place_and_the_subject(self):
        def auto(*args):
            return rp.auto_verdict(self.case, finding(*args))

        self.assertEqual(auto(10, "SQL injection", self.path), "status-injection")
        self.assertEqual(auto(17, "N+1 queries", self.path), "query-per-order")
        self.assertEqual(auto(10, "Too long a line", self.path), "unsure")
        self.assertEqual(auto(None, "SQL injection", self.path), "unsure")
        self.assertEqual(auto(25, "No index", self.path), "other")

    def test_quoted_code_is_not_a_match(self):
        f = finding(10, "Line is long", self.path)
        f["evidence"] = "SQL injection"
        self.assertEqual(rp.auto_verdict(self.case, f), "unsure")

    def test_verdicts_overrule_the_guess(self):
        f = finding(25, "Something", self.path)
        merged, key = rp.merge({"single": [f]}), rp.finding_id(self.case["id"], f)
        self.assertEqual(rp.score(self.case, merged, {})["extra"]["major"], 1)
        self.assertEqual(rp.score(self.case, merged, {key: "valid"})["extra"]["major"], 0)
        self.assertEqual(rp.score(self.case, merged, {key: "query-per-order"})["found"], {"query-per-order"})

    def test_interval_covers_no_gain_and_clear_gain(self):
        def rows(found):
            return [
                {"case": str(i), "planted": [{"id": "d", "kind": "logic"}], "found": found(i)}
                for i in range(20)
            ]

        none, all_ = rows(lambda i: set()), rows(lambda i: {"d"})
        self.assertEqual(rp.gain_interval(none, all_), (1.0, 1.0))
        low, high = rp.gain_interval(rows(lambda i: {"d"} if i % 2 else set()), rows(lambda i: set() if i % 2 else {"d"}))
        self.assertTrue(low < 0 < high)


class Runs(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.out = Path(folder.name) / "run"
        os.environ["REVIEW_TEST_KEY"] = "test-key"
        self.addCleanup(os.environ.pop, "REVIEW_TEST_KEY", None)

    def serve(self, answer, **kw):
        model = FakeModel(answer, **kw)
        self.addCleanup(model.close)
        return model

    def config(self, server, repeats=3, limit=100.0, second=False):
        model = {
            "base_url": server.url, "model": "m1", "key_env": "REVIEW_TEST_KEY",
            "input_usd_per_million": 1.0, "output_usd_per_million": 10.0, "max_output_tokens": 1000,
        }
        models = {"main": model, **({"second": {**model, "model": "m2"}} if second else {})}
        return {"repeats": repeats, "parallel": 4, "max_cost_usd": limit, "models": models}

    def run_cases(self, config, *names):
        names = names or ("02-sales-report", "21-member-sort")
        with contextlib.redirect_stdout(io.StringIO()):
            rp.run(config, [CASES[n] for n in names], self.out, {"sleep": lambda s: None})

    def calls(self):
        return rp.read_jsonl(self.out / "calls.jsonl")

    def test_run_judge_and_report(self):
        def answer(body):
            user = body["messages"][1]["content"]
            if "sales.py" not in user:
                return block([])
            found = [{"severity": "critical", "file": "reports/sales.py", "line": 10, "issue": "SQL injection"}]
            if "YOUR FOCUS: Logic" in user:
                found = [{"severity": "major", "file": "reports/sales.py", "line": 17, "issue": "N+1 queries"},
                         {"severity": "major", "file": "reports/sales.py", "line": 25, "issue": "Wrong count"}]
            return block(found)

        server = self.serve(answer)
        config = self.config(server, second=True)
        self.run_cases(config)
        self.assertEqual(len(server.requests), 2 * 3 * 5)
        headers, body = server.requests[0]
        self.assertEqual(headers["Authorization"], "Bearer test-key")
        self.assertEqual(body["max_tokens"], 1000)
        self.assertEqual({b["model"] for _, b in server.requests}, {"m1", "m2"})
        self.assertNotIn("test-key", (self.out / "calls.jsonl").read_text())

        cases = list(CASES.values())
        text = rp.report(cases, self.out)
        self.assertIn("| | single | panel | panel, second security model | single x3 |", text)
        self.assertIn("| reviews scored | 6 | 6 | 6 | 2 |", text)
        self.assertIn("| planted defects found | 50% | 100% | 100% | 50% |", text)
        self.assertIn("| critical or major false alarms per diff | 0.00 | 0.50 | 0.50 | 0.00 |", text)
        self.assertIn("| clean diffs with such a false alarm | 0 of 3 | 0 of 3 | 0 of 3 | 0 of 1 |", text)
        self.assertIn("| tokens per diff | 1,100 | 3,300 | 3,300 | 3,300 |", text)
        self.assertIn("panel against single: +50 points", text)

        rows = rp.write_judge(cases, self.out)
        self.assertEqual(len(rows), 3)
        self.assertFalse(any(k in rows[0] for k in ("arm", "reviewer", "key", "model")))
        judge = self.out / "judge.jsonl"
        rows = rp.read_jsonl(judge)
        for r in rows:
            if r["issue"] == "Wrong count":
                r["verdict"] = "valid"
        judge.write_text("".join(json.dumps(r) + "\n" for r in rows))
        rp.write_judge(cases, self.out)  # keeps verdicts
        self.assertIn("| critical or major false alarms per diff | 0.00 | 0.00 |", rp.report(cases, self.out))

        self.run_cases(config)  # a finished run asks nothing more
        self.assertEqual(len(server.requests), 30)
        config["models"]["main"]["model"] = "m3"
        with self.assertRaisesRegex(SystemExit, "new directory"):
            self.run_cases(config)

    def test_one_correction_turn_then_failed(self):
        def answer(body):
            user = body["messages"][1]["content"]
            if "YOUR FOCUS: Needless" in user:
                return "never a block"
            return block([]) if len(body["messages"]) == 4 else "no block yet"

        self.run_cases(self.config(self.serve(answer), repeats=1), "02-sales-report")
        got = {c["key"][2]: (c["status"], c["turns"]) for c in self.calls()}
        self.assertEqual(got, {
            "single": ("ok", 2), "correctness": ("ok", 2), "security": ("ok", 2), "simplicity": ("failed", 2),
        })
        text = rp.report(list(CASES.values()), self.out)
        self.assertIn("| reviewers without a usable report | 0 | 1 |", text)
        self.assertIn("| reviews lost with them | 0 | 0 |", text)

    def test_panel_without_its_lead_finds_nothing(self):
        hit = [{"severity": "critical", "file": "reports/sales.py", "line": 10, "issue": "SQL injection"}]
        server = self.serve(lambda b: "x" if "YOUR FOCUS: Logic" in b["messages"][1]["content"] else block(hit))
        self.run_cases(self.config(server, repeats=1), "02-sales-report")
        text = rp.report(list(CASES.values()), self.out)
        self.assertIn("| planted defects found | 50% | 0% |", text)
        self.assertIn("| reviews lost with them | 0 | 1 |", text)

    def test_the_cost_limit_holds_and_the_run_resumes(self):
        server = self.serve(lambda b: block([]))
        # Real cost per call is $0.002; the highest possible is above $0.01.
        with self.assertRaisesRegex(SystemExit, "max_cost_usd"):
            self.run_cases(self.config(server, limit=0.03))
        first = len(server.requests)
        self.assertTrue(0 < first < 24)
        spent = sum(c["usage"]["usd"] for c in self.calls())
        self.assertLessEqual(spent, 0.03)
        self.run_cases(self.config(server))
        self.assertEqual(len(server.requests), 24)
        self.assertEqual(len({tuple(c["key"]) for c in self.calls()}), 24)

    def test_missing_usage_counts_as_the_highest_cost(self):
        self.run_cases(self.config(self.serve(lambda b: block([]), usage=None), repeats=1), "21-member-sort")
        self.assertTrue(all(c["usage"]["usd"] > 0.01 for c in self.calls()))

    def test_a_busy_server_is_retried_and_a_bad_key_stops_the_run(self):
        seen = []

        def busy_once(body):
            seen.append(1)
            return (503, "busy") if len(seen) == 1 else block([])

        self.run_cases(self.config(self.serve(busy_once), repeats=1), "21-member-sort")
        self.assertEqual([c["status"] for c in self.calls()], ["ok"] * 4)

        self.out = self.out.with_name("denied")
        server = self.serve(lambda b: (401, "bad key"))
        with self.assertRaisesRegex(SystemExit, "HTTP 401"):
            self.run_cases(self.config(server))
        self.assertLessEqual(len(server.requests), 4)
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
