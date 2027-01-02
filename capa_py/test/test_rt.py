"""capa from Python: which thread the kernel prefers, and the chain declaration file.

Not real-time. Python is not an RT target, and nothing here claims a bound. What is checked is
that a declared policy and cpu set reach the calling thread, and that a refusal arrives as an
error instead of as a thread running at the wrong priority.

Affinity carries most of the checking because it needs no privilege.
"""

import os
import threading
import time
from datetime import timedelta

import pytest

import capa

spare_cpus = sorted(os.sched_getaffinity(0))
needs_two_cpus = pytest.mark.skipif(
    len(spare_cpus) < 2, reason="needs at least two cpus to move a thread between them"
)


# Asking for nothing does nothing, and says so with an empty report rather than a host verdict
# no caller asked for.
def test_an_empty_request_is_a_no_op():
    before = capa.current()
    assert capa.apply_checked(capa.Options()).findings == []
    after = capa.current()
    assert (after.policy, after.priority, after.cpus) == (
        before.policy,
        before.priority,
        before.cpus,
    )


# The thread that asked is the thread that changes, and the change is read back from the kernel
# rather than inferred from the call returning.
@needs_two_cpus
def test_affinity_lands_on_the_calling_thread_only():
    target = spare_cpus[0]
    main_before = capa.current().cpus
    got = {}

    def worker():
        capa.apply_checked(capa.Options(cpus=[target]))
        got["cpus"] = capa.current().cpus
        got["tid"] = capa.this_tid()

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)

    assert got["cpus"] == [target]
    assert got["tid"] != capa.this_tid()
    assert capa.current().cpus == main_before


# A request the kernel cannot satisfy is refused with the reason, not applied partially and not
# downgraded to something weaker.
def test_a_cpu_this_host_does_not_have_is_refused():
    absent = os.cpu_count() + 64
    before = capa.current().cpus
    with pytest.raises((RuntimeError, OSError)):
        capa.apply_checked(capa.Options(cpus=[absent]))
    assert capa.current().cpus == before


# Validation is the same as the C++ Options::validate: out of range is rejected, not clamped.
def test_an_out_of_range_priority_is_rejected():
    with pytest.raises(ValueError):
        capa.apply_checked(capa.Options(policy=capa.Policy.Fifo, priority=200))


def _spec_file(tmp_path, cpu):
    path = tmp_path / "rt_spec.yaml"
    path.write_text(
        "capa:\n  chains:\n"
        "    camera_to_control:\n"
        "      target: soft\n"
        "      stages:\n"
        "        - node: /flux_rt_test\n"
        "          group: infer\n"
        f"          cpus: [{cpu}]\n"
        "        - node: /control_node\n"
        "          group: loop\n"
        "          policy: fifo\n"
        "          priority: 90\n"
    )
    return str(path)


# Python reads the file through the parser C++ uses, so a stage says the same thing in both.
def test_a_stage_is_looked_up_by_node_and_label(tmp_path):
    spec = capa.Spec.load(_spec_file(tmp_path, spare_cpus[0]))
    st = spec.stage("/flux_rt_test", "infer")
    assert st.chain == "camera_to_control"
    assert st.opts.cpus == [spare_cpus[0]]
    assert st.opts.children == capa.Children.Reset
    with pytest.raises(RuntimeError, match="no stage"):
        spec.stage("/flux_rt_test", "infr")


# bind() is the one line a thread needs: the file names its scheduling, the code names the stage.
@needs_two_cpus
def test_bind_puts_the_calling_thread_on_its_stage(tmp_path, monkeypatch):
    target = spare_cpus[-1]
    monkeypatch.setenv("CAPA_SPEC", _spec_file(tmp_path, target))
    got = {}

    def worker():
        capa.bind("/flux_rt_test", "infer")
        got["cpus"] = capa.current().cpus

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)
    assert got["cpus"] == [target]


# Without the permission to set its stage, the thread asks capad and waits for it. With no capad
# to answer, the stage is refused as before.
def test_bind_without_permission_asks_capad_and_is_refused_without_an_answer(tmp_path, monkeypatch):
    path = tmp_path / "ask.yaml"
    path.write_text(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - node: /ask_node\n"
        "          policy: fifo\n          priority: 10\n"
    )
    monkeypatch.setenv("CAPA_SPEC", str(path))
    opts = capa.Spec.load(str(path)).stage("/ask_node").opts
    if capa.preflight(opts).find("policy-permission").verdict == capa.Verdict.Ok:
        pytest.skip("capa-cap:no-rtprio this thread may set SCHED_FIFO itself, so it never asks")
    got = {}

    def worker():
        try:
            capa.bind("/ask_node")
        except RuntimeError as e:
            got["error"] = str(e)

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=10.0)
    assert "capad did not set it within 5 s" in got["error"]


