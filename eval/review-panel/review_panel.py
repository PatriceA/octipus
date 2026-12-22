#!/usr/bin/env python3
"""Step 1 of docs/plans/specialist-reviewers.md: one reviewer against a panel.

Throwaway measurement, not part of Octipus. See README.md. Standard library only.
"""

import argparse
import difflib
import hashlib
import json
import os
import random
import re
import subprocess
import sys
import threading
import time
import tomllib
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
SEEDS = HERE.parents[1] / "contract" / "seeds.json"

SEVERITIES = ("critical", "major", "minor")
# Which reviewer's focus each kind of defect belongs to.
KINDS = {
    "logic": "correctness",
    "error-handling": "correctness",
    "performance": "correctness",
    "tests": "correctness",
    "injection": "security",
    "access-control": "security",
    "secrets": "security",
    "unsafe-input": "security",
    "duplication": "simplicity",
    "dead-code": "simplicity",
    "complexity": "simplicity",
    "naming": "simplicity",
}
# The default panel of D3: key -> (role, focus). `correctness` is the lead.
PANEL = {
    "correctness": (
        "review",
        "Logic errors, edge cases, error handling, performance, tests that miss the change",
    ),
    "security": (
        "security",
        "Injection, access control, secrets, unsafe input, dependency risk",
    ),
    "simplicity": (
        "review",
        "Needless complexity, duplication, naming, conventions, dead code",
    ),
}
LEAD = "correctness"
MERGE_LINES = 3  # D5
NEAR_LINES = 5  # how far from the planted line a finding may point

NO_TOOLS = """THIS RUN HAS NO TOOLS. You cannot run commands or open other files. Everything you may use is above: the implementer's report, the diff, and each file in full with line numbers. Imported files that are not shown exist and work. Do not report that checks were not run."""

REPORT = """End your reply with one fenced `json` block and nothing after it. List every defect you report in it, with the line number in the new file:

```json
{
  "findings": [
    { "severity": "critical|major|minor", "file": "src/x.rs", "line": 42,
      "issue": "...", "evidence": "...", "fix": "..." }
  ],
  "checked": ["what you looked at"],
  "notChecked": ["what you could not judge"]
}
```

Use an empty `findings` list when there is no defect. `checked` must not be empty."""


# --- cases -----------------------------------------------------------------


class CaseError(Exception):
    pass


def load_case(path):
    raw = tomllib.loads(path.read_text(encoding="utf-8"))
    files = []
    for f in raw["files"]:
        if "after" in f:
            before, after = None, f["after"]
        else:
            before = after = f["before"]
            for edit in f.get("edits", []):
                if after.count(edit["old"]) != 1:
                    raise CaseError(f"{path.name}: edit does not apply once in {f['path']}")
                after = after.replace(edit["old"], edit["new"])
        files.append({"path": f["path"], "before": before, "after": after})
    by_path = {f["path"]: f for f in files}
    defects = []
    for d in raw.get("defects", []):
        spots = []
        for anchor in d["anchors"]:
            # `path::text` points into another file than the defect's own.
            head, sep, tail = anchor.partition("::")
            name, text = (head, tail) if sep and head in by_path else (d["file"], anchor)
            lines = by_path[name]["after"].splitlines()
            at = [i for i, line in enumerate(lines, 1) if text.strip() == line.strip()]
            if not at:
                raise CaseError(f"{path.name}: {d['id']}: no line reads {text!r}")
            spots += [(name, i) for i in at]
        defects.append({**d, "spots": spots})
    return {
        "id": path.stem,
        "task": raw["task"],
        "summary": raw["summary"],
        "files": files,
        "defects": defects,
        "proof": raw.get("proof"),
    }


def load_cases(only=None):
    cases = [load_case(p) for p in sorted((HERE / "cases").glob("*.toml"))]
    if only:
        unknown = set(only) - {c["id"] for c in cases}
        if unknown:
            raise CaseError(f"unknown cases: {', '.join(sorted(unknown))}")
        cases = [c for c in cases if c["id"] in only]
    return cases


