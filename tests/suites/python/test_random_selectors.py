"""Random selectors against the live app, checked against its own tree.

``test_chaining.py`` covers the shapes someone thought of. This one makes up
combinations of roles, names, combinators, ``:nth`` and commas, and asks every
query method for the answer. The expected answer comes from ``children()``
through the small resolver in ``test_chaining.py``.

The seed is fixed for pull requests, so one fails only for what it changes. CI
runs on main each use a new one. To repeat or extend a run, set
``XA11Y_RANDOM_SEED`` and ``XA11Y_RANDOM_SECONDS``.
"""

from __future__ import annotations

import os
import random
import time

import pytest

import xa11y
from tests.suites.python.test_chaining import Root, as_selector, resolve

OPERATORS = {
    "=": lambda name, value: name == value,
    "*=": lambda name, value: value.lower() in name.lower(),
    "^=": lambda name, value: name.lower().startswith(value.lower()),
    "$=": lambda name, value: name.lower().endswith(value.lower()),
}


class Named(str):
    """A selector part that tests a name, and can answer for a tree node."""

    def __new__(cls, role, operator, value):
        part = super().__new__(cls, f'{role}[name{operator}"{value}"]')
        part.role, part.operator, part.value = role, operator, value
        return part

    def accepts(self, node):
        return self.role in ("*", node.role) and OPERATORS[self.operator](
            node.name or "", self.value
        )


def random_clause(rng, nodes):
    """``(combinator, part, nth)`` steps made of what the tree contains."""
    steps = []
    for i in range(rng.randint(1, 4)):
        node = rng.choice(nodes)
        part = rng.choice(["*", node.role, node.role])
        # ASCII, because Python and Rust fold case differently beyond it.
        name = node.name or ""
        plain = name.isascii() and name.isprintable() and not set(name) & set("\"'\\")
        if name and plain and rng.random() < 0.3:
            part = Named(part, rng.choice(list(OPERATORS)), name)
        nth = rng.randint(1, 4) if rng.random() < 0.3 else None
        steps.append((rng.choice([" ", ">"]) if i else "", part, nth))
    return steps


def text_of(clauses):
    return ", ".join(as_selector(steps) for steps in clauses)


def expected(root, clauses):
    found = [node for steps in clauses for node in resolve(root, steps)]
    if len(clauses) == 1:
        return found
    matched = {id(node) for node in found}
    return [node for node in root.descendants() if id(node) in matched]


def problem(app, root, clauses):
    """How the locator's answers differ from the tree, or ``None``."""
    want = expected(root, clauses)
    locator = app.locator(text_of(clauses))
    got = locator.elements()
    if len(got) != len(want) or not all(
        a.same_as(b.element) for a, b in zip(got, want)
    ):
        return (
            f"expected {[(n.role, n.name) for n in want[:5]]} ({len(want)}), "
            f"got {[(e.role, e.name) for e in got[:5]]} ({len(got)})"
        )
    counts = (locator.count(), locator.exists())
    if counts != (len(want), bool(want)):
        return f"{len(want)} match, but count() and exists() say {counts}"
    if want and not locator.element().same_as(want[0].element):
        return f"element() is not the first match, {want[0].role} {want[0].name!r}"
    return None


def simpler(clauses):
    """Every selector one step simpler."""
    for c, steps in enumerate(clauses):
        if len(clauses) > 1:
            yield [*clauses[:c], *clauses[c + 1 :]]
        for s, (combinator, part, nth) in enumerate(steps):
            changes = [[(combinator, part, None)]] if nth else []
            if isinstance(part, Named):
                changes.append([(combinator, part.role, nth)])
            if len(steps) > 1:
                changes.append([])
            for change in changes:
                new = [*steps[:s], *change, *steps[s + 1 :]]
                new[0] = ("", *new[0][1:])
                yield [*clauses[:c], new, *clauses[c + 1 :]]


def persists(app, clauses):
    """The problem with ``clauses`` on a fresh read of the tree, twice over: a
    live app can change between the read and the query, and a resolver bug is
    there every time."""
    found = None
    for _ in range(2):
        try:
            found = problem(app, Root(app), clauses)
        except xa11y.ElementStaleError:
            return None
        if found is None:
            return None
    return found


def shrink(app, clauses, deadline):
    while time.monotonic() < deadline:
        smaller = next((s for s in simpler(clauses) if persists(app, s)), None)
        if smaller is None:
            break
        clauses = smaller
    return clauses


def test_random_selectors_match_what_the_tree_says(app, app_name):
    seed = os.environ.get("XA11Y_RANDOM_SEED") or "1"
    seconds = float(os.environ.get("XA11Y_RANDOM_SECONDS") or 10)
    rng = random.Random(f"{app_name} {seed}")
    root = Root(app)
    ran = matched = 0
    start = time.monotonic()
    while time.monotonic() < start + seconds:
        nodes = list(root.descendants())
        clauses = [random_clause(rng, nodes) for _ in range(rng.choice([1, 1, 2]))]
        try:
            suspect = problem(app, root, clauses)
        except xa11y.ElementStaleError:
            suspect = "the tree changed"
        if suspect:
            if persists(app, clauses):
                least = shrink(app, clauses, time.monotonic() + 30)
                pytest.fail(
                    f"{text_of(least)}: {persists(app, least)}\n"
                    f"found as {text_of(clauses)}, query {ran + 1} of seed {seed}"
                )
            root = Root(app)
        ran += 1
        matched += bool(expected(root, clauses))
    print(f"{ran} random selectors, {matched} of them matching something")
    assert matched, f"none of {ran} random selectors matched anything"
