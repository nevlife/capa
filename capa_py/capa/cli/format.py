"""Turning capa structs into text and into JSON values. Apart from main so tests read the text
without a subprocess."""

import os

import capa

_RANK = {
    capa.Verdict.Ok: 0,
    capa.Verdict.Info: 0,
    capa.Verdict.Unknown: 1,
    capa.Verdict.Warn: 2,
    capa.Verdict.Fail: 3,
}
_WORD = {
    capa.Verdict.Ok: "ok",
    capa.Verdict.Unknown: "unknown",
    capa.Verdict.Info: "info",
    capa.Verdict.Warn: "warn",
    capa.Verdict.Fail: "FAIL",
}


def stage_name(s):
    """`node`, `node/group`, or `name`: the spelling the file and capa's messages use."""
    if s.name:
        return s.name
    return s.node + ("/" + s.group if s.group else "")


def verdict_word(v):
    return _WORD[v]


# Unknown and Info are left out of the one-line summary. Unknown means the file claims nothing
# about the item (verify) or a source was unreadable (preflight), and Info blocks nothing; neither
# is the thread or the host being wrong, and printing them on every row would bury the rows that
# are. --verbose shows them.
def worst(report):
    """Fail, else Warn, else Ok."""
    quiet = (capa.Verdict.Unknown, capa.Verdict.Info)
    seen = [f.verdict for f in report.findings if f.verdict not in quiet]
    return max(seen, key=_RANK.get, default=capa.Verdict.Ok)


def notable(report):
    """The ids that are Warn or Fail."""
    ids = [f.id for f in report.findings if f.verdict in (capa.Verdict.Warn, capa.Verdict.Fail)]
    return ", ".join(ids) if ids else "-"


_POLICY = {
    capa.Policy.Inherit: "inherit",
    capa.Policy.Other: "other",
    capa.Policy.Fifo: "fifo",
    capa.Policy.RoundRobin: "rr",
}
_SCHED = {
    os.SCHED_OTHER: "other",
    os.SCHED_FIFO: "fifo",
    os.SCHED_RR: "rr",
    os.SCHED_BATCH: "batch",
    os.SCHED_IDLE: "idle",
}


def scheduling(opts):
    policy = _POLICY[opts.policy]
    prio = f" {opts.priority}" if opts.priority else ""
    cpus = ",".join(str(c) for c in opts.cpus) if opts.cpus else "any"
    return f"{policy}{prio} cpus {cpus}"


def table(rows, headers):
    """Left-aligned columns sized to their contents. Returns a list of lines."""
    widths = [len(h) for h in headers]
    for row in rows:
        for i, cell in enumerate(row):
            widths[i] = max(widths[i], len(cell))
    out = ["  ".join(h.ljust(widths[i]) for i, h in enumerate(headers)).rstrip()]
    out.append("  ".join("-" * widths[i] for i in range(len(headers))))
    for row in rows:
        out.append("  ".join(cell.ljust(widths[i]) for i, cell in enumerate(row)).rstrip())
    return out


def declared(s):
    """What the file asks of a stage; None is a thing it does not ask."""
    if s.external:
        return {"expect_priority": s.expect_priority or None}
    return {
        "policy": _POLICY[s.opts.policy],
        "priority": s.opts.priority or None,
        "cpus": s.opts.cpus or None,
        "children": s.opts.children.name.lower(),
        "deadline_ms": round(s.deadline.total_seconds() * 1000) or None,
    }


def observed_values(s, state):
    """Finding id to `expected` and `actual`, for the findings of verify that compare the two."""
    actual = {
        "observed-policy": _SCHED.get(state.policy, str(state.policy)),
        "observed-priority": state.priority,
        "observed-cpus": state.cpus,
        "observed-children": "reset" if state.reset_on_fork else "inherit",
    }
    expected = {}
    if s.external:
        if s.expect_priority:
            expected["observed-priority"] = s.expect_priority
    else:
        if s.opts.policy != capa.Policy.Inherit:
            expected["observed-policy"] = _POLICY[s.opts.policy]
        if s.opts.cpus:
            expected["observed-cpus"] = s.opts.cpus
        if s.opts.policy in (capa.Policy.Fifo, capa.Policy.RoundRobin):
            expected["observed-children"] = s.opts.children.name.lower()
            # With a deadline the declaration is a range, which only the detail spells out.
            if not s.deadline:
                expected["observed-priority"] = s.opts.priority
    return {
        id: ({"expected": expected[id]} if id in expected else {}) | {"actual": value}
        for id, value in actual.items()
    }


def findings_json(findings, values=None):
    """Every finding, and how many of them are Unknown: a verdict of ok does not cover those. Both
    are None without a check, which is not a check that found nothing."""
    if findings is None:
        return {"unknown": None, "findings": None}
    return {
        "unknown": sum(f.verdict == capa.Verdict.Unknown for f in findings),
        "findings": [
            {
                "id": f.id,
                "verdict": f.verdict.name,
                "detail": f.detail,
                **(values or {}).get(f.id, {}),
            }
            for f in findings
        ],
    }


def stage_json(s):
    return {"stage": stage_name(s), "node": s.node, "group": s.group, "name": s.name}