def test_bind_without_a_spec_does_nothing(monkeypatch):
    monkeypatch.delenv("CAPA_SPEC", raising=False)
    assert capa.bind("/flux_rt_test", "infer").findings == []


# spawn() applies before the function runs, so the first thing the function sees is the stage.
@needs_two_cpus
def test_spawn_runs_the_function_after_the_thread_is_set(tmp_path, monkeypatch):
    target = spare_cpus[-1]
    monkeypatch.setenv("CAPA_SPEC", _spec_file(tmp_path, target))
    seen = []
    t = capa.spawn("/flux_rt_test", "infer", lambda: seen.append(capa.current().cpus))
    t.join(timeout=5.0)
    assert seen == [[target]]


def test_spawn_raises_the_refusal_and_never_runs_the_function(tmp_path, monkeypatch):
    monkeypatch.setenv("CAPA_SPEC", _spec_file(tmp_path, spare_cpus[0]))
    ran = []
    with pytest.raises(RuntimeError, match="no stage"):
        capa.spawn("/flux_rt_test", "infr", lambda: ran.append(1))
    assert not ran


# verify() reads a thread back against the file without setting anything.
def test_verify_reads_the_thread_against_the_stage(tmp_path):
    spec = capa.Spec.load(_spec_file(tmp_path, spare_cpus[0]))
    st = spec.stage("/flux_rt_test", "infer")
    got = {}

    def worker():
        capa.apply_checked(st)
        got["report"] = capa.verify(st, capa.this_tid())

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)
    rep = got["report"]
    assert rep.ok(), rep.to_string()
    assert rep.find("observed-cpus").verdict == capa.Verdict.Ok
    assert rep.find("no-such-finding") is None


@pytest.mark.skipif(
    __import__("resource").getrlimit(__import__("resource").RLIMIT_RTPRIO)[0] < 10,
    reason="RLIMIT_RTPRIO too low for SCHED_FIFO on this host",
)
def test_children_follow_the_declared_policy():
    for children, child_policy in (
        (capa.Children.Reset, os.SCHED_OTHER),
        (capa.Children.Inherit, os.SCHED_FIFO),
    ):
        got = {}

        def worker():
            capa.apply_checked(capa.Options(capa.Policy.Fifo, 10, [], children))
            got["parent"] = capa.current()
            inner = threading.Thread(target=lambda: got.setdefault("child", capa.current()))
            inner.start()
            inner.join()

        t = threading.Thread(target=worker)
        t.start()
        t.join(timeout=5.0)
        assert got["parent"].reset_on_fork == (children == capa.Children.Reset)
        assert got["child"].policy == child_policy


def test_bind_refuses_an_unknown_label(tmp_path, monkeypatch):
    monkeypatch.setenv("CAPA_SPEC", _spec_file(tmp_path, spare_cpus[0]))
    err = []

    def worker():
        try:
            capa.bind("/flux_rt_test", "infr")
        except RuntimeError as e:
            err.append(str(e))

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)
    assert err and "no stage" in err[0]


# One stage names one thread: a second live thread taking it is refused, the holder may re-apply,
# and the stage is free again once the holder exits.
def test_one_stage_is_held_by_one_live_thread(tmp_path):
    st = capa.Spec.load(_spec_file(tmp_path, spare_cpus[0])).stage("/flux_rt_test", "infer")
    applied = threading.Event()
    release = threading.Event()
    seen = {}

    def holder():
        capa.apply_checked(st)
        capa.apply_checked(st)
        applied.set()
        release.wait(5.0)

    def second():
        try:
            capa.apply_checked(st)
            seen["second"] = "applied"
        except ValueError as e:
            seen["second"] = str(e)

    h = threading.Thread(target=holder)
    h.start()
    applied.wait(5.0)
    s = threading.Thread(target=second)
    s.start()
    s.join(timeout=5.0)
    release.set()
    h.join(timeout=5.0)
    assert "one stage declares one thread" in seen["second"]

    after = threading.Thread(target=lambda: capa.apply_checked(st))
    after.start()
    after.join(timeout=5.0)


def test_an_external_stage_is_refused(tmp_path):
    path = tmp_path / "ext.yaml"
    path.write_text(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n"
        "        - {node: /ext, group: listener, external: true, expect_priority: 60}\n"
    )
    st = capa.Spec.load(str(path)).stage("/ext", "listener")
    with pytest.raises(ValueError, match="external"):
        capa.apply_checked(st)