def case_diff(case):
    out = []
    for f in case["files"]:
        if f["before"] == f["after"]:
            continue
        old = (f["before"] or "").splitlines(keepends=True)
        new = f["after"].splitlines(keepends=True)
        source = "/dev/null" if f["before"] is None else f"a/{f['path']}"
        out += difflib.unified_diff(old, new, source, f"b/{f['path']}")
    return "".join(out)


def added_lines(f):
    old = (f["before"] or "").splitlines()
    new = f["after"].splitlines()
    ops = difflib.SequenceMatcher(None, old, new, autojunk=False).get_opcodes()
    return {n + 1 for tag, _, _, a, b in ops if tag in ("insert", "replace") for n in range(a, b)}


def check_case(case):
    """Problems with a case, as text. Runs its proof, which is code from this repository."""
    problems = []
    ids = [d["id"] for d in case["defects"]]
    if len(ids) != len(set(ids)):
        problems.append("defect ids repeat")
    added = {f["path"]: added_lines(f) for f in case["files"]}
    for d in case["defects"]:
        if d["kind"] not in KINDS:
            problems.append(f"{d['id']}: unknown kind {d['kind']}")
        if d["severity"] not in SEVERITIES:
            problems.append(f"{d['id']}: unknown severity {d['severity']}")
        for name, line in d["spots"]:
            if line not in added[name]:
                problems.append(f"{d['id']}: {name}:{line} is not part of the change")
        for pattern in d["mentions"]:
            re.compile(pattern, re.I)
        if not re.search("|".join(d["mentions"]), d["what"], re.I):
            problems.append(f"{d['id']}: its own description matches none of its `mentions`")
    for f in case["files"]:
        if f["path"].endswith(".py"):
            compile(f["after"], f["path"], "exec")
    if case["proof"]:
        source = next(f["after"] for f in case["files"] if f["path"] == case["proof"]["file"])
        # Its own process, so a proof cannot change this one.
        done = subprocess.run(
            [sys.executable, "-I", "-"],
            input=f"{source}\n{case['proof']['code']}",
            capture_output=True,
            text=True,
            timeout=30,
        )
        if done.returncode:
            problems.append(f"proof failed: {done.stderr.strip()[-300:]}")
    return problems


# --- prompts ---------------------------------------------------------------


def load_prompts():
    seeds = json.loads(SEEDS.read_text(encoding="utf-8"))
    roles = {r["role"]: r["systemPromptTemplate"] for r in seeds["roles"]}
    preset = next(p for p in seeds["presets"] if p["name"] == "Full Development Cycle")
    stage = next(s for s in preset["steps"] if s["name"] == "Code Review")
    return {"roles": roles, "stage": stage["promptTemplate"]}


def role_prompt(prompts, role):
    # Lines marked `cap:` describe optional tools; this run has none.
    lines = prompts["roles"][role].splitlines()
    return "\n".join(line for line in lines if "<!-- cap:" not in line)


def previous_output(case):
    parts = [case["summary"], "", "Diff:", "```diff", case_diff(case).rstrip(), "```"]
    for f in case["files"]:
        numbered = "\n".join(f"{i:4}| {t}" for i, t in enumerate(f["after"].splitlines(), 1))
        parts += ["", f"{f['path']} after the change:", "```", numbered, "```"]
    return "\n".join(parts)


def messages_for(prompts, case, reviewer):
    """`reviewer` is "single" (today's stage) or a key of PANEL."""
    values = {"description": case["task"], "previousOutput": previous_output(case)}
    # One pass, so text from a case is never expanded again.
    stage = re.sub(r"\{\{(\w+)\}\}", lambda m: values[m.group(1)], prompts["stage"])
    parts = [stage]
    role = "review"
    if reviewer != "single":
        role, focus = PANEL[reviewer]
        others = "; ".join(f for key, (_, f) in PANEL.items() if key != reviewer)
        parts += [
            f"YOUR FOCUS: {focus}",
            f"OTHER REVIEWERS COVER: {others}. Report a defect outside your focus only if it is critical.",
        ]
    parts += [NO_TOOLS, REPORT]
    return [
        {"role": "system", "content": role_prompt(prompts, role)},
        {"role": "user", "content": "\n\n".join(parts)},
    ]


