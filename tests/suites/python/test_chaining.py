"""Chained selectors and ``nth``, checked against the tree itself.

Each backend resolves selectors natively, and a wrong answer here is the worst
kind: the action runs, on the wrong element, and reports success. Core's unit
tests can't see that, because the mock provider uses core's own engine.

So these tests carry their own small resolver, which works out from
``children()`` alone what a selector should match, and compare. A case is a
list of steps ``(combinator, role, nth)``; the first step has no combinator.
"""

from __future__ import annotations

import time

import pytest

import xa11y

ACTION_SETTLE = 0.3

# `nth` positions filled in per app. See `positions`.
N = "n"

SHAPES = [
    # The index on the last, a middle, and the first step, under both
    # combinators. `*` nests inside itself, so a node is reached through
    # several parents and must still be counted once.
    [("", "*", N), (">", "*", None)],
    [("", "*", N), (" ", "*", None)],
    [("", "*", None), (">", "*", N)],
    [("", "*", None), (" ", "*", N)],
    [("", "*", None), (">", "*", N), (">", "*", None)],
    [("", "*", None), (" ", "*", N), (">", "*", None)],
    [("", "*", None), (">", "*", N), (" ", "*", None)],
    [("", "window", None), (" ", "*", N), (" ", "*", None)],
    [("", "window", None), (" ", "*", None), (">", "*", N), (">", "*", None)],
    # Two indexes, and an index on every step.
    [("", "*", 2), (">", "*", N)],
    [("", "*", None), (">", "*", N), (">", "*", 1)],
    [("", "window", 1), (" ", "*", N), (">", "*", 1)],
]


class Node:
    def __init__(self, element):
        self.element = element
        self.role = element.role
        self.name = element.name
        self.children = [Node(child) for child in element.children()]

    def descendants(self):
        for child in self.children:
            yield child
            yield from child.descendants()


class Root:
    """The app's tree, read once through ``children()``."""

    def __init__(self, scope):
        self.children = [Node(child) for child in scope.children()]

    descendants = Node.descendants


def accepts(part, node):
    """Whether ``node`` has the role ``part`` names. A random selector's part
    can also test the name; see ``test_random_selectors.py``."""
    return part.accepts(node) if hasattr(part, "accepts") else part in ("*", node.role)


def resolve(root, steps):
    """What ``steps`` should match: the contract in reference/selectors.mdx."""
    parents = [root]
    for combinator, role, nth in steps:
        found = {}
        for parent in parents:
            below = parent.children if combinator == ">" else parent.descendants()
            for node in below:
                if accepts(role, node):
                    found.setdefault(id(node), node)
        parents = list(found.values())
        if nth is not None:
            parents = parents[nth - 1 : nth]
    return parents


def positions(root, shape):
    """Indexes worth trying for ``N``: the first and last match that leave the
    next step something to find, and one past the end."""
    at = next(i for i, step in enumerate(shape) if step[2] == N)
    upto = [*shape[:at], (*shape[at][:2], None)]
    candidates = resolve(root, upto)
    useful = [i for i, node in enumerate(candidates, 1) if node.children]
    return sorted({*useful[:1], *useful[-1:], len(candidates) + 1})


def fill(shape, n):
    return [(c, role, n if nth == N else nth) for c, role, nth in shape]


def as_selector(steps):
    text = ""
    for combinator, role, nth in steps:
        text += {"": "", ">": " > ", " ": " "}[combinator] + role
        text += f":nth({nth})" if nth else ""
    return text


def as_chain(scope, steps):
    """The same query through ``child`` / ``descendant`` / ``nth``."""
    locator = scope.locator(steps[0][1])
    if steps[0][2]:
        locator = locator.nth(steps[0][2])
    for combinator, role, nth in steps[1:]:
        locator = locator.child(role) if combinator == ">" else locator.descendant(role)
        if nth:
            locator = locator.nth(nth)
    return locator


def differences(scope, root):
    """Every way the resolver disagrees with the tree."""
    wrong = []
    for shape in SHAPES:
        for n in positions(root, shape):
            steps = fill(shape, n)
            expected = resolve(root, steps)
            got = as_chain(scope, steps).elements()
            # The written form takes the counting path: both must agree.
            count = scope.locator(as_selector(steps)).count()
            same = len(got) == len(expected) and all(
                a.same_as(b.element) for a, b in zip(got, expected)
            )
            if not same or count != len(expected):
                wrong.append(
                    f"{as_selector(steps)}: expected "
                    f"{[(e.role, e.element.name) for e in expected[:5]]} ({len(expected)}), got "
                    f"{[(e.role, e.name) for e in got[:5]]} ({len(got)}), count() {count}"
                )
    return wrong


def assert_agrees(scope):
    # A live tree can change between the read and the queries. A resolver bug
    # is there every time; a change in the app is not.
    for _ in range(3):
        try:
            wrong = differences(scope, Root(scope))
        except xa11y.ElementStaleError as error:
            wrong = [f"the tree changed during the test: {error}"]
        if not wrong:
            return
        time.sleep(ACTION_SETTLE)
    pytest.fail("\n".join(wrong))


def test_chained_selectors_match_what_the_tree_says(app):
    assert_agrees(app)


def test_chained_selectors_match_inside_a_shell_surface():
    """A surface is searched from its own root, which Windows resolves on a
    different path than an application."""
    for surface in xa11y.ShellSurface.list():
        if surface.kind in ("taskbar", "dock", "panel") and surface.children():
            assert_agrees(surface)
            return
    pytest.skip("no taskbar, dock or panel on this desktop")


def test_an_action_after_nth_reaches_that_element(app, app_name, app_config):
    """The reason the index matters: the press lands where the chain says."""
    if not app_config.get("has_checkbox"):
        pytest.skip("app has no checkbox widgets")
    if app_name == "gtk":
        pytest.skip("GTK 4 check buttons expose no action")
    name = app_config["checkbox_unchecked_name"]

    root = Root(app)
    steps = None
    for prefix in ([("", "*", None), (">", "*", None)], [("", "*", None)]):
        for i, parent in enumerate(resolve(root, prefix), 1):
            boxes = [c for c in parent.children if c.role == "check_box"]
            for j, box in enumerate(boxes, 1):
                if steps is None and box.element.name == name:
                    steps = [*prefix[:-1], (*prefix[-1][:2], i), (">", "check_box", j)]
    assert steps, f"no check box named {name!r} below a container"
    chained = as_chain(app, steps)

    def checked():
        return {b.name: b.checked for b in app.locator("check_box").elements()}

    before = checked()
    chained.toggle()
    time.sleep(ACTION_SETTLE)
    after = checked()
    chained.toggle()
    time.sleep(ACTION_SETTLE)
    changed = [box for box in before if before[box] != after.get(box)]
    assert changed == [name], f"{as_selector(steps)} changed {changed}"
