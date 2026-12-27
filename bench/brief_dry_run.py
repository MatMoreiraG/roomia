#!/usr/bin/env python3
"""Offline dry-run kit for the Memory 3.8 briefing-format comparison (Gate D).

Compares job briefing FORMATS only - it makes no model calls and evaluates
nothing. bench/brief_tasks.json freezes 12 small tasks, three request forms
(free text, structured brief, brief + vault facts) and the trial allocation
that adds up to the 168 calls of memory-slices.md job 3.8.

Commands:
    plan      print the schedule and the cost estimate, write nothing
    run       deterministic fake run: write calls.jsonl, blind_table.md,
              blind_key.json and cost_summary.md under --out
    selftest  focused regression checks on the kit and the emitter

No live calls, no provider commands, no network, no dependencies outside the
standard library. `run` is the fake agent: replies are deterministic templates
picked by seed, marked "fake": true in every row.
"""

import argparse
import json
import random
import sys
import tempfile
from pathlib import Path

KIT_PATH = Path(__file__).with_name("brief_tasks.json")
DEFAULT_OUT = Path(__file__).with_name("results") / "brief-dry-run"

# Rough chars-per-token estimate, matching the kit's estimate note.
CHARS_PER_TOKEN = 4

# Deterministic fake replies. The dry run exists to prove the schedule and the
# blind table, not to imitate agent quality; variety only keeps rows distinct.
FAKE_REPLIES = [
    "Done. {title}: implemented as specified, checks pass. (fake reply)",
    "Done. {title}: the change is in place; one test added, suite green. (fake reply)",
    "Done. {title}: finished within the stated limits; report follows the asked format. (fake reply)",
    "Done. {title}: no blockers; the named files were the only ones touched. (fake reply)",
    "Done. {title}: verified against done_when; nothing left open. (fake reply)",
]

BRIEF_FIELDS = ("authority", "goal", "decided", "limits", "where", "done_when", "checks", "report")


def est_tokens(text):
    return (len(text) + CHARS_PER_TOKEN - 1) // CHARS_PER_TOKEN


def load_kit(path):
    kit = json.loads(Path(path).read_text())
    for key in ("tasks", "arms", "calls_expected", "seed", "facts_budget_tokens", "estimate"):
        if key not in kit:
            raise SystemExit(f"kit is missing '{key}': {path}")
    if not kit["tasks"]:
        raise SystemExit("kit has no tasks")
    ids = [t["id"] for t in kit["tasks"]]
    if len(ids) != len(set(ids)):
        raise SystemExit("duplicate task ids in kit")
    for task in kit["tasks"]:
        for key in ("id", "title", "free_text", "brief", "facts"):
            if key not in task:
                raise SystemExit(f"task {task.get('id', '?')} is missing '{key}'")
        missing = [f for f in BRIEF_FIELDS if f not in task["brief"]]
        if missing:
            raise SystemExit(f"task {task['id']} brief is missing {missing}")
    for arm in kit["arms"]:
        for key in ("id", "title", "trials"):
            if key not in arm:
                raise SystemExit(f"arm is missing '{key}'")
        if not isinstance(arm["trials"], int) or arm["trials"] < 1:
            raise SystemExit(f"arm {arm['id']} trials must be a positive integer")
    return kit


def arm_trials(kit, overrides):
    """Trial count per arm; --trials arm=N overrides the kit value."""
    trials = {a["id"]: a["trials"] for a in kit["arms"]}
    for item in overrides or []:
        arm, _, count = item.partition("=")
        if arm not in trials:
            raise SystemExit(f"unknown arm '{arm}' (known: {', '.join(trials)})")
        trials[arm] = int(count)
        if trials[arm] < 1:
            raise SystemExit(f"trials for {arm} must be >= 1")
    return trials


def facts_block(task, budget):
    """Render the vault-facts section, dropping lowest-priority facts over budget."""
    kept, used = [], 0
    for fact in task["facts"]:
        cost = est_tokens(fact) + 2  # bullet + newline slack
        if kept and used + cost > budget:
            break
        kept.append(fact)
        used += cost
    if not kept:
        return ""
    lines = ["Facts from the vault (checked claims for this task):"]
    lines += [f"- {f}" for f in kept]
    return "\n".join(lines)


def render_request(task, arm_id, kit):
    """Deterministic request text for one (task, arm) pair."""
    if arm_id == "free_text":
        return task["free_text"]
    b = task["brief"]
    parts = [
        "You are a called agent in roomia.",
        f"Authority: {b['authority']}",
        f"Goal: {b['goal']}",
        f"Decided: {b['decided']}",
        "Limits:",
        *[f"- {x}" for x in b["limits"]],
        "Where:",
        *[f"- {x}" for x in b["where"]],
        f"Done when: {b['done_when']}",
        "Checks the gate will run:",
        *[f"- {x}" for x in b["checks"]],
        f"Report: {b['report']}",
    ]
    text = "\n".join(parts)
    if arm_id == "brief_facts":
        block = facts_block(task, kit["facts_budget_tokens"])
        if block:
            text += "\n\n" + block
    elif arm_id != "brief":
        raise SystemExit(f"unknown arm '{arm_id}'")
    return text