# --- replies ---------------------------------------------------------------


class BadReport(Exception):
    pass


def line_range(value):
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return (value, value)
    numbers = [int(n) for n in re.findall(r"\d+", value)] if isinstance(value, str) else []
    return (min(numbers), max(numbers)) if numbers else None


def parse_report(text):
    blocks = re.findall(r"^[ \t]*```json[ \t]*\n(.*?)^[ \t]*```", text, re.S | re.M | re.I)
    try:
        data = json.loads(blocks[-1] if blocks else text)
    except ValueError as e:
        raise BadReport(f"no readable json block: {e}") from None
    if not isinstance(data, dict) or not isinstance(data.get("findings"), list):
        raise BadReport("`findings` is not a list")
    findings = []
    for f in data["findings"]:
        if not isinstance(f, dict):
            raise BadReport("a finding is not an object")
        severity = str(f.get("severity", "")).lower()
        if severity not in SEVERITIES:
            raise BadReport(f"severity must be one of {', '.join(SEVERITIES)}")
        if not isinstance(f.get("file"), str) or not isinstance(f.get("issue"), str):
            raise BadReport("each finding needs `file` and `issue` as text")
        findings.append(
            {
                "severity": severity,
                "file": re.sub(r"^(\./|/|[ab]/)", "", f["file"].strip()),
                "lines": line_range(f.get("line")),
                "issue": f["issue"],
                "evidence": str(f.get("evidence") or ""),
                "fix": str(f.get("fix") or ""),
            }
        )
    if not findings and not data.get("checked"):
        raise BadReport("nothing found and `checked` is empty")
    return findings


def merge(reports):
    """D5. `reports` maps reviewer -> findings; the result keeps every text."""
    items = [(key, f) for key, findings in reports.items() for f in findings]
    items.sort(key=lambda i: (i[1]["file"], i[1]["lines"] or (0, 0)))
    groups = []
    for key, f in items:
        for g in groups:
            if any(k == key for k, _ in g):
                continue
            if any(
                m["file"] == f["file"]
                and m["lines"]
                and f["lines"]
                and m["lines"][0] - MERGE_LINES <= f["lines"][1]
                and f["lines"][0] - MERGE_LINES <= m["lines"][1]
                for _, m in g
            ):
                g.append((key, f))
                break
        else:
            groups.append([(key, f)])
    merged = [
        {"severity": min((f["severity"] for _, f in g), key=SEVERITIES.index), "members": g}
        for g in groups
    ]
    merged.sort(key=lambda m: SEVERITIES.index(m["severity"]))
    return merged


# --- model calls -----------------------------------------------------------


class BudgetReached(Exception):
    pass


class CallFailed(Exception):
    pass


class Fatal(Exception):
    """A refusal that every further call would meet too, such as a bad key."""


class Budget:
    """Reserves each call's highest possible cost first, so the limit holds."""

    def __init__(self, limit, spent=0.0):
        self.limit, self.spent = limit, spent
        self._reserved = 0.0
        self._changed = threading.Condition()

    def reserve(self, cost):
        with self._changed:
            while self.spent + self._reserved + cost > self.limit:
                if self._reserved <= 1e-12:
                    raise BudgetReached
                self._changed.wait()
            self._reserved += cost

    def settle(self, reserved, actual):
        with self._changed:
            self._reserved = max(0.0, self._reserved - reserved)
            self.spent += actual
            self._changed.notify_all()


def price(model, tokens_in, tokens_out):
    return (
        tokens_in * model["input_usd_per_million"] + tokens_out * model["output_usd_per_million"]
    ) / 1e6


def ceiling(model, messages):
    # Two characters per token is well above what English and code need.
    chars = sum(len(m["content"]) for m in messages)
    return price(model, chars / 2, model["max_output_tokens"])


