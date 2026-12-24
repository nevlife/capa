"""The capa functions of the same name, run by the PartitionedExecutor child serving the unit.

`ex` is a flux.PartitionedExecutor. A flux Python group does not know its node, so whether
`group` belongs to `node` is not checked. A stage with a deadline also gets the group's callback
hook: each flux callback runs in a DeadlineScope by its frames' oldest header stamp."""

import datetime

from ._capa import GroupContent, Options, Spec, Stage, Strictness
from ._capa import StampScope as _StampScope
from ._capa import apply_checked as _apply_checked
from ._capa import unstamped as _unstamped

__all__ = ["apply_checked", "bind", "bind_declared", "content", "declared", "unstamped"]


def _unit(node, group):
    return node if group is None else group


def _deadline_hook(node, stage):
    """As capa::flux::detail::deadline_hook, on the node's clock."""
    clock = node.get_clock()
    logger = node.get_logger()
    name = stage.name or stage.node + (f"/{stage.group}" if stage.group else "")

    def hook(frames, run):
        stamps = [s for f in frames if f is not None and (s := f.stamp_ns()) is not None]
        with _StampScope(min(stamps, default=None), clock.now().nanoseconds) as scope:
            if scope.first_unstamped:
                logger.warning(
                    f"capa: stage {name}: a flux callback's frames carry no header stamp, so it "
                    "runs at the stage's own priority; capa.flux.unstamped() counts such callbacks"
                )
            run()

    return hook


def unstamped(stage):
    """The flux callbacks of the stage's group that ran at its own priority because no frame had
    a header stamp, from any thread."""
    return _unstamped(stage)


def bind(ex, node, group, label=""):
    """The stage is looked up now, so a typo raises here rather than at spin()."""
    spec = Spec.load()
    if spec.empty():
        return
    apply_checked(ex, node, group, spec.stage(node.get_fully_qualified_name(), label))


def apply_checked(ex, node, group, what, strict=Strictness.Soft, control_priority=0):
    """capa.apply_checked for the child serving `group`, with Options or a Stage."""
    if isinstance(what, Stage):
        if strict != Strictness.Soft or control_priority != 0:
            raise TypeError("capa: a Stage carries its own strictness; pass only the stage")
        if what.external:
            raise ValueError(
                f"capa: stage {what.node} is declared external, so capa does not set it"
            )
        actual = node.get_fully_qualified_name()
        if what.node != actual:
            raise ValueError(f"capa: stage names node {what.node} but was handed node {actual}")
        if what.holds.empty() and (what.group == "") != (group is None):
            raise ValueError(
                "capa: an empty label names the node's default unit (group=None), and a label "
                "names a group"
            )
        if not hasattr(ex, "on_callback"):
            raise TypeError(
                "capa: capa.flux needs an executor with on_callback(group, hook): update flux"
            )
        ex.on_thread_start(_unit(node, group), lambda: _apply_checked(what))
        # The node unit runs rclpy callbacks only, which have no frame.
        if group is not None and what.deadline > datetime.timedelta(0):
            ex.on_callback(group, _deadline_hook(node, what))
        return
    if not isinstance(what, Options):
        raise TypeError("capa: apply_checked takes Options or a Stage")
    what.validate()
    ex.on_thread_start(_unit(node, group), lambda: _apply_checked(what, strict, control_priority))


def _groups(node):
    """The default group, then every other group an rclpy entity of the node names."""
    out = [node.default_callback_group]
    for e in (*node.subscriptions, *node.services, *node.timers, *node.clients):
        if not any(g is e.callback_group for g in out):
            out.append(e.callback_group)
    return out


def content(node, group):
    """What the rclpy `group` (None: the default one) holds. A flux subscription is not in it."""
    g = node.default_callback_group if group is None else group
    return GroupContent(
        is_default=g is node.default_callback_group,
        subscriptions=[s.topic_name for s in node.subscriptions if s.callback_group is g],
        services=[s.service_name for s in node.services if s.callback_group is g],
    )


def declared(spec, node, group):
    """The stage `spec` declares for the rclpy `group` (None: the default one), or None."""
    g = node.default_callback_group if group is None else group
    groups = _groups(node)
    stages = spec.declared(node.get_fully_qualified_name(), [content(node, x) for x in groups])
    return next((st for x, st in zip(groups, stages) if x is g), None)


def bind_declared(ex, node):
    """bind() for the node unit, which runs every rclpy group of the node on one thread.

    The stage is the one declared for any of those groups; two of them would put two stages on
    one thread, which raises. flux groups are bound by label with bind()."""
    spec = Spec.load()
    if spec.empty():
        return
    groups = _groups(node)
    found = spec.declared(node.get_fully_qualified_name(), [content(node, g) for g in groups])
    stages = [st for st in found if st is not None]
    if len(stages) > 1:
        names = ", ".join(st.group or "(default)" for st in stages)
        raise ValueError(
            f"capa: stages {names} of {node.get_fully_qualified_name()} all run on its one "
            "ROS thread here"
        )
    if stages:
        # The stage points into spec, which the hook keeps alive.
        ex.on_thread_start(node, lambda st=stages[0], spec=spec: _apply_checked(st))