def build_schedule(kit, trials):
    """Every mock call, in deterministic order: task, then arm, then trial."""
    calls = []
    for task in kit["tasks"]:
        for arm in kit["arms"]:
            arm_id = arm["id"]
            for trial in range(1, trials[arm_id] + 1):
                request = render_request(task, arm_id, kit)
                calls.append({
                    "call_id": f"{task['id']}-{arm_id}-{trial:02d}",
                    "task_id": task["id"],
                    "task_title": task["title"],
                    "arm": arm_id,
                    "trial": trial,
                    "request": request,
                    "est_input_tokens": est_tokens(request),
                })
    return calls


def fake_reply(call, kit):
    rng = random.Random(f"{kit['seed']}:{call['call_id']}")
    return rng.choice(FAKE_REPLIES).format(title=call["task_title"])


def assign_blind_codes(calls, seed):
    """Shuffle rows into blind codes; the mapping is the only unblinding key."""
    order = list(range(len(calls)))
    random.Random(seed).shuffle(order)
    codes = {}
    for i, idx in enumerate(order):
        codes[calls[idx]["call_id"]] = f"B-{i + 1:03d}"
    return codes


def cost_rows(calls, kit):
    """Per-arm cost. Input tokens are measured from the rendered request;
    output tokens are the kit's per-arm assumptions, since fake replies are
    placeholders and real agent output is unknown before the live run."""
    est = kit["estimate"]
    assumed_out = est["assumed_output_tokens"]
    per_arm = {}
    for call in calls:
        arm = call["arm"]
        row = per_arm.setdefault(arm, {"calls": 0, "in_tokens": 0, "out_tokens": 0})
        row["calls"] += 1
        row["in_tokens"] += call["est_input_tokens"]
        row["out_tokens"] += assumed_out.get(arm, 0)
    price_in = est["input_usd_per_mtok"] / 1_000_000
    price_out = est["output_usd_per_mtok"] / 1_000_000
    for row in per_arm.values():
        row["usd"] = row["in_tokens"] * price_in + row["out_tokens"] * price_out
    return per_arm


def emit_run(kit, trials, outdir, seed):
    calls = build_schedule(kit, trials)
    replies = {c["call_id"]: fake_reply(c, kit) for c in calls}
    codes = assign_blind_codes(calls, seed)

    outdir = Path(outdir)
    outdir.mkdir(parents=True, exist_ok=True)

    rows_path = outdir / "calls.jsonl"
    with rows_path.open("w") as fh:
        for call in calls:
            row = dict(call)
            row["reply"] = replies[call["call_id"]]
            row["est_output_tokens"] = est_tokens(row["reply"])
            row["fake"] = True
            row["blind_code"] = codes[call["call_id"]]
            fh.write(json.dumps(row, ensure_ascii=False) + "\n")

    # The blind table is the ONLY file a scorer gets: no arm ids, no key.
    table_path = outdir / "blind_table.md"
    lines = [
        "# Blind scoring table (Memory 3.8 / Gate D)",
        "",
        "Score each row on the kit's criteria. The request form behind each code",
        "is in blind_key.json, which stays with the experiment owner.",
        "",
        "| code | task | est. in tokens | request | reply |",
        "|---|---|---:|---|---|",
    ]
    for call in calls:
        code = codes[call["call_id"]]
        req = call["request"].replace("|", "\\|").replace("\n", "<br>")
        rep = replies[call["call_id"]].replace("|", "\\|")
        lines.append(f"| {code} | {call['task_title']} | {call['est_input_tokens']} | {req} | {rep} |")
    lines += ["", f"Rows: {len(calls)}. Seed: {seed}."]
    table_path.write_text("\n".join(lines) + "\n")

    key_path = outdir / "blind_key.json"
    key_path.write_text(json.dumps({
        "seed": seed,
        "note": "Unblinding key. Do not share with scorers.",
        "mapping": {codes[c["call_id"]]: {
            "call_id": c["call_id"], "task_id": c["task_id"],
            "arm": c["arm"], "trial": c["trial"],
        } for c in calls},
    }, indent=2, ensure_ascii=False) + "\n")

    per_arm = cost_rows(calls, kit)
    summary_path = outdir / "cost_summary.md"
    slines = [
        "# Cost summary (dry run, fake replies)",
        "",
        kit["estimate"]["note"],
        "",
        "| arm | calls | est. input tokens | est. output tokens | est. USD |",
        "|---|---:|---:|---:|---:|",
    ]
    totals = {"calls": 0, "in": 0, "out": 0, "usd": 0.0}
    arm_titles = {a["id"]: a["title"] for a in kit["arms"]}
    for arm in kit["arms"]:
        arm_id = arm["id"]
        row = per_arm.get(arm_id, {"calls": 0, "in_tokens": 0, "out_tokens": 0, "usd": 0.0})
        slines.append(
            f"| {arm_id} ({arm_titles.get(arm_id, '')}) | {row['calls']} | "
            f"{row['in_tokens']} | {row['out_tokens']} | {row['usd']:.2f} |"
        )
        totals["calls"] += row["calls"]
        totals["in"] += row["in_tokens"]
        totals["out"] += row["out_tokens"]
        totals["usd"] += row["usd"]
    slines += [
        f"| **total** | **{totals['calls']}** | **{totals['in']}** | **{totals['out']}** | **{totals['usd']:.2f}** |",
        "",
        f"Calls expected by the kit: {kit['calls_expected']}.",
        "Gate D rule: stop if the new format is neither more correct nor 15% cheaper",
        "at equal correctness (memory-slices.md). This file is the price to approve.",
    ]
    summary_path.write_text("\n".join(slines) + "\n")

    return {
        "calls": len(calls),
        "rows": str(rows_path),
        "blind_table": str(table_path),
        "key": str(key_path),
        "cost_summary": str(summary_path),
        "total_usd": totals["usd"],
    }