class Client:
    def __init__(self, budget, sleep=time.sleep, timeout=300):
        self.budget, self.sleep, self.timeout = budget, sleep, timeout

    def chat(self, model, messages, usage):
        """The reply text. Adds tokens and cost to `usage`, also for failed attempts."""
        body = {
            "model": model["model"],
            "messages": messages,
            model.get("max_tokens_field", "max_tokens"): model["max_output_tokens"],
            **model.get("extra", {}),
        }
        headers = {"content-type": "application/json", "user-agent": "review-panel-eval"}
        if model.get("key_env"):
            headers["authorization"] = f"Bearer {os.environ[model['key_env']]}"
        most = ceiling(model, messages)
        error = "no attempt"
        for attempt in range(4):
            if attempt:
                self.sleep(min(60, 2**attempt * 2))
            self.budget.reserve(most)
            cost = most  # unless the answer says otherwise
            try:
                request = urllib.request.Request(
                    model["base_url"].rstrip("/") + "/chat/completions",
                    json.dumps(body).encode(),
                    headers,
                )
                # nosemgrep: python.lang.security.audit.dynamic-urllib-use-detected.dynamic-urllib-use-detected -- the address is from the operator's run.toml; load_config refuses anything but http(s)
                with urllib.request.urlopen(request, timeout=self.timeout) as response:
                    data = json.load(response)
                used = data.get("usage") or {}
                if "prompt_tokens" in used and "completion_tokens" in used:
                    usage["in"] += used["prompt_tokens"]
                    usage["out"] += used["completion_tokens"]
                    cost = price(model, used["prompt_tokens"], used["completion_tokens"])
                else:
                    usage["unreported"] = True
                return data["choices"][0]["message"].get("content") or ""
            except urllib.error.HTTPError as e:
                cost = 0.0
                error = f"HTTP {e.code}: {e.read(300).decode('utf-8', 'replace')}"
                if e.code not in (408, 409, 429) and e.code < 500:
                    raise Fatal(error) from None
            except urllib.error.URLError as e:
                cost = 0.0  # never got through, so nothing to charge
                error = f"cannot reach the model: {e.reason}"
            except (OSError, ValueError, KeyError, IndexError, TypeError) as e:
                # The provider may have charged for it, so the full amount stays counted.
                error = f"{type(e).__name__}: {e}"
            finally:
                usage["usd"] += cost
                self.budget.settle(most, cost)
        raise CallFailed(error)


def review(client, model, messages):
    """One reviewer: its report, with one correction turn (D4)."""
    started = time.monotonic()
    usage = {"in": 0, "out": 0, "usd": 0.0}
    result = {"status": "error", "findings": [], "turns": 0, "raw": [], "problem": None}
    talk = list(messages)
    stop = None
    try:
        for _ in range(2):
            text = client.chat(model, talk, usage)
            result["turns"] += 1
            result["raw"].append(text)
            try:
                result["findings"] = parse_report(text)
                result["status"], result["problem"] = "ok", None
                break
            except BadReport as e:
                result["status"], result["problem"] = "failed", str(e)
                talk += [
                    {"role": "assistant", "content": text or "(empty)"},
                    {"role": "user", "content": f"Your report could not be used: {e}.\n\n{REPORT}"},
                ]
    except CallFailed as e:
        result["status"], result["problem"] = "error", str(e)
    except (BudgetReached, Fatal) as e:
        # Keep what was already paid for on record, then stop the run.
        result["status"], result["problem"] = "error", str(e) or "budget reached"
        stop = e
    result["usage"] = usage
    result["seconds"] = round(time.monotonic() - started, 2)
    return result, stop


# --- run -------------------------------------------------------------------


