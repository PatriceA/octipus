#!/usr/bin/env python3
"""Phase 6 soak (plan item 2e2e9836, absorbs 6a 0b9e0010): Node vs Rust on a copy of a real database.

D7: the source is a pg_dump of the local Octipus database. This script never connects to a live
database: it takes the dump as a file, restores it into a throwaway pgvector:pg18 container it
labels and removes, and clones one database per backend from that restore.

Each backend runs as the only backend, inside bubblewrap with no network (``--unshare-net``), the
home directory, /run (docker socket) and /tmp hidden. It reaches its database through the
container's unix socket. A workload driver runs in the same sandbox and replays every
contract GET operation in rounds for the soak period while the backend's own schedulers run.

The vault master key is NOT the live one: vault ciphertext stays undecryptable for both backends,
so no stored credential is usable and no provider, channel or mail account can be reached even
if the sandbox leaked. Both backends see the same conditions, so the comparison stays fair.

Usage (from the repository root):
  conformance/scripts/node-reference.sh                            # prepare the Node peer
  conformance/soak/soak.py run --dump FILE --minutes 30 --out DIR     # both backends, concurrently
  conformance/soak/soak.py report DIR                                 # rebuild report.json/report.md

Exit status of ``run``/``report``: 0 when the comparison is green (see ``verdict``), 1 otherwise.
Green needs: both drivers completed; the same set of status codes per route on both sides; no
shape or Rust-only 5xx difference; unchanged cost
rows; no route whose Rust p95 latency regresses (``latency_regressions``); and every row-count
delta difference either equal or listed in ``ACCEPTED_ROW_DELTAS`` with the same direction on both
sides. A ``kv_store`` difference is accepted only when its key-prefix breakdown is recorded and
explained (``ACCEPTED_KV_PREFIXES``, ``session:*`` totals equal, and no ``session:`` key that existed
before the soak drifting on one side only).
Output stays in DIR (outside the repository); it holds response metadata, never response bodies.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
NODE_REFERENCE = Path(os.environ.get("OCTIPUS_NODE_REFERENCE", REPO / "conformance/node-reference")).resolve()
IMAGE = "pgvector/pgvector:pg18"
LANE = os.environ.get("OCTIPUS_LANE_ID", "")
PORT = 3999  # inside each sandbox's own network namespace, so both backends can use it
SKIP = re.compile(r"logout|/callback|/oauth/|/authorize")  # GETs with auth side effects
STREAM_TYPES = ("text/event-stream", "application/x-ndjson")
BODY_CAP = 4 << 20


def sh(*args: str, check: bool = True, **kw) -> subprocess.CompletedProcess:
    return subprocess.run(args, check=check, text=True, capture_output=True, **kw)


# ---------------------------------------------------------------- database copy


class Db:
    def __init__(self, name: str, sock: Path):
        self.name, self.sock = name, sock

    def psql(self, db: str, sql: str) -> str:
        return sh("docker", "exec", self.name, "psql", "-U", "octipus", "-d", db, "-v", "ON_ERROR_STOP=1",
                  "-Atc", sql).stdout.strip()

    def url(self, db: str) -> str:
        return f"postgres://octipus:soak@localhost/{db}?host={self.sock}"


def start_db(out: Path, dump: Path) -> Db:
    sock = out / "sock"
    sock.mkdir(parents=True, exist_ok=True)
    sock.chmod(0o777)
    name = f"soak-{out.name}"[:60]
    labels = ["--label", "octipus-rust-test=1"] + (["--label", f"octipus.lane={LANE}"] if LANE else [])
    sh("docker", "run", "-d", "--name", name, *labels, "--network", "none", "-e", "POSTGRES_USER=octipus",
       "-e", "POSTGRES_PASSWORD=soak", "-e", "POSTGRES_DB=soak", "-v", f"{sock}:/var/run/postgresql",
       "-v", f"{dump}:/dump:ro", "--shm-size=1g", IMAGE, "-c", "max_connections=400")
    db = Db(name, sock)
    try:
        restore_db(db, out)
    except BaseException:
        stop_db(name)
        raise
    return db


def restore_db(db: Db, out: Path) -> None:
    name = db.name
    for _ in range(120):
        if sh("docker", "exec", name, "pg_isready", "-U", "octipus", "-d", "soak", check=False).returncode == 0:
            break
        time.sleep(1)
    # The entrypoint restarts the server once after init; wait for the final one.
    time.sleep(3)
    sh("docker", "exec", name, "pg_isready", "-U", "octipus", "-t", "60")
    r = sh("docker", "exec", name, "pg_restore", "-U", "octipus", "-d", "soak", "--no-owner", "--no-privileges",
           "-j", "8", "/dump", check=False)
    (out / "restore.log").write_text(r.stdout + r.stderr)
    if r.returncode != 0:
        raise SystemExit(f"pg_restore exited {r.returncode}; see {out / 'restore.log'}")


def stop_db(name: str) -> None:
    # The server owns its socket files in a sticky directory the host user cannot clean.
    sh("docker", "exec", name, "sh", "-c", "rm -f /var/run/postgresql/.s.PGSQL*", check=False)
    sh("docker", "rm", "-f", "-v", name)


TOKEN_SQL = """insert into api_tokens (user_id, name, token_hash, prefix, scopes)
select id, 'soak', '{hash}', '{prefix}', '{{}}' from users
where is_admin and is_active and coalesce(kind, 'local') = 'local' order by created_at limit 1"""


def clone(db: Db, target: str, token: str) -> None:
    db.psql("postgres", f"create database {target} template soak")
    db.psql(target, TOKEN_SQL.format(hash=hashlib.sha256(token.encode()).hexdigest(), prefix=token[:12]))


METRICS = {
    "cost_log_rows": "select count(*) from cost_log",
    "cost_total": "select coalesce(sum(total_cost::numeric), 0) from cost_log",
    "cost_tokens": "select coalesce(sum(input_tokens + output_tokens), 0) from cost_log",
}


# Row-count deltas that may differ between the copies, with the reason. A listed table still fails
# when one side moves and the other does not, or they move in opposite directions: that is how the
# missing Rust context_turns writer (+3 against 0) showed up.
ACCEPTED_ROW_DELTAS = {
    "agent_events": "retention sweep; the total removed depends on when each copy's sweep ran",
    "agents": "retention sweep of finished agents; timing-dependent",
    "audit_log": "retention sweep plus per-round audit rows; timing-dependent",
    "messages": "retention sweep; timing-dependent",
    "context_turns": "one row per scheduled agent run; run count depends on rounds completed",
    "swarm_nodes": "one row per scheduled agent run; run count depends on rounds completed",
    "trajectory_runs": "one row per scheduled agent run; run count depends on rounds completed",
    "notifications": "written by scheduled agent runs; run count depends on rounds completed",
    "kv_store": "accepted only when the key-prefix breakdown explains it (see ACCEPTED_KV_PREFIXES)",
}
# kv_store prefixes Node persists as caches and Rust keeps in memory: no HTTP-observable effect.
ACCEPTED_KV_PREFIXES = ("health:provider", "model:", "settings:mcp.servers", "usage:user")
# Route-level latency: Rust regresses when its p95 exceeds both 2x and Node's p95 + 100 ms,
# for routes with enough samples on both sides.
LATENCY_MIN_SAMPLES = 20
LATENCY_RATIO = 2.0
LATENCY_SLACK_MS = 100


def measure(db: Db, target: str) -> dict:
    m = {k: db.psql(target, q) for k, q in METRICS.items()}
    jobs = db.psql(target, "select coalesce(json_object_agg(s, n), '{}') from "
                           "(select kind || ':' || status s, count(*) n from background_jobs group by 1) x")
    m["jobs"] = json.loads(jobs)
    rows = db.psql(target, "select json_object_agg(table_name, (xpath('/row/c/text()', query_to_xml("
                           "format('select count(*) c from public.%I', table_name), false, true, '')))[1]::text::bigint) "
                           "from information_schema.tables where table_schema = 'public' and table_type = 'BASE TABLE'")
    m["rows"] = json.loads(rows or "{}")
    # Key prefixes only (up to the second `:`), never values: attributes kv_store deltas.
    kv = db.psql(target, "select coalesce(json_object_agg(p, n), '{}') from (select "
                         "array_to_string((string_to_array(key, ':'))[1:2], ':') p, count(*) n "
                         "from kv_store group by 1) x")
    m["kv"] = json.loads(kv or "{}")
    return m


# ---------------------------------------------------------------- sandboxed backend + driver


def get_ops() -> list[str]:
    spec = json.loads((REPO / "contract" / "openapi.json").read_text())
    return sorted(p for p, v in spec["paths"].items() if "get" in v and not SKIP.search(p))


def sandbox_cmd(out: Path, node_bin: Path, kind: str) -> list[str]:
    home = Path.home()
    cmd = ["bwrap", "--die-with-parent", "--unshare-net", "--unshare-pid", "--unshare-ipc",
           "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc",
           "--tmpfs", "/run", "--tmpfs", "/tmp", "--tmpfs", str(home)]
    mounts = {REPO}
    if kind == "node":
        mounts.update((NODE_REFERENCE, (NODE_REFERENCE / "node_modules").resolve(), node_bin.parent))
    for p in sorted(mounts):
        cmd += ["--ro-bind", str(p), str(p)]
    return cmd + ["--bind", str(out), str(out)]


def run_backend(kind: str, db: Db, target: str, token: str, minutes: float, out: Path, ops: list[str]) -> subprocess.Popen:
    work = out / kind
    for d in ("home", "workspace", "data", "documents"):
        (work / d).mkdir(parents=True, exist_ok=True)
    (work / "empty.env").write_text("")
    node_bin = Path(shutil.which("node") or "/usr/bin/node")
    env = {
        "PATH": f"{node_bin.parent}:/usr/local/bin:/usr/bin:/bin",
        "LANG": "C.UTF-8", "TZ": "UTC", "HOME": str(work / "home"), "ENV_FILE": str(work / "empty.env"),
        "NODE_ENV": "production", "LOG_LEVEL": "info",
        "STORAGE_MODE": "external", "DATABASE_URL": db.url(target),
        "API_HOST": "127.0.0.1", "API_PORT": str(PORT),
        "DATA_DIR": str(work / "data"), "WORKSPACE_PATH": str(work / "workspace"),
        "DOCUMENTS_PATH": str(work / "documents"),
        # Throwaway secrets, identical for both: never the live vault key (module doc).
        "MASTER_KEY": "soak-master-" + "0" * 52, "JWT_SECRET": "soak-jwt-" + "1" * 55,
        "SESSION_SECRET": "soak-session-" + "2" * 51,
        "API_RATE_LIMIT_PER_MINUTE": "1000000", "RATE_LIMIT_MAX": "1000000",
        "OLLAMA_URL": "http://127.0.0.1:9", "LITELLM_URL": "http://127.0.0.1:9/v1",
        "LITELLM_PROXY_URL": "http://127.0.0.1:9/v1", "SEARXNG_URL": "http://127.0.0.1:9",
    }
    if kind == "node":
        cwd = NODE_REFERENCE
        start = [str(cwd / "node_modules/.bin/tsx"), "--import", str(cwd / "scripts/md-loader.mjs"),
                 str(cwd / "src/index.ts")]
    else:
        cwd = REPO
        start = [str(REPO / "rust/target/release/octipus"), "serve"]
    (work / "ops.json").write_text(json.dumps(ops))
    inner = [sys.executable, "-I", str(Path(__file__).resolve()), "inner", "--work", str(work),
             "--token", token, "--minutes", str(minutes), "--", *start]
    with (work / "driver.log").open("w") as log:
        return subprocess.Popen(sandbox_cmd(out, node_bin, kind) + ["--chdir", str(cwd), "--"] + inner,
                                env=env, stdout=log, stderr=subprocess.STDOUT)


def request(token: str, path: str) -> dict:
    t0 = time.monotonic()
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
    try:
        c.request("GET", path, headers={"Authorization": f"Bearer {token}", "Accept": "application/json"})
        r = c.getresponse()
        ctype = r.getheader("content-type", "")
        body = b"" if ctype.startswith(STREAM_TYPES) else r.read(BODY_CAP)
        return {"status": r.status, "ms": round((time.monotonic() - t0) * 1000), "ctype": ctype.split(";")[0],
                "shape": shape(body, ctype), "_body": body}
    except Exception as e:  # noqa: BLE001 - a failed request is a data point, not a crash
        return {"status": 0, "ms": round((time.monotonic() - t0) * 1000), "error": type(e).__name__}
    finally:
        c.close()


def shape(body: bytes, ctype: str) -> str:
    if "json" not in ctype:
        return "-"
    try:
        v = json.loads(body)
    except ValueError:
        return "invalid-json"
    if isinstance(v, dict):
        return "{" + ",".join(sorted(v)) + "}"
    return type(v).__name__


def pick_ids(body: bytes, ctype: str) -> list[str]:
    """Deterministic ids from a list response: the smallest `id`, whatever order the backend used."""
    if "json" not in ctype:
        return []
    try:
        v = json.loads(body)
    except ValueError:
        return []
    if isinstance(v, dict):
        lists = [x for x in v.values() if isinstance(x, list)]
        v = lists[0] if len(lists) == 1 else []
    ids = sorted(str(x["id"]) for x in v if isinstance(x, dict) and isinstance(x.get("id"), (str, int)))
    return ids[:1]


def inner(args: argparse.Namespace) -> int:
    work = Path(args.work)
    ops: list[str] = json.loads((work / "ops.json").read_text())
    log = open(work / "backend.log", "w")
    proc = subprocess.Popen(args.start, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    started = time.monotonic()
    while time.monotonic() - started < 300:
        if proc.poll() is not None:
            print(f"backend exited early: {proc.returncode}", flush=True)
            return 1
        if request(args.token, "/api/health/live")["status"] == 200:
            break
        time.sleep(1)
    else:
        print("backend never became healthy", flush=True)
        proc.kill()
        return 1
    print(f"healthy after {time.monotonic() - started:.1f}s", flush=True)
    results = open(work / "requests.jsonl", "w")
    deadline = time.monotonic() + args.minutes * 60
    rnd = 0
    resolved: dict[str, str] = {}
    while True:
        rnd += 1
        for path in ops:
            concrete = resolve(path, resolved)
            if concrete is None:
                continue
            r = request(args.token, concrete)
            body = r.pop("_body", b"")
            if "{" not in path and r["status"] == 200:
                for i in pick_ids(body, r.get("ctype", "")):
                    resolved.setdefault(path, i)
            results.write(json.dumps({"round": rnd, "op": path, "path": concrete, **r}) + "\n")
        results.flush()
        if time.monotonic() > deadline or proc.poll() is not None:
            break
    alive = proc.poll() is None
    print(f"rounds={rnd} backend_alive={alive}", flush=True)
    (work / "driver.json").write_text(json.dumps({"rounds": rnd, "alive_at_end": alive,
                                                  "exit_during_soak": None if alive else proc.returncode}))
    proc.terminate()
    try:
        proc.wait(30)
    except subprocess.TimeoutExpired:
        proc.kill()
    return 0


def resolve(path: str, resolved: dict[str, str]) -> str | None:
    """`/api/x/{id}` uses the id picked from `/api/x`; other templated paths are skipped."""
    if "{" not in path:
        return path
    head, _, rest = path.partition("{")
    parent = head.rstrip("/")
    if parent not in resolved or "{" in rest.partition("}")[2]:
        return None
    return parent + "/" + resolved[parent] + rest.partition("}")[2]


# ---------------------------------------------------------------- report


LEVEL = re.compile(r'"level"\s*:\s*(\d+|"\w+")|\b(ERROR|WARN|error|warn)\b')


def log_levels(path: Path) -> dict:
    counts = {"error": 0, "warn": 0}
    if not path.exists():
        return counts
    for line in path.read_text(errors="replace").splitlines():
        m = LEVEL.search(line)
        if not m:
            continue
        v = (m.group(1) or m.group(2)).strip('"').lower()
        level = {"50": "error", "60": "error", "40": "warn", "fatal": "error"}.get(v, v)
        if level in counts:
            counts[level] += 1
    return counts


def summarize(work: Path) -> dict:
    by_op: dict[str, dict] = {}
    total = errors = server_errors = 0
    lat: list[int] = []
    path = work / "requests.jsonl"
    for line in path.read_text().splitlines() if path.exists() else []:
        r = json.loads(line)
        total += 1
        lat.append(r["ms"])
        if r["status"] == 0 or r["status"] >= 500:
            server_errors += 1
        if r["status"] == 0 or r["status"] >= 400:
            errors += 1
        o = by_op.setdefault(r["op"], {"statuses": {}, "shapes": set(), "ms": []})
        o["ms"].append(r["ms"])
        o["statuses"][str(r["status"])] = o["statuses"].get(str(r["status"]), 0) + 1
        o["shapes"].add(r.get("shape", "-"))
    lat.sort()
    driver = json.loads((work / "driver.json").read_text()) if (work / "driver.json").exists() else {}
    return {
        "driver": driver, "requests": total,
        "error_rate": round(errors / total, 4) if total else None,
        "server_error_rate": round(server_errors / total, 4) if total else None,
        "p50_ms": lat[len(lat) // 2] if lat else None, "p95_ms": lat[int(len(lat) * 0.95)] if lat else None,
        "log_levels": log_levels(work / "backend.log"),
        "ops": {k: {"statuses": v["statuses"], "shapes": sorted(v["shapes"]), **pct(v["ms"])}
                for k, v in by_op.items()},
    }


def pct(ms: list[int]) -> dict:
    ms = sorted(ms)
    return {"n": len(ms), "p50_ms": ms[len(ms) // 2], "p95_ms": ms[int(len(ms) * 0.95)]} if ms else {"n": 0}


def latency_regressions(n_ops: dict, r_ops: dict) -> list[dict]:
    out = []
    for op in sorted(set(n_ops) & set(r_ops)):
        a, b = n_ops[op], r_ops[op]
        if min(a["n"], b["n"]) < LATENCY_MIN_SAMPLES:
            continue
        if b["p95_ms"] > max(a["p95_ms"] * LATENCY_RATIO, a["p95_ms"] + LATENCY_SLACK_MS):
            out.append({"op": op, "node_p95_ms": a["p95_ms"], "rust_p95_ms": b["p95_ms"], "n": [a["n"], b["n"]]})
    return out


def unexplained_kv(kv: dict, before: dict) -> dict:
    # New session keys are random per side and may offset; a key present before the soak may not drift.
    sessions = [v for p, v in kv.items() if p.startswith("session:")]
    bad = {p: v for p, v in kv.items()
           if (p.startswith("session:") and p in before)
           or not p.startswith("session:")
           and not (p.startswith(ACCEPTED_KV_PREFIXES) and v["rust_delta"] == 0 and v["node_delta"] > 0)}
    if sum(v["node_delta"] for v in sessions) != sum(v["rust_delta"] for v in sessions):
        bad["session:*"] = {"node_delta": sum(v["node_delta"] for v in sessions),
                            "rust_delta": sum(v["rust_delta"] for v in sessions)}
    return bad


def unexpected_rows(rows: dict, kv: dict, kv_recorded: bool, kv_before: dict) -> dict:
    bad = {}
    for t, v in rows.items():
        dn, dr = v["node_delta"], v["rust_delta"]
        if t not in ACCEPTED_ROW_DELTAS or (dn > 0) != (dr > 0) or (dn < 0) != (dr < 0):
            bad[t] = v
        elif t == "kv_store":
            prefix_difference = sum(p["node_delta"] - p["rust_delta"] for p in kv.values())
            if not kv_recorded:
                bad[t] = {**v, "kv_unexplained": "no key-prefix record"}
            elif unexplained := unexplained_kv(kv, kv_before):
                bad[t] = {**v, "kv_unexplained": unexplained}
            elif prefix_difference != dn - dr:
                bad[t] = {**v, "kv_unexplained": "key-prefix difference does not match row difference",
                          "kv_prefix_difference": prefix_difference}
    # Equal kv_store row totals can hide prefix drift that offsets between keys.
    if "kv_store" not in rows and kv and (unexplained := unexplained_kv(kv, kv_before)):
        bad["kv_store"] = {"node_delta": 0, "rust_delta": 0, "kv_unexplained": unexplained}
    return bad


def compare(out: Path) -> dict:
    meta = json.loads((out / "meta.json").read_text())
    s = {k: summarize(out / k) for k in ("node", "rust")}
    n_ops, r_ops = s["node"]["ops"], s["rust"]["ops"]
    status_diffs, shape_diffs = [], []
    for op in sorted(set(n_ops) | set(r_ops)):
        a, b = n_ops.get(op), r_ops.get(op)
        if not a or not b:
            status_diffs.append({"op": op, "node": a and a["statuses"], "rust": b and b["statuses"]})
            continue
        # Any status code seen on one side only counts, not just a different majority code.
        if set(a["statuses"]) != set(b["statuses"]):
            status_diffs.append({"op": op, "node": a["statuses"], "rust": b["statuses"]})
        elif a["shapes"] != b["shapes"]:
            shape_diffs.append({"op": op, "node": a["shapes"], "rust": b["shapes"]})
    rust_5xx = sorted(op for op, v in r_ops.items() if any(int(c) >= 500 or c == "0" for c in v["statuses"])
                      and not any(int(c) >= 500 or c == "0" for c in n_ops.get(op, {}).get("statuses", {})))
    cost = {k: {"before": meta["before"][k], "node": meta["after"]["node"].get(k), "rust": meta["after"]["rust"].get(k)}
            for k in METRICS}
    rows = {}
    for t in sorted(set(meta["after"]["node"].get("rows", {})) | set(meta["after"]["rust"].get("rows", {}))):
        b0 = meta["before"].get("rows", {}).get(t, 0)
        dn = meta["after"]["node"]["rows"].get(t, 0) - b0
        dr = meta["after"]["rust"]["rows"].get(t, 0) - b0
        if dn != dr:
            rows[t] = {"node_delta": dn, "rust_delta": dr}
    kv = {}
    kv_before = meta["before"].get("kv", {})
    for p in sorted(set(meta["after"]["node"].get("kv", {})) | set(meta["after"]["rust"].get("kv", {}))):
        dn = meta["after"]["node"].get("kv", {}).get(p, 0) - kv_before.get(p, 0)
        dr = meta["after"]["rust"].get("kv", {}).get(p, 0) - kv_before.get(p, 0)
        if dn != dr:
            kv[p] = {"node_delta": dn, "rust_delta": dr}
    completed = all(
        meta["driver_exits"].get(kind) == 0
        and result["driver"].get("alive_at_end") is True
        and result["requests"] > 0
        for kind, result in s.items()
    )
    kv_recorded = all("kv" in m for m in (meta["before"], meta["after"]["node"], meta["after"]["rust"]))
    bad_rows = unexpected_rows(rows, kv, kv_recorded, kv_before)
    slow = latency_regressions(n_ops, r_ops)
    green = (completed and not status_diffs and not rust_5xx and not shape_diffs and not bad_rows and not slow
             and all(v["node"] == v["rust"] == v["before"] for v in cost.values()))
    return {"meta": {k: v for k, v in meta.items() if k not in ("before", "after")}, "verdict": "green" if green else "red",
            "summary": {k: {kk: vv for kk, vv in v.items() if kk != "ops"} for k, v in s.items()},
            "ops_compared": len(set(n_ops) & set(r_ops)), "status_diffs": status_diffs, "rust_only_5xx": rust_5xx,
            "shape_diffs": shape_diffs, "costs": cost, "row_delta_diffs": rows,
            "kv_prefix_delta_diffs": kv, "unexpected_row_deltas": bad_rows, "latency_regressions": slow,
            "latency_by_op": {op: {"node": {k: n_ops[op][k] for k in ("n", "p50_ms", "p95_ms") if k in n_ops[op]},
                                   "rust": {k: r_ops[op][k] for k in ("n", "p50_ms", "p95_ms") if k in r_ops[op]}}
                              for op in sorted(set(n_ops) & set(r_ops))},
            "jobs": {"before": meta["before"]["jobs"], "node": meta["after"]["node"]["jobs"],
                     "rust": meta["after"]["rust"]["jobs"]}}


def report(out: Path) -> int:
    rep = compare(out)
    (out / "report.json").write_text(json.dumps(rep, indent=1, sort_keys=True) + "\n")
    print(json.dumps({k: rep[k] for k in ("verdict", "ops_compared", "summary")}, indent=1))
    print(f"status_diffs={len(rep['status_diffs'])} rust_only_5xx={len(rep['rust_only_5xx'])} "
          f"shape_diffs={len(rep['shape_diffs'])} row_delta_diffs={len(rep['row_delta_diffs'])} "
          f"unexpected_row_deltas={len(rep['unexpected_row_deltas'])} "
          f"latency_regressions={len(rep['latency_regressions'])}")
    return 0 if rep["verdict"] == "green" else 1


def run(args: argparse.Namespace) -> int:
    out = Path(args.out).resolve()
    if REPO in out.parents or out == REPO:
        raise SystemExit("--out must be outside the repository (the soak output describes personal data)")
    if not (REPO / "rust/target/release/octipus").exists():
        raise SystemExit("rust/target/release/octipus missing: cargo build --release --bin octipus (in rust/)")
    if not (NODE_REFERENCE / "node_modules/.bin/tsx").is_file() or not (NODE_REFERENCE / "src/index.ts").is_file():
        raise SystemExit("Node reference missing: run conformance/scripts/node-reference.sh")
    out.mkdir(parents=True, exist_ok=True)
    procs: dict[str, subprocess.Popen] = {}
    db = start_db(out, Path(args.dump).resolve())
    try:
        token = "octi_" + secrets.token_urlsafe(32)
        for t in ("soak_node", "soak_rust"):
            clone(db, t, token)
        before = measure(db, "soak_node")
        ops = get_ops()
        started = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        for kind in ("node", "rust"):
            procs[kind] = run_backend(kind, db, f"soak_{kind}", token, args.minutes, out, ops)
        codes = {k: p.wait() for k, p in procs.items()}
        after = {k: measure(db, f"soak_{k}") for k in ("node", "rust")}
        commit = sh("git", "-C", str(REPO), "rev-parse", "HEAD").stdout.strip()
        (out / "meta.json").write_text(json.dumps({
            "run_id": out.name, "commit": commit, "started": started, "minutes": args.minutes,
            "dump_sha256_prefix": args.dump_sha[:16] if args.dump_sha else None,
            "driver_exits": codes, "contract_get_ops": len(ops), "before": before, "after": after}, indent=1))
    finally:
        for proc in procs.values():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(30)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
        if not args.keep_db:
            stop_db(db.name)
    return report(out)


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--dump", required=True)
    r.add_argument("--dump-sha", default="")
    r.add_argument("--minutes", type=float, default=30)
    r.add_argument("--out", required=True)
    r.add_argument("--keep-db", action="store_true")
    rp = sub.add_parser("report")
    rp.add_argument("out")
    i = sub.add_parser("inner")
    i.add_argument("--work", required=True)
    i.add_argument("--token", required=True)
    i.add_argument("--minutes", type=float, required=True)
    i.add_argument("start", nargs="+")
    a = p.parse_args()
    if a.cmd == "run":
        return run(a)
    if a.cmd == "report":
        return report(Path(a.out))
    return inner(a)


if __name__ == "__main__":
    sys.exit(main())
