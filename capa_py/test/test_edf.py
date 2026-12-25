"""capa on a loaded capa_edf module, through the Python binding: where the device opens, a bound
deadline stage registers and the module sets its thread's priorities. Each check runs in a child
process that names the device, since this one keeps the module out (conftest.py)."""

import json
import os
import subprocess
import sys

import pytest

import capa

TOP = 19  # priority 20: a registered thread waits at 20, a single job runs at 19
# In microseconds, the resolution of timedelta.
DEADLINE = 40_000
SLACK = 10_000
FIRST_GROUP = 56  # capa_core's suite starts at 40, capa_ros's at 48


def counts(group):
    """(registered, late) of a capa_edf group, from /proc/capa_edf."""
    with open("/proc/capa_edf") as f:
        for line in f.readlines()[1:]:
            cols = line.split()
            if int(cols[0]) == group:
                return int(cols[2]), int(cols[5])
    return 0, 0


@pytest.fixture
def module(tmp_path, edf_device):
    try:
        os.close(os.open(edf_device, os.O_RDWR | os.O_CLOEXEC))
    except OSError as e:
        pytest.skip(f"capa-edf: no usable capa_edf device ({edf_device}: {e.strerror})")
    group = next((g for g in range(FIRST_GROUP, 64) if counts(g)[0] == 0), None)
    if group is None:
        pytest.skip(f"capa-edf: no free capa_edf group from {FIRST_GROUP}")
    pads = "".join(
        f"    pad{i}:\n      target: soft\n      deadline_ms: 40\n      stages:\n"
        f"        - {{node: /pad{i}, policy: fifo, priority: 20, cpus: [{900 + i}]}}\n"
        for i in range(group)
    )
    cpu = sorted(os.sched_getaffinity(0))[0]
    path = tmp_path / "edf.yaml"
    path.write_text(
        f"capa:\n  chains:\n{pads}    edf:\n      target: soft\n      deadline_ms: 40\n"
        f"      stages:\n        - {{node: /edf, policy: fifo, priority: 20, cpus: [{cpu}]}}\n"
    )
    stage = capa.Spec.load(str(path)).stage("/edf")
    if capa.preflight(stage.opts).find("policy-permission").verdict != capa.Verdict.Ok:
        pytest.skip("capa-cap:rtprio no SCHED_FIFO here")
    assert stage.deadline_group == group
    env = dict(os.environ, CAPA_SPEC=str(path), CAPA_EDF_DEVICE=edf_device)
    return group, env


CHILD = """
import json, sys, threading
from datetime import timedelta
import capa

group = int(sys.argv[1])


def registered():
    with open("/proc/capa_edf") as f:
        for line in f.readlines()[1:]:
            cols = line.split()
            if int(cols[0]) == group:
                return int(cols[2])
    return 0


out = {}


def worker():
    f = capa.bind("/edf").find("deadline-order")
    out["finding"] = [f.verdict.name, f.detail]
    out["waiting"] = capa.current().priority
    out["registered"] = registered()
    with capa.DeadlineScope(timedelta(milliseconds=5)) as s:
        out["in_job"] = capa.current().priority
        out["left"] = s.left() // timedelta(microseconds=1)
        out["deadline_left"] = capa.deadline_left() // timedelta(microseconds=1)
    with capa.DeadlineScope(timedelta(milliseconds=50)):
        out["late_left"] = capa.deadline_left() // timedelta(microseconds=1)
    out["after"] = capa.current().priority


t = threading.Thread(target=worker)
t.start()
t.join()
out["registered_after"] = registered()
out["fallbacks"] = capa.deadline_order_fallbacks()
print(json.dumps(out))
"""


def test_a_bound_deadline_stage_is_a_job_of_the_module(module):
    group, env = module
    late = counts(group)[1]
    run = subprocess.run(
        [sys.executable, "-c", CHILD, str(group)], env=env, capture_output=True, text=True
    )
    assert run.returncode == 0, run.stderr
    got = json.loads(run.stdout)
    assert got["finding"] == ["Ok", f"capa_edf group {group}, top {TOP}"]
    assert got["waiting"] == TOP + 1
    assert got["registered"] == 1
    assert got["in_job"] == TOP
    assert DEADLINE - 5_000 - SLACK <= got["left"] <= DEADLINE - 5_000
    assert got["deadline_left"] == got["left"]
    assert DEADLINE - 50_000 - SLACK <= got["late_left"] <= DEADLINE - 50_000
    assert got["after"] == TOP + 1
    assert got["registered_after"] == 0
    assert got["fallbacks"] == 0
    assert counts(group)[1] - late == 1
