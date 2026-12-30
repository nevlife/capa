"""Argument parsing and the commands.

They only read: the chain file, the records other processes keep, and /proc. Nothing here takes
a lock or writes, so running it against a live system cannot perturb what it reports.
"""

import argparse
import datetime
import json
import os
import signal
import sys

import capa

from .explain import FINDINGS
from .format import (
    declared,
    findings_json,
    notable,
    observed_values,
    scheduling,
    stage_json,
    stage_name,
    table,
    verdict_word,
    worst,
)

# What a preflight run from this shell says about this shell, not about the host or a holder.
_THIS_PROCESS = {
    "policy-permission",
    "priority-order",
    "memory-lock",
    "cpuset",
    "cgroup-cpu",
    "cgroup-memory",
    "secure-exec",
    "bind-now",
}


def _print_json(args, body):
    print(json.dumps({"command": args.verb, **body}, ensure_ascii=False))


def _error(args, path, kind, message):
    if args.json:
        error = {"kind": kind, "message": message}
        _print_json(args, {"file": path or None, "ok": False, "error": error})
    else:
        print(message, file=sys.stderr)


def _spec(args):
    """The file to read: the argument, else CAPA_SPEC. A file that breaks a rule ends the command."""
    path = args.spec or os.environ.get("CAPA_SPEC", "")
    if not path:
        _error(args, path, "no-file", "capa: no chain file: pass one, or set CAPA_SPEC")
        raise SystemExit(2)
    try:
        return path, capa.Spec.load(path)
    except RuntimeError as e:
        _error(args, path, "spec", str(e))
        raise SystemExit(1)


def _blocks(stage, report):
    """Whether this report would refuse the stage's apply, read with the stage's strictness."""
    if not report.ok():
        return True
    hard = stage.strict == capa.Strictness.Hard
    return hard and any(f.verdict == capa.Verdict.Warn for f in report.findings)


def cmd_check(args):
    path, spec = _spec(args)
    # The stage, its report and its verdict; an external stage has no report.
    judged = []
    for s in spec.stages():
        if s.external:
            judged.append((s, None, "external"))
            continue
        rep = capa.preflight(s.opts, strict=s.strict)
        verdict = "refused" if _blocks(s, rep) else verdict_word(worst(rep))
        judged.append((s, rep, verdict))
    whole = capa.preflight(spec)
    ok = whole.ok() and all(verdict != "refused" for _, _, verdict in judged)
    if args.json:
        _print_json(args, {"file": path, "ok": ok, **_check_json(judged, whole)})
    else:
        _print_check(path, judged, whole, args.verbose)
    return 0 if ok else 1


def _strictness(s):
    return "hard" if s.strict == capa.Strictness.Hard else "soft"


def _check_json(judged, whole):
    stages = [
        {
            **stage_json(s),
            "chain": s.chain,
            "strictness": _strictness(s),
            "declared": declared(s),
            "verdict": verdict,
            **findings_json(rep.findings if rep else None),
        }
        for s, rep, verdict in judged
    ]
    return {"stages": stages, "host": {"ok": whole.ok(), **findings_json(whole.findings)}}


def _print_check(path, judged, whole, verbose):
    rows = []
    for s, rep, verdict in judged:
        if rep is None:
            rows.append([stage_name(s), s.chain, verdict, "-", "not set by capa"])
            continue
        host = f"{verdict} ({_strictness(s)})"
        rows.append([stage_name(s), s.chain, scheduling(s.opts), host, notable(rep)])
    print(f"{path}: the rules hold")
    print("\n".join(table(rows, ["STAGE", "CHAIN", "SCHEDULING", "HOST", "FINDINGS"])))
    print()
    print("permission is judged for this shell; the processes that bind may run with other limits.")
    _print_findings("the file on this host:", whole.findings, verbose)
    if verbose:
        for s, rep, _ in judged:
            if rep is not None:
                print(f"\n{stage_name(s)}\n{rep.to_string()}", end="")


def _print_findings(title, findings, verbose):
    """Warn and Fail findings, or every one with --verbose; nothing when there is nothing to say."""
    shown = [f for f in findings if verbose or f.verdict in (capa.Verdict.Warn, capa.Verdict.Fail)]
    if shown:
        print(f"\n{title}")
        for f in shown:
            print(f"  {verdict_word(f.verdict)} {f.id}: {f.detail}")