@needs_two_cpus
def test_verify_sees_a_drift_away_from_the_declaration(tmp_path):
    st = capa.Spec.load(_spec_file(tmp_path, spare_cpus[0])).stage("/flux_rt_test", "infer")
    ready = threading.Event()
    stop = threading.Event()
    got = {}

    def worker():
        capa.apply_checked(st)
        got["tid"] = capa.this_tid()
        ready.set()
        stop.wait(5.0)

    t = threading.Thread(target=worker)
    t.start()
    ready.wait(5.0)
    before = capa.verify(st, got["tid"])
    os.sched_setaffinity(got["tid"], {spare_cpus[-1]})  # somebody else moves the thread
    after = capa.verify(st, got["tid"])
    stop.set()
    t.join(timeout=5.0)
    assert before.ok(), before.to_string()
    assert after.find("observed-cpus").verdict == capa.Verdict.Fail, after.to_string()


@pytest.mark.skipif(
    __import__("resource").getrlimit(__import__("resource").RLIMIT_RTPRIO)[0] < 60,
    reason="capa-cap:rtprio RLIMIT_RTPRIO too low for SCHED_FIFO 60",
)
def test_verify_process_names_only_threads_the_file_cannot_explain(tmp_path):
    path = tmp_path / "scan.yaml"
    path.write_text(
        "capa:\n  chains:\n    scan:\n      target: soft\n      stages:\n"
        "        - {node: /scan, group: worker, policy: fifo, priority: 50}\n"
        "        - {node: /scan, group: pool, policy: fifo, priority: 60, children: inherit}\n"
    )
    spec = capa.Spec.load(str(path))
    stop = threading.Event()
    tids = {}
    started = threading.Barrier(5)

    def park(key):
        tids[key] = capa.this_tid()
        started.wait(5.0)
        stop.wait(5.0)

    def holder():
        capa.apply_checked(spec.stage("/scan", "worker"))
        park("holder")

    def copycat():
        os.sched_setscheduler(0, os.SCHED_FIFO, os.sched_param(50))
        park("copycat")

    def pool():
        capa.apply_checked(spec.stage("/scan", "pool"))
        helper = threading.Thread(target=park, args=("helper",))
        helper.start()
        park("pool")
        helper.join()

    threads = [threading.Thread(target=f) for f in (holder, copycat, pool)]
    for t in threads:
        t.start()
    started.wait(5.0)
    rep = capa.verify_process(spec)
    stop.set()
    for t in threads:
        t.join(timeout=5.0)

    def named(key):
        return any(f"tid {tids[key]} " in f.detail for f in rep.findings)

    assert not named("holder"), rep.to_string()
    assert not named("helper"), rep.to_string()
    assert named("copycat"), rep.to_string()
    assert rep.ok()


# The record is what another process reads; the holder here is a separate Python process.
def test_another_process_sees_the_stage_a_thread_holds(tmp_path):
    import subprocess
    import sys

    spec = _spec_file(tmp_path, spare_cpus[0])
    child = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import capa, time; capa.bind('/flux_rt_test', 'infer'); "
            "print(capa.this_tid(), flush=True); time.sleep(30)",
        ],
        env={**os.environ, "CAPA_SPEC": spec},
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        tid = int(child.stdout.readline())
        held = [b for b in capa.bindings() if b.pid == child.pid]
        assert [(b.node, b.group, b.tid) for b in held] == [("/flux_rt_test", "infer", tid)]
        rep = capa.verify_process(capa.Spec.load(spec), child.pid)
        assert rep.find("record") is None, rep.to_string()
    finally:
        child.kill()
        child.wait()
    assert not [b for b in capa.bindings() if b.pid == child.pid]


def test_a_matched_stage_is_refused(tmp_path):
    path = tmp_path / "match.yaml"
    path.write_text(
        "capa:\n  chains: {c: {target: soft, stages: [{name: rx, match: {process: cam, thread: dds.recv}, "
        f"cpus: [{spare_cpus[0]}]}}]}}}}\n"
    )
    st = capa.Spec.load(str(path)).stage("rx")
    assert st.match.process == "cam" and st.match.thread == "dds.recv"
    with pytest.raises(ValueError, match="daemon"):
        capa.apply_checked(st)


