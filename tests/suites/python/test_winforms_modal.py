"""A semantic press that opens a modal dialog (issue #744).

The WinForms app's "Show Message" button opens a modal ``MessageBox`` from
its click handler and returns only after the box is dismissed. WinForms'
button provider runs that handler inside UIA ``Invoke``, although
``IInvokeProvider::Invoke`` is documented to return without blocking,
"particularly ... for controls that ... launch a modal dialog". A client
that issues the press and then waits for it cannot reach the dialog it
opened.

The test presses from a worker thread so that the main thread can still
observe and dismiss the box when the press does block. Every step records
its duration in a timeline, and each assertion message includes it, so a
failing Windows run shows where calls stalled.
"""

from __future__ import annotations

import threading
import time

import pytest
import xa11y

MODAL = "xa11y Modal"
MODAL_TEXT = "Modal message text"
STATUS = 'static_text[name^="Message "]'

# The press must come back while the box is still open, well inside the
# provider's 20 s UIA transaction timeout. That timeout is what ends a blocked
# Invoke otherwise.
PRESS_BOUND = 5.0
# How long any single phase (box appears, box goes away, label updates) may
# take. Long enough for a cold UIA connection, short of the 20 s timeout.
PHASE = 10.0


def _in_box(selector: str) -> str:
    """`selector` inside the MessageBox, whether it reports window or dialog."""
    return f'window[name="{MODAL}"] {selector}, dialog[name="{MODAL}"] {selector}'


BOX = f'window[name="{MODAL}"], dialog[name="{MODAL}"]'


class _Timeline:
    """Steps with their start time and duration, relative to the press."""

    def __init__(self) -> None:
        self.t0 = time.monotonic()
        self.lines: list[str] = []
        self._lock = threading.Lock()

    def note(self, what: str, started: float | None = None) -> None:
        now = time.monotonic()
        took = "" if started is None else f" (took {now - started:.2f}s)"
        with self._lock:
            self.lines.append(f"{now - self.t0:7.2f}s  {what}{took}")

    def __str__(self) -> str:
        with self._lock:
            return "timeline:\n" + "\n".join(self.lines)


def _poll(timeline: _Timeline, what: str, probe, timeout: float):
    """Call `probe` until it returns a truthy value, noting each slow call.

    Returns that value, or None at the deadline. A probe that raises is
    noted and retried: the box's tree can be mid-construction, and the
    question here is when it settles, not whether one read failed.
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        started = time.monotonic()
        try:
            value = probe()
        except xa11y.XA11yError as exc:
            timeline.note(f"{what}: {type(exc).__name__}: {exc}", started)
            value = None
        else:
            if time.monotonic() - started > 1.0:
                timeline.note(f"{what}: slow read", started)
        if value:
            timeline.note(f"{what}: yes", started)
            return value
        time.sleep(0.1)
    timeline.note(f"{what}: gave up after {timeout:.0f}s")
    return None


def _status(app: xa11y.App) -> str:
    return app.locator(STATUS).element().name or ""


def _dismiss_best_effort(app: xa11y.App) -> None:
    """Leave no box open for the suites that follow, whatever failed.

    Semantic actions only (tenet 2): the box's No button, then the window's
    own close. A box that survives both makes every later `button[...]`
    query of this shared app see a disabled main window, which is reported
    by those suites. Nothing further can be done here without synthetic
    input.
    """
    for _ in range(3):
        try:
            if not app.locator(BOX).elements():
                return
            no = app.locator(_in_box('button[name="No"]')).elements()
            if no:
                no[0].press()
            else:
                box = app.locator(BOX).element()
                if "close" in box.actions:
                    box.close()
        except xa11y.XA11yError:
            pass  # best effort; the test's own failure is the one to report
        time.sleep(1.0)


def test_press_that_opens_a_modal_returns_while_the_modal_is_open(app, app_name):
    if app_name != "winforms":
        pytest.skip("the modal-from-press fixture is the WinForms app's")

    button = app.locator('button[name="Show Message"]').element()
    before = _status(app)
    assert before.startswith("Message closed: "), before
    closed_before = int(before.split(":")[1].split()[0])

    timeline = _Timeline()
    press: dict[str, object] = {}

    def run_press() -> None:
        started = time.monotonic()
        try:
            button.press()
            press["outcome"] = "ok"
        except xa11y.XA11yError as exc:
            press["outcome"] = f"{type(exc).__name__} (delivery={exc.delivery}): {exc}"
        press["elapsed"] = time.monotonic() - started
        timeline.note(f"press returned: {press['outcome']}", started)

    worker = threading.Thread(target=run_press, name="press-show-message", daemon=True)
    timeline.note("press started")
    worker.start()

    try:
        box = _poll(timeline, "box listed", lambda: app.locator(BOX).elements(), PHASE)
        press_pending_at_box = worker.is_alive()
        timeline.note(f"press pending when box seen: {press_pending_at_box}")
        assert box, f"the MessageBox never appeared\n{timeline}"

        text = _poll(
            timeline,
            "box text read",
            lambda: app.locator(
                _in_box(f'static_text[name="{MODAL_TEXT}"]')
            ).elements(),
            PHASE,
        )
        assert text, f"the MessageBox's text could not be read\n{timeline}"

        showing = _poll(
            timeline,
            "main window reports the handler running",
            lambda: _status(app).startswith("Message showing: "),
            PHASE,
        )
        assert showing, f"the main window's label could not be read\n{timeline}"

        # The contract under test: the press comes back while the box is open.
        worker.join(timeout=max(0.0, PRESS_BOUND - (time.monotonic() - timeline.t0)))
        returned_while_open = not worker.is_alive()
        timeline.note(f"press returned while box open: {returned_while_open}")

        no = app.locator(_in_box('button[name="No"]')).element()
        started = time.monotonic()
        no.press()
        timeline.note("pressed No", started)

        gone = _poll(
            timeline, "box gone", lambda: not app.locator(BOX).elements(), PHASE
        )
        assert gone, f"the MessageBox did not close after No\n{timeline}"
        expected = f"Message closed: {closed_before + 1} (No)"
        updated = _poll(
            timeline, "handler returned", lambda: _status(app) == expected, PHASE
        )
        assert updated, (
            f"label never read {expected!r} (last {_status(app)!r})\n{timeline}"
        )

        # The original window takes actions again once the box is gone.
        ok = app.locator('button[name="OK"]')
        cancel = app.locator('button[name="Cancel"]')
        cancel_enabled = cancel.element().enabled
        started = time.monotonic()
        ok.press()
        cancel.wait_until(
            lambda n: n is not None and n.enabled != cancel_enabled, timeout=PHASE
        )
        ok.press()
        cancel.wait_until(
            lambda n: n is not None and n.enabled == cancel_enabled, timeout=PHASE
        )
        timeline.note("main window took two presses", started)
    finally:
        _dismiss_best_effort(app)
        worker.join(timeout=25.0)
        timeline.note(f"worker alive after cleanup: {worker.is_alive()}")

    assert returned_while_open, (
        f"press() did not return within {PRESS_BOUND}s while the modal it "
        f"opened was open\n{timeline}"
    )
    assert press.get("outcome") == "ok", f"press() failed: {press}\n{timeline}"