def _host_drift(spec):
    """Host findings for the stage cpus, as they stand now: preflight ran once, at bind."""
    seen = {}
    for f in capa.preflight(spec).findings:
        seen[(f.id, f.detail)] = f
    for s in spec.stages():
        if s.external or not s.opts.cpus:
            continue
        for f in capa.preflight(s.opts, strict=s.strict).findings:
            if f.id not in _THIS_PROCESS:
                seen[(f.id, f.detail)] = f
    return list(seen.values())


def _observe(tid):
    """What the thread runs at, or None when it cannot be read."""
    try:
        return capa.observe(tid)
    except OSError:
        return None


def _verify(s, tid, window):
    """The report, and the values behind it when the thread had the same ones before and after:
    verify returns no values, and a thread that changed meanwhile would contradict its report."""
    before = _observe(tid)
    rep = capa.verify(s, tid, window)
    after = _observe(tid)
    if before is None or after is None:
        return rep, {}
    values = observed_values(s, before)
    return rep, values if values == observed_values(s, after) else {}


def _holders(spec, window):
    """One entry per stage of the file, then one per thread that holds a stage it does not name."""
    held = {}
    for b in capa.bindings():
        held.setdefault(stage_name(b), []).append(b)
    entries = []
    declared_names = {stage_name(s) for s in spec.stages()}
    for s in spec.stages():
        name = stage_name(s)
        holders = held.get(name, [])
        e = {"stage": s, "in_file": True, "holders": holders, "report": None, "values": {}}
        if s.external:
            e.update(state="external", detail="not set by capa; verify(stage, tid) checks it")
        elif not holders:
            e.update(state="unbound", detail="no live thread holds this stage")
        elif len(holders) > 1:
            where = ", ".join(f"{b.pid}/{b.tid}" for b in holders)
            e.update(state="FAIL", detail=f"held by {len(holders)} threads ({where})")
        else:
            rep, values = _verify(s, holders[0].tid, window)
            e.update(state=verdict_word(worst(rep)), detail=None, report=rep, values=values)
        entries.append(e)
    for name in sorted(set(held) - declared_names):
        for b in held[name]:
            e = {"stage": b, "in_file": False, "holders": [b], "report": None, "values": {}}
            entries.append({**e, "state": "warn", "detail": "held, but not in this file"})
    return entries


def cmd_status(args):
    path, spec = _spec(args)
    entries = _holders(spec, datetime.timedelta(seconds=args.window))
    pids = {b.pid for e in entries for b in e["holders"]}
    processes = [(pid, capa.verify_process(spec, pid)) for pid in sorted(pids)]
    drift = _host_drift(spec)
    host_ok = all(f.verdict != capa.Verdict.Fail for f in drift)
    ok = (
        host_ok
        and all(e["state"] != "FAIL" for e in entries)
        and all(rep.ok() for _, rep in processes)
    )
    if args.json:
        body = {
            "stages": [_status_json(e) for e in entries],
            "processes": [
                {"pid": pid, "ok": rep.ok(), **findings_json(rep.findings)}
                for pid, rep in processes
            ],
            "host": {"ok": host_ok, **findings_json(drift)},
        }
        _print_json(args, {"file": path, "ok": ok, "window_s": args.window, **body})
    else:
        _print_status(entries, processes, drift, args.verbose)
    return 0 if ok else 1


def _status_json(e):
    one = e["holders"][0] if len(e["holders"]) == 1 else None
    return {
        **stage_json(e["stage"]),
        "in_file": e["in_file"],
        "pid": one and one.pid,
        "tid": one and one.tid,
        "holders": [{"pid": b.pid, "tid": b.tid} for b in e["holders"]],
        "state": e["state"].lower(),
        "detail": e["detail"],
        **findings_json(e["report"].findings if e["report"] else None, e["values"]),
    }