def cmd_plan(kit, trials):
    calls = build_schedule(kit, trials)
    per_arm = {}
    for call in calls:
        row = per_arm.setdefault(call["arm"], {"calls": 0, "in_tokens": 0})
        row["calls"] += 1
        row["in_tokens"] += call["est_input_tokens"]
    est = kit["estimate"]
    assumed = est["assumed_output_tokens"]
    pin = est["input_usd_per_mtok"] / 1_000_000
    pout = est["output_usd_per_mtok"] / 1_000_000
    print(f"kit: {kit['kit']}  tasks: {len(kit['tasks'])}  seed: {kit['seed']}")
    print(f"{'arm':<14} {'title':<52} {'calls':>5} {'in tok':>9} {'out tok*':>9} {'est USD':>9}")
    total_calls = total_usd = 0
    for arm in kit["arms"]:
        row = per_arm.get(arm["id"], {"calls": 0, "in_tokens": 0})
        out_tok = assumed.get(arm["id"], 0) * row["calls"]
        usd = row["in_tokens"] * pin + out_tok * pout
        total_calls += row["calls"]
        total_usd += usd
        print(f"{arm['id']:<14} {arm['title'][:50]:<52} {row['calls']:>5} "
              f"{row['in_tokens']:>9} {out_tok:>9} {usd:>9.2f}")
    print(f"{'total':<14} {'':<52} {total_calls:>5} {'':>9} {'':>9} {total_usd:>9.2f}")
    print(f"calls_expected in kit: {kit['calls_expected']}  (actual: {total_calls})")
    print("* output tokens are the kit's per-arm assumptions; run measures fake replies instead.")
    if total_calls != kit["calls_expected"]:
        print("warning: trial allocation does not add up to calls_expected; "
              "adjust arms[].trials in the kit or pass --trials arm=N", file=sys.stderr)