# The whole file on this host: hard stages on every online cpu leave none for housekeeping.
def test_preflight_of_a_file_fails_a_host_left_without_housekeeping(tmp_path):
    with open("/sys/devices/system/cpu/online") as f:
        ranges = [r.split("-") for r in f.read().strip().split(",")]
    online = [c for r in ranges for c in range(int(r[0]), int(r[-1]) + 1)]
    stages = "".join(
        f"        - {{name: s{c}, policy: fifo, priority: 10, cpus: [{c}]}}\n" for c in online
    )
    path = tmp_path / "chain.yaml"
    path.write_text(f"capa:\n  chains:\n    all:\n      target: hard\n      stages:\n{stages}")
    rep = capa.preflight(capa.Spec.load(str(path)))
    assert rep.find("housekeeping").verdict == capa.Verdict.Fail
    assert not rep.ok()


# A window adds counters read twice, so verify can say what happened to the thread meanwhile.
def test_verify_with_a_window_reads_counters(tmp_path):
    path = tmp_path / "chain.yaml"
    path.write_text("capa:\n  chains: {c: {target: soft, stages: [{name: me, policy: other}]}}\n")
    stage = capa.Spec.load(str(path)).stage("me")
    assert capa.verify(stage, capa.this_tid()).find("thread-faults") is None
    rep = capa.verify(stage, capa.this_tid(), 0.05)
    for id in ("thread-faults", "thread-migrations", "cpu-interrupts", "cgroup-throttle"):
        assert rep.find(id) is not None, id


# Facts that do not move a stage's latency are Info at any strictness, so they cannot refuse.
def test_informational_findings_never_block_a_hard_request():
    info = {"dirty-limits", "compaction", "power-policy", "bind-now", "cpu-capacity", "audit"}
    opts = capa.Options(capa.Policy.Fifo, 99, [spare_cpus[0]])
    rep = capa.preflight(opts, strict=capa.Strictness.Hard)
    assert rep.find("priority-band").verdict == capa.Verdict.Info
    for f in rep.findings:
        if f.id in info:
            assert f.verdict != capa.Verdict.Warn, f.id


# A container binds every thread it starts; a thread the file does not declare stays as it was.
def test_bind_declared_binds_only_what_the_file_declares(tmp_path, monkeypatch):
    monkeypatch.delenv("CAPA_SPEC", raising=False)
    assert capa.bind_declared("/flux_rt_test", "infer") is None
    target = spare_cpus[-1]
    monkeypatch.setenv("CAPA_SPEC", _spec_file(tmp_path, target))
    got = {}

    def worker():
        before = capa.current().cpus
        got["undeclared"] = capa.bind_declared("/flux_rt_test", "infr")
        got["untouched"] = capa.current().cpus == before
        got["declared"] = capa.bind_declared("/flux_rt_test", "infer")
        got["cpus"] = capa.current().cpus

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)
    assert got["undeclared"] is None and got["untouched"]
    assert isinstance(got["declared"], capa.Report)
    assert got["cpus"] == [target]


def test_a_match_names_a_process_by_one_argument(tmp_path):
    path = tmp_path / "arg.yaml"
    path.write_text(
        "capa:\n  chains: {c: {target: soft, stages: [{name: rx, kind: release, "
        'match: {arg: "__node:=planning", thread: recvUC}, cpus: [0]}]}}\n'
    )
    m = capa.Spec.load(str(path)).stage("rx").match
    assert (m.process, m.arg, m.thread) == ("", "__node:=planning", "recvUC")


# The file root holds capa's chains and orma's rules; a file from before keeps its old root.
def test_chains_sit_under_capa_beside_ormas_rules(tmp_path):
    path = tmp_path / "chain.yaml"
    chain = "  chains: {c: {target: soft, stages: [{name: me, policy: other}]}}\n"
    path.write_text("capa:\n" + chain + "orma:\n  topic_hz_min: []\n")
    assert capa.Spec.load(str(path)).stage("me") is not None
    path.write_text(chain[2:])
    with pytest.raises(RuntimeError, match="chains moved under capa:"):
        capa.Spec.load(str(path))


def test_a_deadline_scope_runs_the_thread_by_the_time_left(tmp_path, monkeypatch):
    path = tmp_path / "deadline.yaml"
    path.write_text(
        "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
        "        - {node: /a, policy: fifo, priority: 20}\n"
    )
    monkeypatch.setenv("CAPA_SPEC", str(path))
    stage = capa.Spec.load().stage("/a")
    assert (stage.deadline, stage.deadline_step) == (
        timedelta(milliseconds=50),
        timedelta(milliseconds=5),
    )
    if capa.preflight(stage.opts).find("policy-permission").verdict != capa.Verdict.Ok:
        pytest.skip("capa-cap:rtprio no SCHED_FIFO here")
    got = []

    def worker():
        capa.bind("/a")
        with capa.DeadlineScope(timedelta(milliseconds=38)) as scope:
            got.append((capa.current().priority, scope.left()))
        with pytest.raises(KeyError), capa.DeadlineScope(timedelta(0)):
            got.append(capa.current().priority)
            raise KeyError
        got.append(capa.current().priority)

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)
    assert got == [(18, timedelta(milliseconds=12)), 16, 20]


