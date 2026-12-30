"""The capa command against real holder processes.

The commands are thin over capa.Spec, capa.preflight, capa.bindings, capa.verify and
capa.verify_process, which capa_core and capa_py test. What is pinned here is what the text and the
exit code say for the states a person runs this in: nothing bound, one holder, two holders of one
stage, a holder the file does not name.
"""

import json
import os
import pathlib
import re
import subprocess
import sys

import pytest

import capa
from capa.cli.explain import FINDINGS
from capa.cli.main import main

CPU = sorted(os.sched_getaffinity(0))[0]


def spec_file(tmp_path, target="soft"):
    path = tmp_path / "chain.yaml"
    path.write_text(
        "capa:\n  chains:\n"
        "    c:\n"
        f"      target: {target}\n"
        "      stages:\n"
        f"        - {{node: /cli, group: work, cpus: [{CPU}]}}\n"
        f"        - {{node: /cli, group: idle, cpus: [{CPU}]}}\n"
        "        - {node: /dds, group: listener, external: true, expect_priority: 0}\n"
    )
    return str(path)


def holder(spec, node="/cli", group="work"):
    """A process that binds one stage and waits; returns (process, tid)."""
    child = subprocess.Popen(
        [
            sys.executable,
            "-c",
            f"import capa, time; capa.bind({node!r}, {group!r}); "
            "print(capa.this_tid(), flush=True); time.sleep(30)",
        ],
        env={**os.environ, "CAPA_SPEC": spec},
        stdout=subprocess.PIPE,
        text=True,
    )
    return child, int(child.stdout.readline())


def row(out, stage):
    return next(line for line in out.splitlines() if line.startswith(stage + " "))


def test_no_file_is_an_argument_error(monkeypatch, capsys):
    monkeypatch.delenv("CAPA_SPEC", raising=False)
    with pytest.raises(SystemExit) as e:
        main(["status"])
    assert e.value.code == 2
    assert "CAPA_SPEC" in capsys.readouterr().err


def test_a_file_that_breaks_a_rule_ends_the_command(tmp_path, capsys):
    bad = tmp_path / "bad.yaml"
    bad.write_text("capa:\n  chains: {c: {target: soft, stages: [{node: /a, priorty: 3}]}}\n")
    with pytest.raises(SystemExit) as e:
        main(["check", str(bad)])
    assert e.value.code == 1
    assert "unknown key 'priorty'" in capsys.readouterr().err


def test_check_reads_every_stage_with_its_chains_strictness(tmp_path, capsys):
    soft = spec_file(tmp_path, "soft")
    assert main(["check", soft]) == 0
    out = capsys.readouterr().out
    assert "the rules hold" in out
    assert "(soft)" in row(out, "/cli/work")
    assert "external" in row(out, "/dds/listener")

    opts = capa.Options(cpus=[CPU])
    warned = any(f.verdict == capa.Verdict.Warn for f in capa.preflight(opts).findings)
    hard = spec_file(tmp_path, "hard")
    assert main(["check", hard]) == (1 if warned else 0)
    if warned:
        assert "refused (hard)" in row(capsys.readouterr().out, "/cli/work")


def test_status_shows_the_holder_and_what_it_runs_at(tmp_path, capsys):
    spec = spec_file(tmp_path)
    child, tid = holder(spec)
    try:
        assert main(["status", spec]) == 0
        out = capsys.readouterr().out
    finally:
        child.kill()
        child.wait()
    line = row(out, "/cli/work")
    assert f"{child.pid}" in line and f"{tid}" in line and " ok " in line + " "
    assert "unbound" in row(out, "/cli/idle")
    assert "external" in row(out, "/dds/listener")

    assert main(["status", spec]) == 0
    assert "unbound" in row(capsys.readouterr().out, "/cli/work")


def test_two_processes_holding_one_stage_is_a_failure(tmp_path, capsys):
    spec = spec_file(tmp_path)
    first, _ = holder(spec)
    second, _ = holder(spec)
    try:
        assert main(["status", spec]) == 1
        out = capsys.readouterr().out
    finally:
        for p in (first, second):
            p.kill()
            p.wait()
    assert "held by 2 threads" in row(out, "/cli/work")


def test_a_held_stage_the_file_does_not_name_is_shown(tmp_path, capsys):
    spec = spec_file(tmp_path)
    other = tmp_path / "other.yaml"
    other.write_text(
        f"capa:\n  chains: {{o: {{target: soft, stages: [{{node: /elsewhere, cpus: [{CPU}]}}]}}}}\n"
    )
    child, _ = holder(str(other), node="/elsewhere", group="")
    try:
        assert main(["status", spec]) == 0
        out = capsys.readouterr().out
    finally:
        child.kill()
        child.wait()
    assert "not in this file" in row(out, "/elsewhere")