def _print_status(entries, processes, drift, verbose):
    rows = []
    details = []
    for e in entries:
        name, rep = stage_name(e["stage"]), e["report"]
        pid = tid = "-"
        if len(e["holders"]) == 1 and e["state"] != "external":
            pid, tid = str(e["holders"][0].pid), str(e["holders"][0].tid)
        rows.append([name, pid, tid, e["state"], notable(rep) if rep else e["detail"]])
        if rep:
            details.append(f"\n{name} (pid {pid}, tid {tid})\n{rep.to_string()}")
    print("\n".join(table(rows, ["STAGE", "PID", "TID", "STATE", "DETAIL"])))

    strays = []
    for pid, rep in processes:
        for f in rep.findings:
            if f.verdict != capa.Verdict.Ok:
                strays.append(f"  pid {pid}: {verdict_word(f.verdict)} {f.id}: {f.detail}")
    if strays:
        print("\nthreads the file does not explain, in the processes above:")
        print("\n".join(strays))
    _print_findings("the host now, for the stage cpus:", drift, verbose)
    if verbose:
        print("".join(details), end="")


def cmd_explain(args):
    unknown = [id for id in args.finding if id not in FINDINGS]
    if unknown:
        message = f"capa: no finding {', '.join(map(repr, unknown))}"
        if args.json:
            error = {"kind": "unknown-finding", "message": message}
            _print_json(args, {"ok": False, "error": error, "known": list(FINDINGS)})
        else:
            print(f"{message}. The findings:\n  " + "\n  ".join(FINDINGS), file=sys.stderr)
        return 2
    # Without a name, every finding: short as text, whole as JSON.
    asked = args.finding or list(FINDINGS)
    if args.json:
        _print_json(args, {"ok": True, "findings": [{"id": id, **FINDINGS[id]} for id in asked]})
    elif not args.finding:
        print(
            "\n".join(
                table([[id, FINDINGS[id]["meaning"]] for id in asked], ["FINDING", "MEANING"])
            )
        )
    else:
        print("\n\n".join(_explained(id, FINDINGS[id]) for id in asked))
    return 0


def _explained(id, e):
    lines = [id, f"  meaning  {e['meaning']}", f"  cause    {e['cause']}"]
    lines += [f"  {'look' if i == 0 else '':7}  {c}" for i, c in enumerate(e["look"])]
    lines += [
        f"  {'fix' if i == 0 else '':7}  {'[root] ' if f['root'] else ''}{f['do']}"
        for i, f in enumerate(e["fix"])
    ]
    return "\n".join(lines)


def build_parser():
    parser = argparse.ArgumentParser(
        prog="capa",
        description="Check a chain file against this host and show what the threads that hold "
        "its stages run at. Reads only; needs no ROS and no daemon.",
    )
    verbs = parser.add_subparsers(dest="verb", required=True)

    check = verbs.add_parser("check", help="The file's rules, and preflight for every stage.")
    check.add_argument("spec", nargs="?", help="Chain file (default: CAPA_SPEC).")
    check.add_argument("-v", "--verbose", action="store_true", help="Every finding, per stage.")
    check.add_argument(
        "--json", action="store_true", help="One JSON object with every finding, errors included."
    )
    check.set_defaults(func=cmd_check)

    status = verbs.add_parser("status", help="Which thread holds each stage, and how it runs.")
    status.add_argument("spec", nargs="?", help="Chain file (default: CAPA_SPEC).")
    status.add_argument("-v", "--verbose", action="store_true", help="Every finding, per holder.")
    status.add_argument(
        "-w",
        "--window",
        type=float,
        default=0.0,
        metavar="SEC",
        help="Also read each holder's and its cpus' counters SEC apart (default 0: no counters).",
    )
    status.add_argument(
        "--json", action="store_true", help="One JSON object with every finding, errors included."
    )
    status.set_defaults(func=cmd_status)

    explain = verbs.add_parser(
        "explain", help="What a finding means, how to look at it, and what changes it."
    )
    explain.add_argument("finding", nargs="*", help="Finding ids (default: list them all).")
    explain.add_argument("--json", action="store_true", help="One JSON object.")
    explain.set_defaults(func=cmd_explain)
    return parser


def main(argv=None):
    # `capa status | head` closes the pipe early; a reporting tool should just stop.
    signal.signal(signal.SIGPIPE, signal.SIG_DFL)
    args = build_parser().parse_args(argv)
    if not args.json:
        return args.func(args)
    try:
        return args.func(args)
    except (RuntimeError, ValueError, OSError) as e:
        _error(args, args.spec or os.environ.get("CAPA_SPEC"), "failed", str(e))
        return 1