def test_a_deadline_scope_does_nothing_on_an_unbound_thread():
    before = capa.current()
    with capa.DeadlineScope(timedelta(0)) as scope:
        assert scope.left() is None
        assert capa.current().priority == before.priority


def test_the_file_refuses_a_deadline_that_would_not_order_frames(tmp_path):
    path = tmp_path / "hard.yaml"
    path.write_text(
        "capa:\n  chains:\n    c:\n      target: hard\n      deadline_ms: 50\n      stages:\n"
        "        - {node: /a, policy: fifo, priority: 20}\n"
    )
    with pytest.raises(RuntimeError, match="declare the chain soft"):
        capa.Spec.load(str(path))


def test_stages_that_compare_deadlines_share_a_group_number(tmp_path):
    path = tmp_path / "groups.yaml"
    path.write_text(
        "capa:\n  chains:\n"
        "    a:\n      target: soft\n      deadline_ms: 40\n      stages:\n"
        "        - {node: /a, policy: fifo, priority: 20, cpus: [1]}\n"
        "        - {node: /cam, policy: fifo, priority: 20, cpus: [1]}\n"
        "    b:\n      target: soft\n      deadline_ms: 100\n      stages:\n"
        "        - {node: /b, policy: fifo, priority: 20, cpus: [2]}\n"
        "        - {node: /log, policy: other}\n"
        "    c:\n      target: soft\n      deadline_ms: 60\n      stages:\n"
        "        - {node: /cam, policy: fifo, priority: 20, cpus: [1]}\n"
        "        - {node: /c, policy: fifo, priority: 20, cpus: [1]}\n"
    )
    for _ in range(2):
        groups = [(s.node, s.deadline_group) for s in capa.Spec.load(str(path)).stages()]
        assert groups == [("/a", 0), ("/cam", 0), ("/b", 1), ("/log", -1), ("/c", 0)]


def test_without_the_module_the_thread_sets_its_own_levels(tmp_path, monkeypatch):
    path = tmp_path / "deadline.yaml"
    path.write_text(
        "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
        "        - {node: /a, policy: fifo, priority: 20}\n"
    )
    missing = str(tmp_path / "no_capa_edf")
    monkeypatch.setenv("CAPA_SPEC", str(path))
    monkeypatch.setenv("CAPA_EDF_DEVICE", missing)
    if (
        capa.preflight(capa.Spec.load().stage("/a").opts).find("policy-permission").verdict
        != capa.Verdict.Ok
    ):
        pytest.skip("capa-cap:rtprio no SCHED_FIFO here")
    got = []

    def worker():
        found = capa.bind("/a").find("deadline-order")
        got.append((found.verdict, found.detail))
        with capa.DeadlineScope(timedelta(0)):
            got.append(capa.current().priority)

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)
    assert got == [
        (
            capa.Verdict.Info,
            f"no {missing}: five levels set by the thread itself; the group may run on any cpu: "
            "threads at one level on different cpus are not ordered against each other",
        ),
        16,
    ]


@pytest.mark.parametrize("usable", [True, False])
def test_on_one_cpu_a_shared_table_orders_the_jobs(tmp_path, monkeypatch, usable):
    path = tmp_path / "deadline.yaml"
    path.write_text(
        "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
        f"        - {{node: /a, policy: fifo, priority: 20, cpus: [{capa.current().cpus[-1]}]}}\n"
    )
    monkeypatch.setenv("CAPA_SPEC", str(path))
    monkeypatch.setenv("CAPA_EDF_DIR", str(tmp_path if usable else tmp_path / "none"))
    opts = capa.Spec.load().stage("/a").opts
    if capa.preflight(opts).find("policy-permission").verdict != capa.Verdict.Ok:
        pytest.skip("capa-cap:rtprio no SCHED_FIFO here")
    got = []

    def worker():
        got.append(capa.bind("/a").find("deadline-order"))
        with capa.DeadlineScope(timedelta(0)):
            got.append(capa.current().priority)
        got.append(capa.current().priority)

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=5.0)
    found, *priorities = got
    if usable:
        assert (found.verdict, priorities) == (capa.Verdict.Ok, [19, 20]), found.detail
        assert f"shared table {tmp_path}/capa_edf." in found.detail
    else:
        assert (found.verdict, priorities) == (capa.Verdict.Warn, [16, 20]), found.detail
        assert "no shared table: No such file or directory: five levels" in found.detail