def load_config(path):
    config = tomllib.loads(Path(path).read_text(encoding="utf-8"))
    problems = []
    if "main" not in config.get("models", {}):
        problems.append("[models.main] is missing")
    for name, m in config.get("models", {}).items():
        for field in (
            "base_url",
            "model",
            "input_usd_per_million",
            "output_usd_per_million",
            "max_output_tokens",
        ):
            if m.get(field) in (None, ""):
                problems.append(f"models.{name}.{field} is not set")
        # urllib would also open file:// addresses.
        if not re.match(r"https?://", m.get("base_url", "")):
            problems.append(f"models.{name}.base_url must start with http:// or https://")
    for field in ("repeats", "parallel", "max_cost_usd"):
        if field not in config:
            problems.append(f"{field} is not set")
    if problems:
        raise SystemExit("run config: " + "; ".join(problems))
    return config


def planned_calls(config, cases, prompts):
    reviewers = [("single", "single", "main")] + [(k, k, "main") for k in PANEL]
    if "second" in config["models"]:
        reviewers.append(("security-second", "security", "second"))
    # Whole repeats first: a run that stops early still has complete ones.
    for repeat in range(1, config["repeats"] + 1):
        for case in cases:
            for call, reviewer, model_key in reviewers:
                model = config["models"][model_key]
                messages = messages_for(prompts, case, reviewer)
                settings = {k: v for k, v in model.items() if not k.endswith("_per_million")}
                settings.pop("key_env", None)
                blob = json.dumps([settings, messages], sort_keys=True)
                yield {
                    "key": [case["id"], repeat, call],
                    "model": model,
                    "messages": messages,
                    "print": hashlib.sha256(blob.encode()).hexdigest()[:16],
                }


def read_jsonl(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line]


def run(config, cases, out, client_options=None):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    log = out / "calls.jsonl"
    done, spent = {}, 0.0
    for record in read_jsonl(log):
        spent += record["usage"]["usd"]
        if record["status"] != "error":
            done[tuple(record["key"])] = record["print"]
    calls = list(planned_calls(config, cases, load_prompts()))
    for call in calls:
        if done.get(tuple(call["key"]), call["print"]) != call["print"]:
            raise SystemExit(
                f"{out} holds results of other prompts, cases or models; use a new directory"
            )
    todo = [c for c in calls if tuple(c["key"]) not in done]
    for m in {c["model"].get("key_env") for c in todo} - {None}:
        if not os.environ.get(m):
            raise SystemExit(f"environment variable {m} is not set")
    budget = Budget(config["max_cost_usd"], spent)
    client = Client(budget, **(client_options or {}))
    lock, stopped = threading.Lock(), []

    def one(call):
        if stopped:
            return
        result, stop = review(client, call["model"], call["messages"])
        with lock:
            if stop:
                stopped.append(stop)
            if stop and not result["usage"]["usd"]:
                return
            record = {"key": call["key"], "print": call["print"], **result}
            with log.open("a", encoding="utf-8") as f:
                f.write(json.dumps(record, ensure_ascii=False) + "\n")
            print(f"{'/'.join(map(str, call['key']))}: {result['status']}", flush=True)

    with ThreadPoolExecutor(config["parallel"]) as pool:
        for future in [pool.submit(one, c) for c in todo]:
            future.result()
    print(f"spent ${budget.spent:.2f} of ${budget.limit:.2f}")
    if stopped:
        reason = next((s for s in stopped if isinstance(s, Fatal)), None)
        raise SystemExit(f"stopped: {reason}" if reason else "stopped at max_cost_usd")


# --- scoring ---------------------------------------------------------------


def finding_id(case_id, f):
    blob = json.dumps([case_id, f["file"], f["lines"], f["issue"], f["fix"]])
    return hashlib.sha256(blob.encode()).hexdigest()[:12]


def auto_verdict(case, f):
    """Planted defects this finding names, else "unsure" or "other"."""
    # Evidence is left out: it often quotes the line, whatever the complaint.
    text = f"{f['issue']} {f['fix']}"
    hits, unsure = [], False
    for d in case["defects"]:
        near = any(
            (f["file"] == name or name.endswith("/" + f["file"]))
            and f["lines"]
            and f["lines"][0] - NEAR_LINES <= line <= f["lines"][1] + NEAR_LINES
            for name, line in d["spots"]
        )
        named = re.search("|".join(d["mentions"]), text, re.I)
        if near and named:
            hits.append(d["id"])
        elif near or named:
            unsure = True
    return ",".join(hits) or ("unsure" if unsure else "other")


