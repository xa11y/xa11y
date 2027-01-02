"""An event's target is a live handle (#817), on macOS and with UIA as it is on
Linux: it compares equal to the queried element, navigates, and acts.

Strict: each app is driven with an event it raises reliably. WinForms raises
none when a checkbox is toggled, so its target is the status label's. The Rust integ suite
covers the same with the AccessKit app on Linux and Windows, including the
target of an element the app then removes (Windows).
"""

from __future__ import annotations

import os
import sys

import pytest
import xa11y

APP = os.environ.get("XA11Y_TEST_APP", "tauri")
COCOA = APP == "cocoa" and sys.platform == "darwin"

pytestmark = pytest.mark.skipif(
    APP not in {"cocoa", "uwp", "winforms", "wpf"},
    reason="covered by the native macOS and Windows toolkits",
)


def _toggled(app, checkbox, name):
    """Press ``checkbox`` and return the target of the event it raises."""
    with app.subscribe(kinds=["state_changed", "value_changed"]) as sub:
        checkbox.press()
        event = sub.wait_for(
            lambda e: e.target is not None and e.target.name == name, timeout=5.0
        )
    # The subscription is closed: a target outlives it.
    return event.target


def _wait_checked(locator, want):
    state = "on" if want else "off"
    locator.wait_until(lambda e: e is not None and e.checked == state, timeout=5.0)


@pytest.mark.skipif(
    APP == "winforms",
    reason="WinForms raises no toggle event (see test_events.py)",
)
def test_a_target_is_the_queried_element_and_acts(app, app_config):
    name = app_config["checkbox_checked_name"]
    locator = app.locator(f'check_box[name="{name}"]')
    queried = locator.element()
    was_on = queried.checked == "on"

    target = _toggled(app, queried, name)
    try:
        target.check_alive()
        assert target.same_as(queried)
        assert set(target.actions) == set(queried.actions)

        parent = target.parent()
        assert parent is not None
        assert parent.same_as(queried.parent())
        _wait_checked(locator, not was_on)
    finally:
        # Through the target: the action takes effect, and restores the app.
        target.press()
    _wait_checked(locator, was_on)


@pytest.mark.skipif(APP != "winforms", reason="the other apps use the checkbox")
def test_a_name_target_is_the_queried_element(app, app_config):
    queried = app.locator('[name*="Status:"]').element()
    submit = app.locator(f'button[name="{app_config["submit_button_name"]}"]')
    with app.subscribe(kinds=["name_changed"]) as sub:
        submit.element().perform_action("press")
        event = sub.wait_for(
            lambda e: e.target is not None and "Status:" in (e.target.name or ""),
            timeout=5.0,
        )
    target = event.target
    target.check_alive()
    assert target.same_as(queried)
    assert set(target.actions) == set(queried.actions)
    parent = target.parent()
    assert parent is not None
    assert parent.same_as(queried.parent())


@pytest.mark.skipif(
    APP not in {"cocoa", "uwp"},
    reason="only these apps raise focus_changed reliably (see test_events.py)",
)
def test_a_focus_target_is_the_focused_element(app, app_config):
    submit_name = app_config["submit_button_name"]
    submit = app.locator(f'button[name="{submit_name}"]').element()
    app.locator(f'button[name="{app_config["ok_button_name"]}"]').focus()
    with app.subscribe(kinds=["focus_changed"]) as sub:
        submit.focus()
        event = sub.wait_for(
            lambda e: e.target is not None and e.target.name == submit_name,
            timeout=5.0,
        )
    assert event.target.same_as(submit)


@pytest.mark.skipif(not COCOA, reason="the removable checkbox is in the Cocoa app")
def test_a_removed_elements_target_is_stale(app):
    toggle = app.locator('button[name="Toggle Extra Option"]')
    extra = app.locator('check_box[name="Extra Option"]')
    toggle.press()
    extra.wait_attached(timeout=5.0)
    target = _toggled(app, extra.element(), "Extra Option")
    target.check_alive()

    toggle.press()
    extra.wait_detached(timeout=5.0)
    with pytest.raises(xa11y.ElementStaleError):
        target.press()
