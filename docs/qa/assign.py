#!/usr/bin/env python3
"""Seeded QA assignments for one release cycle.

Reads docs/qa/test-cases.yaml and prints who runs what:

1. Core regression: every core case, once per required environment ("run_on"),
   spread over the testers whose machines match, balancing the load.
2. Exploratory charters: each tester gets a different set, on one of their own
   machines, with screen reader or hardware varied across testers.

The seed is the release string (for example "pagescan@0.1.0-rc.1" or
"help-me-here@0.2.0"), so anyone who runs the same command on the same files gets the same assignments.

Usage:
    python3 docs/qa/assign.py --release 0.1.0-rc.1
    python3 docs/qa/assign.py --release 0.1.0-rc.2 --priorities P1 --per-tester 1
    python3 docs/qa/assign.py --release 0.1.0-rc.1 --focus macos,cancel --history docs/qa/cycles/ --json docs/qa/cycles/0.1.0-rc.1.json

Needs Python 3.9+ and PyYAML (pip install pyyaml).
"""

import argparse
import hashlib
import json
import random
import sys
from pathlib import Path

import yaml

PRIORITY_MINUTES = {"P1": 10, "P2": 8, "P3": 6}


def tags_of(text):
    return set(str(text).lower().split())


def load_history(folder, charter_ids):
    """Cycles since each charter last ran (0 = ran last cycle). Unknown = never."""
    if not folder:
        return {}
    files = sorted(Path(folder).glob("*.json"), key=lambda p: p.stat().st_mtime)
    since = {}
    for age, path in enumerate(reversed(files)):
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        for item in data.get("charters", []):
            cid = item.get("charter")
            if cid in charter_ids and cid not in since:
                since[cid] = age
    return since


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--release", required=True, help="version under test, e.g. 0.1.0-rc.1")
    parser.add_argument("--file", default=str(Path(__file__).with_name("test-cases.yaml")))
    parser.add_argument("--focus", default="", help="comma-separated charter areas that must be covered")
    parser.add_argument("--testers", default="", help="comma-separated roster ids to include (default: all)")
    parser.add_argument("--priorities", default="P1,P2,P3", help="core priorities to assign, e.g. P1 for a small fix release")
    parser.add_argument("--per-tester", type=int, default=0, help="charters per tester (default from the file)")
    parser.add_argument("--history", default="", help="folder of earlier --json outputs")
    parser.add_argument("--json", default="", help="also write the assignments to this file")
    args = parser.parse_args()

    spec = yaml.safe_load(Path(args.file).read_text(encoding="utf-8"))
    product = spec["product"]["slug"]
    seed_text = f"{product}@{args.release}"
    rng = random.Random(int.from_bytes(hashlib.sha256(seed_text.encode()).digest()[:8], "big"))

    roster = spec["roster"]
    if args.testers:
        wanted = {t.strip() for t in args.testers.split(",") if t.strip()}
        roster = [t for t in roster if t["id"] in wanted]
    if not roster:
        sys.exit("No testers selected.")
    machines = []  # (tester, machine) pairs
    for tester in roster:
        for machine in tester.get("machines", []):
            machines.append((tester, machine))

    priorities = {p.strip().upper() for p in args.priorities.split(",") if p.strip()}
    load = {t["id"]: 0 for t in roster}
    capacity = {t["id"]: float(t.get("capacity", 1.0)) for t in roster}
    problems = []
    owned = []  # cases a developer or the release manager runs, not testers

    # 1. Core regression, balanced by estimated minutes.
    core = []
    for case in spec["cases"]:
        if case.get("status", "active") != "active" or case["priority"] not in priorities:
            continue
        run_on = case.get("run_on", ["any"])
        if case.get("owner", "tester") != "tester":
            owned.append(case)
            continue
        for need in run_on:
            need_tags = set() if need == "any" else tags_of(need)
            fits = [(t, m) for t, m in machines if need_tags <= tags_of(m["tags"])]
            if not fits:
                problems.append(f"{case['key']}: no tester has a machine with: {need}")
                continue
            rng.shuffle(fits)
            tester, machine = min(fits, key=lambda tm: load[tm[0]["id"]] / capacity[tm[0]["id"]])
            minutes = case.get("minutes", PRIORITY_MINUTES.get(case["priority"], 8))
            load[tester["id"]] += minutes
            core.append({
                "key": case["key"], "title": case["title"], "priority": case["priority"],
                "need": need, "tester": tester["id"], "machine": machine["id"],
            })

    # 2. Charters: weighted by priority, how long since they last ran, and focus areas.
    charters = spec["charters"]
    ids = {c["id"] for c in charters}
    since = load_history(args.history, ids)
    focus = {f.strip().lower() for f in args.focus.split(",") if f.strip()}
    per = args.per_tester or spec.get("rotation", {}).get("charters_per_tester", 3)

    def weight(c):
        w = {"high": 3.0, "normal": 2.0, "low": 1.0}.get(c.get("risk", "normal"), 2.0)
        w *= 1 + min(since.get(c["id"], 5), 5)  # never run counts as 5 cycles ago
        if focus & {a.lower() for a in c.get("areas", [])}:
            w *= 10
        return w

    # A seeded weighted order (Efraimidis-Spirakis keys), focus charters first.
    order = sorted(charters, key=lambda c: rng.random() ** (1.0 / weight(c)), reverse=True)
    order.sort(key=lambda c: not (focus & {a.lower() for a in c.get("areas", [])}))

    taken = {}  # charter id -> count this cycle
    used_variants = {}  # (dimension, value) -> count
    assigned = []
    testers = roster[:]
    rng.shuffle(testers)
    for _round in range(per):
        for tester in testers:
            mine = {a["charter"] for a in assigned if a["tester"] == tester["id"]}
            options = []
            for c in order:
                if c["id"] in mine:
                    continue
                need = tags_of(c.get("needs", ""))
                fit = [m for m in tester.get("machines", []) if need <= tags_of(m["tags"])]
                if fit:
                    options.append((c, fit))
            if not options:
                problems.append(f"{tester['id']}: no further charter fits their machines")
                continue
            fewest = min(taken.get(c["id"], 0) for c, _ in options)
            c, fit = next((c, f) for c, f in options if taken.get(c["id"], 0) == fewest)
            taken[c["id"]] = taken.get(c["id"], 0) + 1
            rng.shuffle(fit)
            machine = fit[0]
            variant = {}
            for dim, values in (c.get("vary") or {}).items():
                have = [v for v in values if v.lower() in tags_of(machine["tags"])] or values
                rng.shuffle(have)
                pick = min(have, key=lambda v: used_variants.get((dim, v), 0))
                used_variants[(dim, pick)] = used_variants.get((dim, pick), 0) + 1
                variant[dim] = pick
            assigned.append({
                "charter": c["id"], "title": c["title"], "tester": tester["id"],
                "machine": machine["id"], "variant": variant,
                "timebox_minutes": c.get("timebox_minutes", 60),
            })

    uncovered = sorted(ids - set(taken))
    names = {t["id"]: t["name"] for t in roster}

    print(f"# QA assignments for {seed_text}\n")
    print(f"Seed: \"{seed_text}\". Same files and same command give the same list.\n")
    for t in roster:
        print(f"## {names[t['id']]}\n")
        rows = [r for r in core if r["tester"] == t["id"]]
        print(f"Core cases ({len(rows)}, about {load[t['id']]} minutes):\n")
        for r in rows:
            where = "" if r["need"] == "any" else f" [{r['need']}]"
            print(f"- {r['key']} ({r['priority']}) {r['title']}{where}, on {r['machine']}")
        print("\nCharters:\n")
        for a in [a for a in assigned if a["tester"] == t["id"]]:
            extra = ", ".join(f"{k}: {v}" for k, v in a["variant"].items())
            extra = f", with {extra}" if extra else ""
            print(f"- {a['charter']} {a['title']}, on {a['machine']}{extra}, {a['timebox_minutes']} minutes")
        print()
    if owned:
        print("## Run by the developer or release manager\n")
        for case in owned:
            print(f"- {case['key']} ({case['priority']}) {case['title']}, owner: {case['owner']}")
        print()
    if uncovered:
        print("Charters not assigned this cycle: " + ", ".join(uncovered) + "\n")
    if problems:
        print("## Problems\n")
        for p in problems:
            print(f"- {p}")

    if args.json:
        out = {"seed": seed_text, "core": core, "owned": [c["key"] for c in owned], "charters": assigned, "uncovered": uncovered,
               "problems": problems}
        Path(args.json).parent.mkdir(parents=True, exist_ok=True)
        Path(args.json).write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