def test_check_reports_the_file_as_a_whole_on_this_host(tmp_path, capsys):
    main(["check", spec_file(tmp_path), "-v"])
    out = capsys.readouterr().out
    assert "the file on this host:" in out
    assert "housekeeping" in out and "foreign-rt-thread" in out


def test_status_reads_counters_over_a_window(tmp_path, capsys):
    spec = spec_file(tmp_path)
    child, _ = holder(spec)
    try:
        main(["status", spec, "-w", "0.1", "-v"])
        out = capsys.readouterr().out
    finally:
        child.kill()
        child.wait()
    for id in ("thread-faults", "cpu-interrupts", "cpu-softirqs", "the host now"):
        assert id in out


def run_json(capsys, *argv):
    """The exit code and the one JSON object on stdout, with nothing on stderr."""
    try:
        code = main([*argv, "--json"])
    except SystemExit as e:
        code = e.code
    out = capsys.readouterr()
    assert out.err == "" and out.out.count("\n") == 1
    return code, json.loads(out.out)


def by_stage(body):
    return {s["stage"]: s for s in body["stages"]}


def by_id(part):
    return {f["id"]: f for f in part["findings"]}


@pytest.mark.parametrize("target", ["soft", "hard"])
def test_check_json_says_what_the_table_and_the_exit_code_say(tmp_path, capsys, target):
    spec = spec_file(tmp_path, target)
    code = main(["check", spec])
    text = capsys.readouterr().out
    json_code, body = run_json(capsys, "check", spec)
    assert json_code == code and body["ok"] == (code == 0)
    assert (body["command"], body["file"]) == ("check", spec)
    work = by_stage(body)["/cli/work"]
    assert (work["chain"], work["strictness"]) == ("c", target)
    assert work["declared"] == {
        "policy": "inherit",
        "priority": None,
        "cpus": [CPU],
        "children": "reset",
        "deadline_ms": None,
    }
    assert f"{work['verdict']} ({target})" in row(text, "/cli/work")
    dds = by_stage(body)["/dds/listener"]
    assert (dds["verdict"], dds["declared"]) == ("external", {"expect_priority": None})
    assert {"housekeeping", "foreign-rt-thread"} <= set(by_id(body["host"]))


def test_check_json_keeps_the_unknown_findings_the_table_hides(tmp_path, capsys):
    # A stage with no control priority always leaves priority-order Unknown.
    path = tmp_path / "rt.yaml"
    path.write_text(
        "capa:\n  chains: {c: {target: soft, stages: "
        f"[{{node: /rt, policy: fifo, priority: 10, cpus: [{CPU}]}}]}}}}\n"
    )
    main(["check", str(path)])
    assert "priority-order" not in capsys.readouterr().out
    _, body = run_json(capsys, "check", str(path))
    stage = body["stages"][0]
    assert by_id(stage)["priority-order"]["verdict"] == "Unknown"
    assert stage["unknown"] == sum(f["verdict"] == "Unknown" for f in stage["findings"]) > 0


def test_status_json_names_the_holder_and_the_values(tmp_path, capsys):
    spec = spec_file(tmp_path)
    child, tid = holder(spec)
    try:
        code, body = run_json(capsys, "status", spec)
    finally:
        child.kill()
        child.wait()
    assert code == 0 and body["ok"]
    stages = by_stage(body)
    work = stages["/cli/work"]
    assert (work["pid"], work["tid"], work["state"]) == (child.pid, tid, "ok")
    cpus = by_id(work)["observed-cpus"]
    assert (cpus["verdict"], cpus["expected"], cpus["actual"]) == ("Ok", [CPU], [CPU])
    # The file asks for no policy: a value to read, nothing to compare it with, and not an Ok.
    policy = by_id(work)["observed-policy"]
    assert (policy["verdict"], policy["actual"]) == ("Unknown", "other")
    assert "expected" not in policy and work["unknown"] > 0
    assert (stages["/cli/idle"]["state"], stages["/cli/idle"]["pid"]) == ("unbound", None)
    assert stages["/dds/listener"]["state"] == "external"
    # Not checked, which is not a check that found nothing.
    for name in ("/cli/idle", "/dds/listener"):
        assert (stages[name]["unknown"], stages[name]["findings"]) == (None, None)
    assert [p["pid"] for p in body["processes"]] == [child.pid]
    assert body["host"]["findings"]