def test_a_removed_shared_table_is_replaced(tmp_path, monkeypatch):
    path = tmp_path / "deadline.yaml"
    path.write_text(
        "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
        f"        - {{node: /a, policy: fifo, priority: 20, cpus: [{capa.current().cpus[-1]}]}}\n"
    )
    monkeypatch.setenv("CAPA_SPEC", str(path))
    monkeypatch.setenv("CAPA_EDF_DIR", str(tmp_path))
    opts = capa.Spec.load().stage("/a").opts
    if capa.preflight(opts).find("policy-permission").verdict != capa.Verdict.Ok:
        pytest.skip("capa-cap:rtprio no SCHED_FIFO here")
    got = []

    def worker():
        capa.bind("/a")
        for _ in range(2):
            (table,) = tmp_path.glob("capa_edf.*")
            table.unlink()
            time.sleep(1.1)
            with capa.DeadlineScope(timedelta(0)):
                got.append(capa.current().priority)

    t = threading.Thread(target=worker)
    t.start()
    t.join(timeout=10.0)
    assert got == [19, 19]
    assert list(tmp_path.glob("capa_edf.*"))


def test_a_group_counts_the_cpus_its_stages_pin(tmp_path):
    path = tmp_path / "groups.yaml"
    path.write_text(
        "capa:\n  chains:\n"
        "    a:\n      target: soft\n      deadline_ms: 40\n      stages:\n"
        "        - {node: /a, policy: fifo, priority: 20, cpus: [1]}\n"
        "        - {node: /b, policy: fifo, priority: 20, cpus: [1, 2]}\n"
        "        - {node: /c, policy: fifo, priority: 20, cpus: [2]}\n"
        "    d:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
        "        - {node: /d, policy: fifo, priority: 20, cpus: [4]}\n"
        "        - {node: /e, policy: fifo, priority: 20, cpus: [4]}\n"
        "    f:\n      target: soft\n      criticality: 1\n      deadline_ms: 60\n"
        "      stages:\n"
        "        - {node: /f, policy: fifo, priority: 40}\n"
        "        - {node: /log, policy: other}\n"
    )
    got = [(s.node, s.deadline_group_cpus) for s in capa.Spec.load(str(path)).stages()]
    assert got == [("/a", 2), ("/b", 2), ("/c", 2), ("/d", 1), ("/e", 1), ("/f", 0), ("/log", 0)]


def test_a_bind_says_when_its_group_runs_on_several_cpus(tmp_path, monkeypatch):
    allowed = capa.current().cpus
    if len(allowed) < 2:
        pytest.skip("needs two cpus")
    missing = str(tmp_path / "no_capa_edf")
    monkeypatch.setenv("CAPA_EDF_DEVICE", missing)

    def bound(b_cpus):
        path = tmp_path / f"deadline{len(b_cpus)}.yaml"
        path.write_text(
            "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 50\n"
            "      stages:\n"
            f"        - {{node: /a, policy: fifo, priority: 20, cpus: [{allowed[0]}]}}\n"
            f"        - {{node: /b, policy: fifo, priority: 20, cpus: {b_cpus}}}\n"
        )
        monkeypatch.setenv("CAPA_SPEC", str(path))
        stage = capa.Spec.load().stage("/a")
        if capa.preflight(stage.opts).find("policy-permission").verdict != capa.Verdict.Ok:
            pytest.skip("capa-cap:rtprio no SCHED_FIFO here")
        got = []

        def worker():
            found = capa.bind("/a").find("deadline-order")
            got.append((found.verdict, found.detail, stage.deadline_group_cpus))

        t = threading.Thread(target=worker)
        t.start()
        t.join(timeout=5.0)
        return got[0]

    monkeypatch.setenv("CAPA_EDF_DIR", str(tmp_path))
    verdict, detail, count = bound([allowed[0]])
    assert (verdict, count) == (capa.Verdict.Ok, 1)
    assert detail.startswith(f"no {missing}: shared table {tmp_path}/")
    own = f"no {missing}: five levels set by the thread itself"
    assert bound(allowed[:2]) == (
        capa.Verdict.Info,
        own + "; the group runs on 2 cpus: threads at one level on different cpus are not "
        "ordered against each other",
        2,
    )