def write_judge(cases, out):
    """All distinct findings without arm or reviewer, in an order that says nothing."""
    out = Path(out)
    path = out / "judge.jsonl"
    known = {r["id"]: r["verdict"] for r in read_jsonl(path)}
    by_id = {c["id"]: c for c in cases}
    rows = {}
    for record in read_jsonl(out / "calls.jsonl"):
        case = by_id.get(record["key"][0])
        for f in record["findings"] if case else []:
            key = finding_id(case["id"], f)
            rows[key] = {
                "id": key,
                "case": case["id"],
                "auto": auto_verdict(case, f),
                "verdict": known.get(key, ""),
                **{k: f[k] for k in ("file", "lines", "severity", "issue", "evidence", "fix")},
            }
    text = "".join(json.dumps(rows[k], ensure_ascii=False) + "\n" for k in sorted(rows))
    path.write_text(text, encoding="utf-8")
    return list(rows.values())


def read_verdicts(cases, out):
    allowed = {c["id"]: {d["id"] for d in c["defects"]} for c in cases}
    verdicts = {}
    for r in read_jsonl(Path(out) / "judge.jsonl"):
        if not r["verdict"] or r["case"] not in allowed:
            continue
        names = set(r["verdict"].split(","))
        if r["verdict"] not in ("valid", "false") and not names <= allowed[r["case"]]:
            raise SystemExit(
                f"judge.jsonl {r['id']}: verdict must be valid, false or defect ids of {r['case']}"
            )
        verdicts[r["id"]] = r["verdict"]
    return verdicts


def score(case, merged, verdicts):
    """What one report found, and its findings that match no defect."""
    found, extra = set(), {s: 0 for s in SEVERITIES}
    unjudged = 0
    for m in merged:
        named, good = set(), False
        for _, f in m["members"]:
            verdict = verdicts.get(finding_id(case["id"], f))
            if verdict is None:
                verdict = auto_verdict(case, f)
                unjudged += verdict in ("unsure", "other")
            if verdict == "valid":
                good = True
            elif verdict not in ("false", "unsure", "other"):
                named |= set(verdict.split(","))
        found |= named
        if not named and not good:
            extra[m["severity"]] += 1
    return {"found": found, "extra": extra, "unjudged": unjudged}


def arms_of(records, repeats):
    """arm -> [(case, unit, {reviewer: record}, lead)] for complete case repeats."""
    by_key = {tuple(r["key"]): r for r in records if r["status"] != "error"}
    second = any(k[2] == "security-second" for k in by_key)
    needed = ["single", *PANEL] + (["security-second"] if second else [])
    case_ids = sorted({k[0] for k in by_key})
    complete = {
        c: [r for r in range(1, repeats + 1) if all((c, r, n) in by_key for n in needed)]
        for c in case_ids
    }
    arms = {"single": [], "panel": []}
    if second:
        arms["panel, second security model"] = []
    for c, reps in complete.items():
        for r in reps:
            arms["single"].append((c, r, {"single": by_key[c, r, "single"]}, "single"))
            panel = {k: by_key[c, r, k] for k in PANEL}
            arms["panel"].append((c, r, panel, LEAD))
            if second:
                other = {**panel, "security": by_key[c, r, "security-second"]}
                arms["panel, second security model"].append((c, r, other, LEAD))
    # Three plain reviews merged: as many calls as the panel, without focus lines.
    if case_ids and all(len(complete[c]) >= 3 for c in case_ids):
        arms["single x3"] = [
            (c, i, {f"single-{r}": by_key[c, r, "single"] for r in reps[i : i + 3]}, None)
            for c, reps in complete.items()
            for i in range(0, len(reps) - 2, 3)
        ]
    missing = len(case_ids) * repeats - sum(map(len, complete.values()))
    return arms, missing


