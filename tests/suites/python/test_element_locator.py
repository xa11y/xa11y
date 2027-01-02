"""``Element.locator``: search from an element already held (#804)."""

from __future__ import annotations

import sys
import time

import pytest

import xa11y


def descendants(element):
    for child in element.children():
        yield child
        yield from descendants(child)


def test_a_table_row_is_searched_without_its_siblings(app, app_config):
    """The case the API is for: pick a row in code, then look inside it."""
    selector = app_config["table_selector"]
    if not selector:
        pytest.skip(selector or "this app has no table")
    table = app.locator(selector).element()
    # Rows are a level of the tree on some toolkits and absent on others
    # (Qt lists cells directly), so a scope is any child holding cells.
    rows = [c for c in table.children() if c.locator("table_cell").exists()]
    if len(rows) < 2:
        pytest.skip("this toolkit does not put cells inside row elements")
    for row in rows:
        found = row.locator("table_cell").elements()
        expected = [d for d in descendants(row) if d.role == "table_cell"]
        assert len(found) == len(expected)
        assert all(a.same_as(b) for a, b in zip(found, expected))
        assert len(found) < table.locator("table_cell").count()


def test_the_element_itself_is_not_a_match(app):
    window = app.windows()[0]
    nested = [d for d in descendants(window) if d.role == window.role]
    assert window.locator(window.role).count() == len(nested)
    button = app.locator("button").first()
    assert window.locator("button").exists() == button.exists()


def _dead(element):
    try:
        element.check_alive()
    except xa11y.ElementStaleError:
        return True
    return False


def test_wait_inside_an_element_then_lose_it(app, app_config, app_name):
    add, remove = (
        app_config.get("add_item_button_name"),
        app_config.get("remove_item_button_name"),
    )
    if not add or not remove:
        pytest.skip("this app has no items to add and remove")
    if app_name == "qt" and sys.platform == "darwin":
        # The same gap 02_actions.test.js documents.
        pytest.skip("Qt on macOS can bring rebuilt list rows back without names")
    window = app.locator(f'button[name="{add}"]').element()
    while window.role != "window":
        window = window.parent()
        assert window is not None, "the Add button is in no window"
    items = window.locator('[name^="Item "]')
    before = items.count()
    window.locator(f'button[name="{add}"]').press()
    # The item is not there yet when press() returns: the wait re-searches.
    items.nth(before + 1).wait_attached(timeout=10)

    held = items.elements()
    window.locator(f'button[name="{remove}"]').press()
    deadline = time.monotonic() + 5
    while not (gone := [e for e in held if _dead(e)]):
        if time.monotonic() > deadline:
            pytest.skip("this toolkit keeps a removed item's node alive")
        time.sleep(0.1)
    for query in ("button", "*"):
        inside = gone[0].locator(query)
        started = time.monotonic()
        with pytest.raises(xa11y.ElementStaleError):
            inside.exists()
        with pytest.raises(xa11y.ElementStaleError) as info:
            inside.wait_visible(timeout=20)
        assert time.monotonic() - started < 10, "waited for a removed element"
        if info.value.reason == "removed":
            inside.wait_detached(timeout=5)
    # The window is still there, so locators inside it still work.
    assert window.locator(f'button[name="{add}"]').exists()
