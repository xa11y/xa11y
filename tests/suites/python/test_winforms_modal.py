"""A semantic press that opens a modal dialog (issue #744).

The WinForms app's "Show Message" button opens a modal ``MessageBox`` from
its click handler and returns only after the box is dismissed. WinForms'
button provider runs that handler inside UIA ``Invoke``, although
``IInvokeProvider::Invoke`` is documented to return without blocking.

Measured on the Windows runner: while that call is open the app answers no
UIA request, whether it addresses the box or the main window, and it stays
that way after UIA's 20 s transaction timeout ends the call on xa11y's side.
So nothing that goes through UIA can read or dismiss the box. The provider
runs ``Invoke`` on a worker and watches the window manager for a new window
over a disabled owner. When it sees one, ``press`` raises at once: a
``TimeoutError`` that names the dialog, with delivery ``unknown``.

The test checks that contract, then dismisses the box the way the error
says to (input simulation), and checks that the app answers again.

The press runs on a worker thread so that the test cannot hang if the
provider blocks again. Every step goes into a timeline that each assertion
message prints.
"""

from __future__ import annotations

import ctypes
import sys
import threading
import time

import pytest
import xa11y

MODAL = "xa11y Modal"
BUTTON = 'button[name^="Show Message"]'

# The press must come back while the box is open, well inside the provider's
# 20 s UIA transaction timeout, which is what ended it before #744.
PRESS_BOUND = 5.0
# How long the app may take to answer UIA again once the box is closed.
PHASE = 10.0

WM_COMMAND = 0x0111
IDNO = 7


def _user32():
    """A private user32 handle with explicit signatures.

    Without ``argtypes`` ctypes passes a 64-bit HWND as a C ``int``. A
    private ``WinDLL`` keeps these declarations from leaking into
    ``ctypes.windll.user32`` for other code in the process.
    """
    from ctypes import wintypes

    user32 = ctypes.WinDLL("user32", use_last_error=True)
    user32.EnumWindows.argtypes = [ctypes.c_void_p, wintypes.LPARAM]
    user32.GetWindowThreadProcessId.argtypes = [
        wintypes.HWND,
        ctypes.POINTER(wintypes.DWORD),
    ]
    user32.IsWindowVisible.argtypes = [wintypes.HWND]
    user32.InternalGetWindowText.argtypes = [
        wintypes.HWND,
        wintypes.LPWSTR,
        ctypes.c_int,
    ]
    user32.GetForegroundWindow.restype = wintypes.HWND
    user32.PostMessageW.argtypes = [
        wintypes.HWND,
        wintypes.UINT,
        wintypes.WPARAM,
        wintypes.LPARAM,
    ]
    return user32


class _Timeline:
    """Steps with their time since the press and their duration."""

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


def _win32_windows(pid: int, title: str) -> list[int]:
    """HWNDs of `pid`'s visible top-level windows titled `title`.

    Read through the window manager, not UIA, because UIA cannot reach the
    app while the box is open.
    """
    from ctypes import wintypes

    user32 = _user32()
    found: list[int] = []
    proc = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

    def visit(hwnd, _param):
        owner = wintypes.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid and user32.IsWindowVisible(hwnd):
            buffer = ctypes.create_unicode_buffer(256)
            user32.InternalGetWindowText(hwnd, buffer, 256)
            if buffer.value == title:
                found.append(hwnd)
        return True

    callback = proc(visit)
    user32.EnumWindows(ctypes.cast(callback, ctypes.c_void_p), 0)
    return found


def _foreground_title() -> str:
    user32 = _user32()
    buffer = ctypes.create_unicode_buffer(256)
    user32.InternalGetWindowText(user32.GetForegroundWindow(), buffer, 256)
    return buffer.value