def measure(cases, arms, verdicts):
    """arm -> one row per (case, repeat)."""
    by_id = {c["id"]: c for c in cases}
    table = {}
    for arm, units in arms.items():
        table[arm] = []
        for case_id, _, records, lead in units:
            case = by_id[case_id]
            reports = {k: r["findings"] for k, r in records.items() if r["status"] == "ok"}
            # D6: no report without the lead.
            lost = not reports if lead is None else lead not in reports
            row = score(case, [] if lost else merge(reports), verdicts)
            row.update(
                case=case_id,
                planted=case["defects"],
                lost=lost,
                failed=len(records) - len(reports),
                tokens=sum(r["usage"]["in"] + r["usage"]["out"] for r in records.values()),
                usd=sum(r["usage"]["usd"] for r in records.values()),
                seconds=max(r["seconds"] for r in records.values()),
            )
            table[arm].append(row)
    return table


def rate(rows, group=None):
    planted = found = 0
    for row in rows:
        for d in row["planted"]:
            if group in (None, KINDS[d["kind"]]):
                planted += 1
                found += d["id"] in row["found"]
    return found / planted if planted else 0.0


def gain_interval(a, b, draws=4000):
    """95% interval of rate(b) - rate(a), drawing whole cases (paired bootstrap)."""

    def per_case(rows):
        totals = {}
        for row in rows:
            hit, all_ = totals.get(row["case"], (0, 0))
            hit += sum(d["id"] in row["found"] for d in row["planted"])
            totals[row["case"]] = (hit, all_ + len(row["planted"]))
        return totals

    ta, tb = per_case(a), per_case(b)
    names = sorted(c for c in ta.keys() & tb.keys() if ta[c][1])
    if not names:
        return (0.0, 0.0)
    rng = random.Random(1)
    gains = []
    for _ in range(draws):
        pick = rng.choices(names, k=len(names))
        ra, rb = (sum(t[c][0] for c in pick) / sum(t[c][1] for c in pick) for t in (ta, tb))
        gains.append(rb - ra)
    gains.sort()
    return gains[int(draws * 0.025)], gains[int(draws * 0.975) - 1]


def render(table, missing):
    out = ["| | " + " | ".join(table) + " |", "|---|" + "---|" * len(table)]

    def line(name, value):
        cells = [value(rows) if rows else "-" for rows in table.values()]
        out.append(f"| {name} | " + " | ".join(cells) + " |")

    def mean(rows, value):
        return sum(value(r) for r in rows) / len(rows)

    line("reviews scored", lambda rows: str(len(rows)))
    line("planted defects found", lambda rows: f"{rate(rows):.0%}")
    for group in PANEL:
        line(f"- {group}", lambda rows, g=group: f"{rate(rows, g):.0%}")
    line(
        "critical or major false alarms per diff",
        lambda rows: f"{mean(rows, lambda r: r['extra']['critical'] + r['extra']['major']):.2f}",
    )
    line("minor extras per diff", lambda rows: f"{mean(rows, lambda r: r['extra']['minor']):.2f}")

    def clean(rows):
        rows = [r for r in rows if not r["planted"]]
        bad = sum(r["extra"]["critical"] + r["extra"]["major"] > 0 for r in rows)
        return f"{bad} of {len(rows)}"

    line("clean diffs with such a false alarm", clean)
    line("reviewers without a usable report", lambda rows: str(sum(r["failed"] for r in rows)))
    line("reviews lost with them", lambda rows: str(sum(r["lost"] for r in rows)))
    line("tokens per diff", lambda rows: f"{mean(rows, lambda r: r['tokens']):,.0f}")
    line("cost per diff", lambda rows: f"${mean(rows, lambda r: r['usd']):.4f}")
    line("time per diff, reviewers in parallel", lambda rows: f"{mean(rows, lambda r: r['seconds']):.0f} s")

    out.append("")
    for a, b in (
        ("single", "panel"),
        ("single x3", "panel"),
        ("panel", "panel, second security model"),
    ):
        if table.get(a) and table.get(b):
            low, high = gain_interval(table[a], table[b])
            gain = rate(table[b]) - rate(table[a])
            out.append(
                f"- {b} against {a}: {gain * 100:+.0f} points found"
                f" (95% interval {low * 100:+.0f} to {high * 100:+.0f})"
            )
    unjudged = sum(r["unjudged"] for rows in table.values() for r in rows)
    if unjudged:
        out.append(f"- {unjudged} findings count as misses or false alarms without a verdict; judge them first")
    if missing:
        out.append(f"- {missing} case repeats are incomplete and left out of every column")
    return "\n".join(out)