def test_preflight_names_a_deadline_group_on_several_cpus(tmp_path):
    path = tmp_path / "groups.yaml"
    path.write_text(
        "capa:\n  chains:\n"
        "    a:\n      target: soft\n      deadline_ms: 40\n      stages:\n"
        "        - {node: /a, policy: fifo, priority: 20, cpus: [1]}\n"
        "        - {node: /b, policy: fifo, priority: 20, cpus: [1, 2]}\n"
        "        - {node: /c, policy: fifo, priority: 20, cpus: [2]}\n"
        "    d:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
        "        - {node: /d, policy: fifo, priority: 20, cpus: [4]}\n"
        "        - {node: /e, policy: fifo, priority: 20, cpus: [4]}\n"
    )
    rep = capa.preflight(capa.Spec.load(str(path)))
    got = [(f.verdict, f.detail) for f in rep.findings if f.id == "deadline-group-cpus"]
    assert got == [
        (
            capa.Verdict.Info,
            "deadline group 0 (/a, /b, /c) runs on cpus 1,2: threads at one of the five levels "
            "on different cpus are not ordered against each other",
        )
    ]


DEADLINE_A = (
    "capa:\n  chains:\n    c:\n      target: soft\n      deadline_ms: 50\n      stages:\n"
    "        - {node: /a, policy: fifo, priority: 20}\n"
    "    d:\n      target: soft\n      deadline_ms: 100\n      stages:\n"
    "        - {node: /b, policy: fifo, priority: 20}\n"
)


@pytest.fixture
def deadline_a(tmp_path, monkeypatch):
    """/a (50 ms) and /b (100 ms) at priority 20, any cpu: a step is 10 ms."""
    path = tmp_path / "deadline.yaml"
    path.write_text(DEADLINE_A)
    monkeypatch.setenv("CAPA_SPEC", str(path))
    stage = capa.Spec.load().stage("/a")
    if capa.preflight(stage.opts).find("policy-permission").verdict != capa.Verdict.Ok:
        pytest.skip("capa-cap:rtprio no SCHED_FIFO here")
    return stage


def on_thread(fn):
    out = []
    error = []

    def run():
        try:
            out.append(fn())
        except BaseException as e:  # noqa: B036 raised below
            error.append(e)

    t = threading.Thread(target=run)
    t.start()
    t.join(timeout=10.0)
    if error:
        raise error[0]
    return out[0]


def test_no_other_stage_sits_in_the_band_below_a_deadline_stage(tmp_path):
    path = tmp_path / "band.yaml"
    path.write_text(
        "capa:\n  chains:\n"
        "    x:\n      target: soft\n      deadline_ms: 100\n      stages:\n"
        "        - {node: /x, policy: fifo, priority: 50, cpus: [5]}\n"
        "    y:\n      target: soft\n      stages:\n"
        "        - {node: /y, policy: fifo, priority: 47, cpus: [5]}\n"
    )
    with pytest.raises(RuntimeError, match=r"/y \(47\) runs inside the band of /x \(44 to 50\)"):
        capa.Spec.load(str(path))
    path.write_text(path.read_text().replace("priority: 47", "priority: 43"))
    assert capa.Spec.load(str(path)).stage("/y") is not None


def test_a_refused_raise_is_retried_by_the_next_scope(deadline_a):
    import resource

    old = resource.getrlimit(resource.RLIMIT_RTPRIO)

    def raise_finding():
        return capa.verify(deadline_a, capa.this_tid()).find("deadline-raise").verdict

    def worker():
        capa.bind("/a")
        refused = capa.refused_raises(deadline_a)
        try:
            with capa.DeadlineScope(timedelta(0)):
                resource.setrlimit(resource.RLIMIT_RTPRIO, (10, old[1]))
        finally:
            stuck = (capa.current().priority, raise_finding())
            resource.setrlimit(resource.RLIMIT_RTPRIO, old)
        with capa.DeadlineScope(timedelta(milliseconds=45)) as scope:
            nxt = (capa.current().priority, scope.left())
        after = (capa.current().priority, raise_finding())
        return stuck, nxt, after, capa.refused_raises(deadline_a) - refused

    assert on_thread(worker) == (
        (16, capa.Verdict.Warn),
        (20, timedelta(milliseconds=5)),
        (20, capa.Verdict.Ok),
        1,
    )


def test_ages_at_the_ends_of_their_range_do_not_overflow(deadline_a):
    # The most negative age a timedelta gives in nanoseconds; 50 ms minus it is past the range.
    oldest = timedelta(days=-106752, seconds=763, microseconds=145225)

    def worker():
        capa.bind("/a")
        at = []
        with capa.DeadlineScope(oldest):
            at.append(capa.current().priority)
        for stamp, now in ((2**63, 1), (2**64 - 1, 2**63 - 1), (1, 2**63 - 1), (1, -(2**63))):
            with capa._capa.StampScope(stamp, now):
                at.append(capa.current().priority)
        return at

    assert on_thread(worker) == [16, 16, 16, 20, 16]