def _close_box_without_uia(pid: int) -> bool:
    """Answer the box's No through its dialog procedure, for cleanup only.

    A box left open makes every later suite against this shared app wait out
    UIA's timeouts; the first run of this test wedged the JS suite that way.
    This is the test fixture tidying up, not a path xa11y takes. Returns
    whether a box was found.
    """
    boxes = _win32_windows(pid, MODAL)
    user32 = _user32()
    for hwnd in boxes:
        user32.PostMessageW(hwnd, WM_COMMAND, IDNO, 0)
    return bool(boxes)


def _poll(timeline: _Timeline, what: str, probe, timeout: float):
    """Call `probe` until it returns a truthy value; None at the deadline."""
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        started = time.monotonic()
        try:
            value = probe()
        except xa11y.XA11yError as exc:
            last = f"{type(exc).__name__}: {exc}"
            value = None
        if value:
            timeline.note(f"{what}: yes", started)
            return value
        time.sleep(0.1)
    timeline.note(f"{what}: gave up after {timeout:.0f}s (last error: {last})")
    return None


def _button_name(app: xa11y.App) -> str:
    return app.locator(BUTTON).element().name or ""


@pytest.mark.skipif(sys.platform != "win32", reason="WinForms runs on Windows only")
def test_press_that_opens_a_modal_reports_the_dialog_instead_of_blocking(app, app_name):
    if app_name != "winforms":
        pytest.skip("the modal-from-press fixture is the WinForms app's")

    button = app.locator(BUTTON).element()
    before = button.name or ""
    closed_before = 0
    if "closed " in before:
        closed_before = int(before.split("closed ")[1].split(":")[0])

    timeline = _Timeline()
    press: dict[str, object] = {}

    def run_press() -> None:
        started = time.monotonic()
        try:
            button.press()
            press["outcome"] = "ok"
        except xa11y.XA11yError as exc:
            press["error"] = exc
            press["outcome"] = f"{type(exc).__name__} (delivery={exc.delivery}): {exc}"
        timeline.note(f"press returned: {press['outcome']}", started)

    worker = threading.Thread(target=run_press, name="press-show-message", daemon=True)
    timeline.note("press started")
    worker.start()

    try:
        worker.join(timeout=PRESS_BOUND)
        returned = not worker.is_alive()
        box_open = bool(_win32_windows(app.pid, MODAL))
        timeline.note(
            f"press returned within {PRESS_BOUND}s: {returned}; box open: {box_open}"
        )
        assert returned, f"press() was still blocked after {PRESS_BOUND}s\n{timeline}"
        assert box_open, f"the press did not open the MessageBox\n{timeline}"

        error = press.get("error")
        assert isinstance(error, xa11y.TimeoutError), (
            f"expected a TimeoutError naming the dialog, got "
            f"{press['outcome']}\n{timeline}"
        )
        assert error.delivery == "unknown", f"a retry could click twice: {error!r}"
        assert error.pending and "UIA Invoke" in error.pending, error.pending
        assert error.last_observed and f'"{MODAL}"' in error.last_observed, (
            error.last_observed
        )

        # Dismiss the box the way the error says to: outside accessibility.
        timeline.note(f"foreground window: {_foreground_title()!r}")
        started = time.monotonic()
        xa11y.input_sim().press("n")
        timeline.note("sent N", started)

        expected = f"Show Message (closed {closed_before + 1}: No)"
        gone = _poll(
            timeline, "box gone", lambda: not _win32_windows(app.pid, MODAL), PHASE
        )
        assert gone, f"N did not dismiss the MessageBox\n{timeline}"
        answered = _poll(
            timeline,
            "app answers UIA again",
            lambda: _button_name(app) == expected,
            PHASE,
        )
        assert answered, f"the button never read {expected!r}\n{timeline}"

        # The original window takes actions again.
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
        if _close_box_without_uia(app.pid):
            timeline.note("cleanup closed a box left open")
            _poll(
                timeline,
                "cleanup: box gone",
                lambda: not _win32_windows(app.pid, MODAL),
                PHASE,
            )
            _poll(timeline, "cleanup: app answers", lambda: _button_name(app), PHASE)
        worker.join(timeout=25.0)