def report(cases, out):
    records = read_jsonl(Path(out) / "calls.jsonl")
    repeats = max((r["key"][1] for r in records), default=0)
    known = {c["id"] for c in cases}
    arms, missing = arms_of([r for r in records if r["key"][0] in known], repeats)
    if not arms["single"]:
        raise SystemExit("no complete case repeat yet")
    return render(measure(cases, arms, read_verdicts(cases, out)), missing)


# --- commands --------------------------------------------------------------


def estimate(config, cases, output_tokens):
    expected = worst = 0.0
    tokens_in = 0
    calls = list(planned_calls(config, cases, load_prompts()))
    for c in calls:
        chars = sum(len(m["content"]) for m in c["messages"])
        tokens_in += chars / 4
        expected += price(c["model"], chars / 4, output_tokens)
        worst += ceiling(c["model"], c["messages"])
    return (
        f"{len(calls)} calls, about {tokens_in:,.0f} input tokens (4 characters per token)\n"
        f"about ${expected:.2f} if a reply averages {output_tokens} tokens, a guess to replace"
        f" with the numbers of a small run\n"
        f"${worst:.2f} if every reply uses max_output_tokens, before corrections and retries\n"
        f"limit: ${config['max_cost_usd']:.2f}"
    )


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("check", help="validate the cases and run their proofs")
    p = sub.add_parser("show", help="print what a reviewer is sent")
    p.add_argument("case")
    p.add_argument("reviewer", choices=["single", *PANEL])
    for name, text in (("estimate", "calls and cost, no request"), ("run", "make the paid calls")):
        p = sub.add_parser(name, help=text)
        p.add_argument("--config", default=HERE / "run.toml")
        p.add_argument("--case", action="append", help="only this case; repeatable")
        if name == "run":
            p.add_argument("results")
        else:
            p.add_argument("--output-tokens", type=int, default=2000)
    p = sub.add_parser("judge", help="list the findings for blind verdicts")
    p.add_argument("results")
    p = sub.add_parser("report", help="compare the arms")
    p.add_argument("results")
    args = parser.parse_args(argv)

    cases = load_cases(getattr(args, "case", None) if args.command in ("estimate", "run") else None)
    if args.command == "check":
        problems = [f"{c['id']}: {p}" for c in cases for p in check_case(c)]
        defects = [KINDS.get(d["kind"]) for c in cases for d in c["defects"]]
        print("\n".join(problems) or "ok")
        print(
            f"{len(cases)} cases, {sum(not c['defects'] for c in cases)} clean, {len(defects)} defects: "
            + ", ".join(f"{defects.count(g)} {g}" for g in PANEL)
        )
        return 1 if problems else 0
    if args.command == "show":
        case = next((c for c in cases if c["id"] == args.case), None)
        if case is None:
            raise SystemExit(f"unknown case {args.case}")
        for m in messages_for(load_prompts(), case, args.reviewer):
            print(f"===== {m['role']} =====\n{m['content']}\n")
    elif args.command == "estimate":
        print(estimate(load_config(args.config), cases, args.output_tokens))
    elif args.command == "run":
        run(load_config(args.config), cases, args.results)
    elif args.command == "judge":
        rows = write_judge(cases, args.results)
        open_ = [r for r in rows if not r["verdict"] and r["auto"] in ("unsure", "other")]
        print(f"{len(rows)} findings in {Path(args.results) / 'judge.jsonl'}, {len(open_)} need a verdict")
    elif args.command == "report":
        print(report(cases, args.results))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except CaseError as e:
        sys.exit(str(e))