def test_binding_inside_an_open_scope_is_refused(deadline_a):
    def worker():
        capa.bind("/a")
        with capa.DeadlineScope(timedelta(0)):
            with pytest.raises(ValueError, match="inside an open DeadlineScope"):
                capa.bind("/b")
            inside = capa.current().priority
        capa.bind("/b")
        return inside, capa.current().priority

    assert on_thread(worker) == (16, 20)


# A scope entered by hand and ended elsewhere, by __exit__ or by the garbage collector, changes
# neither thread: it belongs to the thread that entered it.
def test_a_scope_ended_on_another_thread_leaves_both_threads_alone(deadline_a):
    entered = {}
    go = threading.Event()
    done = threading.Event()

    def owner():
        capa.bind("/a")
        scope = capa.DeadlineScope(timedelta(0))
        scope.__enter__()
        entered["scope"] = scope
        entered["owner"] = capa.current().priority
        go.set()
        done.wait(10.0)
        entered["owner after"] = capa.current().priority
        scope.__exit__(None, None, None)
        entered["owner ended"] = capa.current().priority

    def other():
        try:
            return ended_elsewhere()
        finally:
            done.set()

    def ended_elsewhere():
        capa.bind("/b")
        go.wait(10.0)
        with capa.DeadlineScope(timedelta(0)):
            before = capa.current().priority
            with pytest.raises(RuntimeError, match="the thread that entered it"):
                entered["scope"].__exit__(None, None, None)
            # Entered on a thread that is not bound, and dropped here.
            stray = []
            t = threading.Thread(
                target=lambda: stray.append(capa.DeadlineScope(timedelta(0)).__enter__())
            )
            t.start()
            t.join(10.0)
            stray.clear()
            after = capa.current().priority
        return before, after

    t = threading.Thread(target=owner)
    t.start()
    assert on_thread(other) == (16, 16)
    t.join(10.0)
    assert (entered["owner"], entered["owner after"], entered["owner ended"]) == (16, 16, 20)


def test_deadline_left_is_the_innermost_open_scopes_left(deadline_a):
    def worker():
        got = []
        with capa.DeadlineScope(timedelta(0)):
            got.append(capa.deadline_left())
        capa.bind("/a")
        got.append(capa.deadline_left())
        with capa.DeadlineScope(timedelta(milliseconds=20)):
            got.append(capa.deadline_left())
            with capa.DeadlineScope(timedelta(milliseconds=55)):
                got.append(capa.deadline_left())
            got.append(capa.deadline_left())
        got.append(capa.deadline_left())
        return got

    ms = timedelta(milliseconds=1)
    assert on_thread(worker) == [None, None, 30 * ms, -5 * ms, 30 * ms, None]


# A header nobody filled reads 0, which is no stamp rather than the oldest one.
def test_a_stamp_of_zero_is_no_stamp():
    oldest = capa._capa.oldest_stamp
    assert oldest(None, 0) is None
    assert oldest(None, None) is None
    assert oldest(None, 5) == 5
    assert oldest(5, 0) == 5
    assert oldest(5, None) == 5
    assert oldest(5, 3) == 3
    assert oldest(3, 5) == 3


# A device that opens but refuses REGISTER: the thread keeps its own levels, and that is no
# fallback. In a child, since the process keeps the device open once it opened it.
def test_a_refused_registration_leaves_the_thread_on_its_own_levels(deadline_a, monkeypatch):
    import subprocess
    import sys

    monkeypatch.setenv("CAPA_EDF_DEVICE", "/dev/null")
    child = (
        "import threading, capa\n"
        "from datetime import timedelta\n"
        "out = []\n"
        "def worker():\n"
        "    f = capa.bind('/a').find('deadline-order')\n"
        "    with capa.DeadlineScope(timedelta(0)):\n"
        "        out.append((str(f.verdict), f.detail.split(':')[0], capa.current().priority))\n"
        "t = threading.Thread(target=worker)\n"
        "t.start()\n"
        "t.join()\n"
        "print(out[0], capa.deadline_order_fallbacks())\n"
    )
    got = subprocess.run([sys.executable, "-c", child], capture_output=True, text=True, check=True)
    assert got.stdout.strip() == "('Verdict.Warn', 'capa_edf group 0, top 19', 16) 0"
