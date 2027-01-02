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
    rows = [
        c
        for c in table.children()
        if any(d.role == "table_cell" for d in descendants(c))
    ]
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


# Cocoa's rows carry their text as the value and have no name.
_ITEMS = '[name^="Item "], [value^="Item "]'
# More than any test app's list holds, after the suite's other tests add to it.
_EMPTIES_THE_LIST = 12
_INITIAL_ITEMS = 5


@pytest.fixture
def dynamic_list(app, app_config, app_name):
    """``(window, add, remove)`` with the app's item list emptied.

    Some toolkits report only the rows in view (Qt on Windows), so an item
    added to a list that is already full never appears in the tree.
    """
    add_name = app_config.get("add_item_button_name")
    remove_name = app_config.get("remove_item_button_name")
    if not add_name or not remove_name:
        pytest.skip("this app has no items to add and remove")
    if app_name == "qt" and sys.platform == "darwin":
        # The same gap 02_actions.test.js documents.
        pytest.skip("Qt on macOS can bring rebuilt list rows back without names")
    add = app.locator(f'button[name="{add_name}"]')
    remove = app.locator(f'button[name="{remove_name}"]')
    window = add.element()
    while window.role != "window":
        window = window.parent()
        assert window is not None, "the Add button is in no window"
    for _ in range(_EMPTIES_THE_LIST):
        remove.press()
        time.sleep(0.1)
    time.sleep(0.5)
    yield window, add, remove
    for _ in range(_INITIAL_ITEMS):
        add.press()
        time.sleep(0.1)


def test_a_wait_inside_an_element_sees_what_appears_later(app, dynamic_list):
    window, add, _ = dynamic_list
    before = app.locator(_ITEMS).count()
    add.press()
    # The item may not be there yet when press() returns: the wait re-searches.
    window.locator(_ITEMS).nth(before + 1).wait_attached(timeout=10)


def _dead(element):
    try:
        element.check_alive()
    except xa11y.ElementStaleError:
        return True
    return False


def test_a_removed_element_is_stale_to_search(app, app_name, dynamic_list):
    window, add, remove = dynamic_list
    before = app.locator(_ITEMS).count()
    add.press()
    app.locator(_ITEMS).nth(before + 1).wait_attached(timeout=10)
    held = app.locator(_ITEMS).elements()
    remove.press()
    deadline = time.monotonic() + 5
    while not (gone := [e for e in held if _dead(e)]):
        if time.monotonic() > deadline:
            # Named, so a broken liveness check elsewhere fails here.
            if app_name in ("wpf", "uwp"):
                pytest.skip("XAML keeps a removed item's node alive")
            pytest.fail("no removed item was reported stale")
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
    assert window.locator("button").exists()