@pytest.mark.skipif(len(os.sched_getaffinity(0)) < 2, reason="needs a second cpu")
def test_status_json_shows_expected_and_actual_of_a_drifted_holder(tmp_path, capsys):
    spec = spec_file(tmp_path)
    other = sorted(os.sched_getaffinity(0))[1]
    child, tid = holder(spec)
    try:
        os.sched_setaffinity(tid, {other})
        code, body = run_json(capsys, "status", spec)
    finally:
        child.kill()
        child.wait()
    work = by_stage(body)["/cli/work"]
    assert (code, body["ok"], work["state"]) == (1, False, "fail")
    cpus = by_id(work)["observed-cpus"]
    assert (cpus["verdict"], cpus["expected"], cpus["actual"]) == ("Fail", [CPU], [other])


def test_status_json_lists_every_holder_of_one_stage(tmp_path, capsys):
    spec = spec_file(tmp_path)
    children = [holder(spec), holder(spec)]
    try:
        code, body = run_json(capsys, "status", spec)
    finally:
        for p, _ in children:
            p.kill()
            p.wait()
    work = by_stage(body)["/cli/work"]
    assert (code, work["state"], work["pid"], work["tid"]) == (1, "fail", None, None)
    assert {(h["pid"], h["tid"]) for h in work["holders"]} == {(p.pid, t) for p, t in children}


def test_status_json_marks_a_held_stage_the_file_does_not_name(tmp_path, capsys):
    other = tmp_path / "other.yaml"
    other.write_text(
        f"capa:\n  chains: {{o: {{target: soft, stages: [{{node: /elsewhere, cpus: [{CPU}]}}]}}}}\n"
    )
    child, tid = holder(str(other), node="/elsewhere", group="")
    try:
        code, body = run_json(capsys, "status", spec_file(tmp_path))
    finally:
        child.kill()
        child.wait()
    stage = by_stage(body)["/elsewhere"]
    assert (code, stage["in_file"], stage["state"], stage["tid"]) == (0, False, "warn", tid)


@pytest.mark.parametrize("verb", ["check", "status"])
def test_errors_are_json_too(tmp_path, monkeypatch, capsys, verb):
    monkeypatch.delenv("CAPA_SPEC", raising=False)
    code, body = run_json(capsys, verb)
    assert (code, body["ok"], body["file"], body["error"]["kind"]) == (2, False, None, "no-file")

    missing = str(tmp_path / "missing.yaml")
    code, body = run_json(capsys, verb, missing)
    assert (code, body["file"], body["error"]["kind"]) == (1, missing, "spec")
    assert "cannot read" in body["error"]["message"]

    bad = tmp_path / "bad.yaml"
    bad.write_text("capa:\n  chains: {c: {target: soft, stages: [{node: /a, priorty: 3}]}}\n")
    code, body = run_json(capsys, verb, str(bad))
    assert (code, body["error"]["kind"]) == (1, "spec")
    assert "unknown key 'priorty'" in body["error"]["message"]


def test_every_finding_of_capa_core_is_explained_and_no_other():
    source = pathlib.Path(__file__).resolve().parents[2] / "capa_core/core/src"
    ids = set()
    for path in source.glob("*.rs"):
        text = path.read_text().split("#[cfg(test)]")[0]
        ids |= set(re.findall(r'\.add\(\s*"([a-z0-9-]+)"', text))
        ids |= set(re.findall(r'\bid: "([a-z0-9-]+)"', text))
    assert len(ids) > 60
    assert ids == set(FINDINGS)
    for id, e in FINDINGS.items():
        assert e["meaning"] and e["cause"] and e["look"] and e["fix"], id


def test_a_finding_of_this_host_can_be_explained(tmp_path, capsys):
    main(["check", spec_file(tmp_path), "--json"])
    body = json.loads(capsys.readouterr().out)
    ids = {f["id"] for part in [*body["stages"], body["host"]] for f in part["findings"] or []}
    code, explained = run_json(capsys, "explain", *sorted(ids))
    assert code == 0 and explained["ok"]
    assert [f["id"] for f in explained["findings"]] == sorted(ids)


def test_explain_as_text(capsys):
    assert main(["explain", "irq-affinity", "bind-now"]) == 0
    out = capsys.readouterr().out
    assert out.startswith("irq-affinity\n  meaning  ") and "\n\nbind-now\n" in out
    assert "[root] Write other cpus" in out
    assert main(["explain"]) == 0
    assert len(capsys.readouterr().out.splitlines()) == 2 + len(FINDINGS)


def test_an_unknown_finding_is_an_error_that_lists_the_known(capsys):
    assert main(["explain", "irq-afinity"]) == 2
    out = capsys.readouterr()
    assert out.out == "" and "'irq-afinity'" in out.err and "\n  irq-affinity\n" in out.err
    code, body = run_json(capsys, "explain", "irq-affinity", "nope")
    assert (code, body["ok"], body["error"]["kind"]) == (2, False, "unknown-finding")
    assert set(body["known"]) == set(FINDINGS)