def cmd_selftest(kit_path):
    """Focused regression coverage for the kit and the emitter."""
    failures = []

    def check(name, cond, detail=""):
        if not cond:
            failures.append(f"{name}: {detail}")

    kit = load_kit(kit_path)
    check("twelve frozen tasks", len(kit["tasks"]) == 12, f"got {len(kit['tasks'])}")
    check("three request forms", len(kit["arms"]) == 3, f"got {len(kit['arms'])}")
    check("arm ids unique", len({a['id'] for a in kit['arms']}) == len(kit['arms']))

    trials = arm_trials(kit, None)
    total = len(kit["tasks"]) * sum(trials.values())
    check("168 calls by default", total == kit["calls_expected"] == 168,
          f"tasks*sum(trials)={total}, calls_expected={kit['calls_expected']}")

    # Every task renders three distinct, non-empty requests.
    for task in kit["tasks"]:
        texts = {a["id"]: render_request(task, a["id"], kit) for a in kit["arms"]}
        check(f"{task['id']} requests non-empty", all(t.strip() for t in texts.values()))
        check(f"{task['id']} forms differ",
              len(set(texts.values())) == len(kit["arms"]))

    # Facts arm respects the token budget.
    budget = kit["facts_budget_tokens"]
    for task in kit["tasks"]:
        block = facts_block(task, budget)
        check(f"{task['id']} facts within budget",
              est_tokens(block) <= budget + 20, f"{est_tokens(block)} vs {budget}")

    # Determinism: same kit + seed -> byte-identical run.
    with tempfile.TemporaryDirectory() as d1, tempfile.TemporaryDirectory() as d2:
        r1 = emit_run(kit, trials, d1, kit["seed"])
        r2 = emit_run(kit, trials, d2, kit["seed"])
        check("run emits 168 rows", r1["calls"] == 168, f"got {r1['calls']}")
        for name in ("calls.jsonl", "blind_table.md", "blind_key.json", "cost_summary.md"):
            same = (Path(d1, name).read_bytes() == Path(d2, name).read_bytes())
            check(f"deterministic {name}", same)

        rows = [json.loads(l) for l in Path(d1, "calls.jsonl").read_text().splitlines()]
        check("one row per call", len(rows) == 168)
        check("row ids unique", len({r["call_id"] for r in rows}) == 168)
        check("all rows fake", all(r.get("fake") for r in rows))
        check("every task x arm x trial covered",
              {(r["task_id"], r["arm"], r["trial"]) for r in rows} ==
              {(t["id"], a["id"], n)
               for t in kit["tasks"] for a in kit["arms"]
               for n in range(1, trials[a["id"]] + 1)})

        # Blind table leaks no arm labels; key round-trips every code.
        # Arm ids are common words inside request text, so check the cell
        # pattern ("| arm_id |"), not the bare substring.
        table = Path(d1, "blind_table.md").read_text()
        check("blind table has no arm column", "| arm |" not in table.lower())
        for arm in kit["arms"]:
            check(f"blind table hides '{arm['id']}'", f"| {arm['id']} |" not in table)
        key = json.loads(Path(d1, "blind_key.json").read_text())
        mapping = key["mapping"]
        check("key covers every row", len(mapping) == 168)
        check("key codes match table codes",
              all(code in table for code in mapping))
        check("key restores arms",
              {v["arm"] for v in mapping.values()} == {a["id"] for a in kit["arms"]})

        # Cost summary totals equal the sum of row estimates.
        summary = Path(d1, "cost_summary.md").read_text()
        per_arm_in = {}
        for r in rows:
            per_arm_in[r["arm"]] = per_arm_in.get(r["arm"], 0) + r["est_input_tokens"]
        check("summary lists every arm",
              all(f"| {a['id']} " in summary for a in kit["arms"]))
        check("summary input totals present",
              all(str(per_arm_in[a["id"]]) in summary for a in kit["arms"]))

    # Offline guarantee: the script must not reach for network or subprocesses.
    import ast
    tree = ast.parse(Path(__file__).read_text())
    imported = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(a.name.split(".")[0] for a in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    for banned in ("urllib", "urllib3", "requests", "socket", "subprocess", "http"):
        check(f"no {banned} import", banned not in imported)

    if failures:
        print("selftest FAILED:")
        for f in failures:
            print(f"  - {f}")
        return 1
    print("selftest ok: 12 tasks, 3 forms, 168 calls, deterministic, blind table clean")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--tasks", default=str(KIT_PATH), help="kit JSON path")
    parser.add_argument("--trials", action="append", default=[], metavar="ARM=N",
                        help="override an arm's trial count (repeatable)")
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("plan", help="print schedule and cost estimate")
    p_run = sub.add_parser("run", help="deterministic fake run; writes rows and tables")
    p_run.add_argument("--out", default=str(DEFAULT_OUT), help="output directory")
    p_run.add_argument("--seed", type=int, default=None, help="override kit seed")
    sub.add_parser("selftest", help="regression checks; writes nothing permanent")
    args = parser.parse_args(argv)

    kit = load_kit(args.tasks)
    trials = arm_trials(kit, args.trials)

    if args.cmd == "plan":
        cmd_plan(kit, trials)
    elif args.cmd == "run":
        seed = args.seed if args.seed is not None else kit["seed"]
        result = emit_run(kit, trials, args.out, seed)
        total = len(build_schedule(kit, trials))
        if total != kit["calls_expected"]:
            print(f"warning: emitted {total} calls, kit expects {kit['calls_expected']}",
                  file=sys.stderr)
        print(f"wrote {result['calls']} rows -> {result['rows']}")
        print(f"blind table -> {result['blind_table']}  (scorers get only this)")
        print(f"unblinding key -> {result['key']}  (keep private)")
        print(f"cost summary -> {result['cost_summary']}  (~${result['total_usd']:.2f} est.)")
    elif args.cmd == "selftest":
        return cmd_selftest(args.tasks)
    return 0


if __name__ == "__main__":
    sys.exit(main())
