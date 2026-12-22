"""Shared test session harness for xa11y integration tests.

Launches the test app once and runs all requested language suites against
it in sequence, so that the app process is not repeatedly spawned/torn down
between language suites.

CLI usage:
    python tests/harness/launch.py <app> [suite ...]

    <app>     one of: qt, gtk, cocoa, tauri, electron, accesskit, egui, winforms, wpf, uwp
    [suite]   optional subset: python js cli js-window python-window
              (default: all applicable)

Programmatic usage:
    from tests.harness.launch import run
    exit_code = run("qt", suites=["python", "js"])
"""

from __future__ import annotations

import argparse
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Sequence

# ---------------------------------------------------------------------------
# Repository layout helpers
# ---------------------------------------------------------------------------

PROJECT_ROOT = Path(__file__).resolve().parent.parent.parent

# How long to wait for the app to register with the accessibility API, and —
# separately — how long to then wait for its content to load. Two budgets, not
# one shared deadline: see _launch_app.
#
# Windows gets longer because both phases are measurably slower there and both
# have been observed to overrun. UIA registration for the egui app finished at
# the 30s boundary (the app was present in the very next enumeration), and
# WebView2 had not loaded the Tauri page within the residue the old shared
# deadline left it.
#
# `XA11Y_TEST_STARTUP_TIMEOUT` is read by tests/launchers.py too, which is how
# the pytest-xa11y suites get the same budget as this harness.
_DEFAULT_STARTUP_TIMEOUT = 60.0 if sys.platform == "win32" else 30.0
STARTUP_TIMEOUT = float(
    os.environ.get("XA11Y_TEST_STARTUP_TIMEOUT", _DEFAULT_STARTUP_TIMEOUT)
)

# Content readiness gets its own budget of the same size. Sharing one deadline
# with discovery meant a slow-registering app left readiness the 1-second floor.
CONTENT_READY_TIMEOUT = float(
    os.environ.get("XA11Y_TEST_CONTENT_TIMEOUT", STARTUP_TIMEOUT)
)

# Per-suite wall-clock budget. Every suite is a subprocess against the shared
# app, and a test that blocks in a native accessibility call waiting on a
# wedged app has no timeout to interrupt it — the suite would hang the whole
# cell (a macOS cell once ran out a suite for 35+ minutes). The budget turns
# that into a hard failure with the wedged suite named. Generous: the longest
# healthy suite (the python suite, ~100 tests) finishes in minutes.
SUITE_TIMEOUT_S = float(os.environ.get("XA11Y_TEST_SUITE_TIMEOUT", "900"))

# Apps with a real, activatable macOS window whose tests depend on holding the
# frontmost slot — input_sim delivers CGEvents to the frontmost app, and focus
# assertions read OS focus state. We actively claim the front before tests run
# (see pytest_xa11y.ensure_macos_frontmost) instead of reactively killing a
# hardcoded list of focus-stealing onboarding processes (issue #230). Cocoa is
# launched without --headless, so it is a regular (activatable) app like the
# rest. Excluded: accesskit (synthesises its own focus events; its macOS
# coverage is the Rust integ suite, and the Python harness skips all its
# suites on macOS anyway).
_MACOS_FRONTMOST_APPS = {"tauri", "qt", "electron", "egui", "cocoa"}


# ---------------------------------------------------------------------------
# App definitions
# ---------------------------------------------------------------------------

def _app_command(app: str) -> tuple[list[str], dict[str, str], list[str], str | None]:
    """Return (command, env_overrides, candidate_app_names, content_ready_selector) for the given app.

    Raises ValueError for unknown app names or platform-unsupported apps.
    """
    if app == "qt":
        script = str(PROJECT_ROOT / "test-apps" / "qt" / "app.py")
        return (
            [sys.executable, script],
            {"QT_ACCESSIBILITY": "1"},
            ["xa11y-qt-test-app", "xa11y", "python3", "python", "Python", "app.py"],
            None,
        )

    if app == "gtk":
        if sys.platform == "darwin":
            raise ValueError("gtk app is not supported on macOS")
        if sys.platform == "win32":
            raise ValueError("gtk app is not supported on Windows")
        script = str(PROJECT_ROOT / "test-apps" / "gtk" / "app.py")
        return (
            [sys.executable, script],
            {},
            ["xa11y-gtk-test-app", "gtk-test-app", "python3", "python", "Python", "app.py"],
            None,
        )

    if app == "cocoa":
        if sys.platform != "darwin":
            raise ValueError("cocoa app is only supported on macOS")
        binary = str(PROJECT_ROOT / "test-apps" / "cocoa" / "xa11y-cocoa-test-app")
        # No --headless: an accessory app can never be frontmost, and every
        # @pytest.mark.xa11y_frontmost test would skip (see _MACOS_FRONTMOST_APPS).
        return (
            [binary],
            {},
            ["xa11y-cocoa-test-app"],
            None,
        )

    if app == "tauri":
        binary = str(
            PROJECT_ROOT / "test-apps" / "tauri" / "target" / "debug" / "xa11y-tauri-test-app"
        )
        return (
            [binary],
            {},
            ["xa11y-tauri-test-app"],
            'button[name="OK"]',
        )

    if app == "electron":
        modules = PROJECT_ROOT / "test-apps" / "electron" / "node_modules"
        # `.bin` holds a shell wrapper on Windows, which a process can't start.
        electron_bin = str(
            modules / "electron" / "dist" / "electron.exe"
            if sys.platform == "win32"
            else modules / ".bin" / "electron"
        )
        main_js = str(PROJECT_ROOT / "test-apps" / "electron" / "main.js")
        return (
            [electron_bin, main_js, "--no-sandbox", "--force-renderer-accessibility"],
            {},
            # macOS registers the bundle's CFBundleName ("Electron"), not the
            # name main.js sets (observed in the #511 macos-latest cell).
            ["xa11y-electron-test-app", "electron", "Electron"],
            'button[name="OK"]',
        )

    if app == "accesskit":
        # The AccessKit test app is part of the Cargo workspace and is built
        # by `cargo build -p xa11y-test-app`. The binary lands in the workspace
        # target directory. We do NOT build it here — the caller is responsible
        # for ensuring it exists (mirrors scripts/run_js_tests.sh).
        binary = str(PROJECT_ROOT / "target" / "debug" / "xa11y-test-app")
        return (
            [binary, "--headless"],
            {},
            ["xa11y-test-app", "xa11y Test App"],
            None,
        )

    if app == "egui":
        # The egui test app sits outside the Cargo workspace (its eframe
        # dependency tree is heavy and slows workspace-wide builds). Build
        # it explicitly via `cargo build --manifest-path test-apps/egui/Cargo.toml`.
        binary = str(
            PROJECT_ROOT / "test-apps" / "egui" / "target" / "debug" / "xa11y-egui-test-app"
        )
        return (
            [binary],
            {},
            ["xa11y-egui-test-app"],
            'button[name="OK"]',
        )

    if app == "winforms":
        if sys.platform != "win32":
            raise ValueError("winforms app is only supported on Windows")
        # Built by `dotnet build test-apps/winforms` (the caller's job — CI has
        # a build step, scripts/run_app_suite.sh builds it locally). The
        # `net8.0-windows` path segment must track TargetFramework in
        # test-apps/winforms/xa11y-winforms-test-app.csproj.
        binary = str(
            PROJECT_ROOT
            / "test-apps"
            / "winforms"
            / "bin"
            / "Debug"
            / "net8.0-windows"
            / "xa11y-winforms-test-app.exe"
        )
        return (
            [binary],
            {},
            ["xa11y-winforms-test-app"],
            'button[name="OK"]',
        )

    if app == "wpf":
        if sys.platform != "win32":
            raise ValueError("wpf app is only supported on Windows")
        # Built by `dotnet build test-apps/wpf` (the caller's job — CI has a
        # build step, scripts/run_app_suite.sh builds it locally). The
        # `net8.0-windows` path segment must track TargetFramework in
        # test-apps/wpf/xa11y-wpf-test-app.csproj.
        binary = str(
            PROJECT_ROOT
            / "test-apps"
            / "wpf"
            / "bin"
            / "Debug"
            / "net8.0-windows"
            / "xa11y-wpf-test-app.exe"
        )
        return (
            [binary],
            {},
            ["xa11y-wpf-test-app"],
            'button[name="OK"]',
        )

    if app == "uwp":
        if sys.platform != "win32":
            raise ValueError("uwp app is only supported on Windows")
        # Built, signed and installed by test-apps/uwp/build.ps1 + install.ps1
        # (the caller's job — CI has steps for both). A UWP app cannot be
        # started by running its executable: the shell activates it by
        # AppUserModelID, so the command is the activation helper, which
        # prints the app's PID and exits. _launch_app special-cases it.
        #
        return (
            _UWP_LAUNCH_COMMAND,
            {},
            ["xa11y UWP Test"],
            'button[name="OK"]',
        )

    raise ValueError(
        f"Unknown app: {app!r}. "
        f"Supported: qt, gtk, cocoa, tauri, electron, accesskit, egui, winforms, wpf, uwp"
    )


# Activates the installed UWP test app by AUMID and prints its PID; see
# test-apps/uwp/launch.ps1. Windows PowerShell rather than pwsh, because it is
# in-box on every Windows machine.
_UWP_LAUNCH_COMMAND = [
    "powershell.exe",
    "-NoProfile",
    "-NonInteractive",
    "-ExecutionPolicy",
    "Bypass",
    "-File",
    str(PROJECT_ROOT / "test-apps" / "uwp" / "launch.ps1"),
]


class ActivatedProcess:
    """A ``Popen``-shaped handle on a process the shell started for us.

    A UWP app is activated by the shell (``IApplicationActivationManager``),
    so this harness is not its parent and has no ``Popen`` for it. This wraps
    the PID the activation returned in the subset of the ``Popen`` interface
    the harness uses — ``pid``, ``poll``, ``wait``, ``terminate``, ``kill``,
    ``returncode`` and empty ``stdout``/``stderr`` — over a Win32 process
    handle, opened once so the PID cannot be recycled out from under it.
    """

    _SYNCHRONIZE = 0x00100000
    _PROCESS_TERMINATE = 0x0001
    _PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    _STILL_ACTIVE = 259
    _WAIT_TIMEOUT = 0x102
    _INFINITE = 0xFFFFFFFF

    stdout = None
    stderr = None

    def __init__(self, pid: int) -> None:
        import ctypes
        from ctypes import wintypes

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        k32.OpenProcess.restype = wintypes.HANDLE
        k32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
        k32.GetExitCodeProcess.restype = wintypes.BOOL
        k32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
        k32.WaitForSingleObject.restype = wintypes.DWORD
        k32.TerminateProcess.argtypes = [wintypes.HANDLE, wintypes.UINT]
        k32.TerminateProcess.restype = wintypes.BOOL
        self._ctypes = ctypes
        self._wintypes = wintypes
        self._k32 = k32
        handle = k32.OpenProcess(
            self._SYNCHRONIZE | self._PROCESS_TERMINATE | self._PROCESS_QUERY_LIMITED_INFORMATION,
            False,
            pid,
        )
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        self._handle = handle
        self.pid = pid
        self.returncode: int | None = None

    def poll(self) -> int | None:
        if self.returncode is None:
            code = self._wintypes.DWORD()
            if not self._k32.GetExitCodeProcess(self._handle, self._ctypes.byref(code)):
                raise self._ctypes.WinError(self._ctypes.get_last_error())
            if code.value != self._STILL_ACTIVE:
                self.returncode = code.value
        return self.returncode

    def wait(self, timeout: float | None = None) -> int:
        ms = self._INFINITE if timeout is None else int(timeout * 1000)
        if self._k32.WaitForSingleObject(self._handle, ms) == self._WAIT_TIMEOUT:
            raise subprocess.TimeoutExpired(f"pid {self.pid}", timeout or 0)
        rc = self.poll()
        assert rc is not None, "process handle signalled but the process reports STILL_ACTIVE"
        return rc

    def terminate(self) -> None:
        # Termination of an already-exited process fails with ACCESS_DENIED;
        # that is the outcome we wanted, so only a live process's failure
        # counts.
        if not self._k32.TerminateProcess(self._handle, 1) and self.poll() is None:
            raise self._ctypes.WinError(self._ctypes.get_last_error())

    kill = terminate


def _activate_uwp_app(command: list[str]) -> ActivatedProcess:
    """Run the UWP activation helper and wrap the PID it prints."""
    result = subprocess.run(command, capture_output=True, text=True, timeout=120)
    lines = result.stdout.strip().splitlines()
    if result.returncode != 0 or not lines or not lines[-1].strip().isdigit():
        raise RuntimeError(
            f"UWP activation failed (exit {result.returncode}): {' '.join(command)}\n"
            f"Is the package installed? Run test-apps/uwp/build.ps1, then install.ps1.\n"
            f"stdout: {result.stdout}\nstderr: {result.stderr}"
        )
    return ActivatedProcess(int(lines[-1].strip()))


# ---------------------------------------------------------------------------
# Linux accessibility setup
# ---------------------------------------------------------------------------

def _setup_linux_a11y() -> None:
    """Spawn AT-SPI2 infrastructure and enable accessibility on Linux.

    Delegates to scripts/setup_linux_a11y.sh — the single source of truth for
    AT-SPI bring-up, shared with the standalone shell harnesses and the
    setup-a11y CI action. The daemons it backgrounds survive past the script's
    own exit, so they stay up for the suites we launch afterwards.

    Only called when a D-Bus session exists and the environment hasn't already
    been prepared (XA11Y_A11Y_READY). When CI's setup-a11y action — or a
    wrapping `source scripts/setup_linux_a11y.sh` — already brought AT-SPI up,
    we skip this so we don't start a second copy of the daemons.
    """
    # These three flags must live in *our* process env (and our children's), so
    # set them here rather than relying on the sourced script's exports, which
    # wouldn't propagate back across the subprocess boundary.
    os.environ["NO_AT_BRIDGE"] = "0"
    os.environ["AT_SPI_CLIENT"] = "true"
    os.environ["ACCESSIBILITY_ENABLED"] = "1"

    script = PROJECT_ROOT / "scripts" / "setup_linux_a11y.sh"
    subprocess.run(["bash", str(script)], check=False)


# ---------------------------------------------------------------------------
# App launch + accessibility discovery
# ---------------------------------------------------------------------------

def _content_state(app: "xa11y.App", selector: str) -> str:
    """One-line summary of the content-ready element's current state."""
    try:
        el = app.locator(selector).element()
        return (
            f"{el.role} {el.name!r} visible={el.visible} "
            f"enabled={el.enabled} bounds={el.bounds}"
        )
    except Exception as exc:  # noqa: BLE001 - a diagnostic must never fail a run
        return f"<unreadable: {exc!r}>"


def _print_content_state(app: "xa11y.App", selector: str, label: str) -> None:
    """Log the state of the content-ready element.

    An attached element is not necessarily an actionable one, and the gap
    between the two is invisible at launch: a cell whose tree reads correctly
    but reports the content ``visible=false`` looks like a healthy start and
    only surfaces minutes later, as a wall of actionability timeouts in the
    first suite that presses anything.

    Sampling it per suite rather than once at launch is what distinguishes
    "came up wrong" from "went wrong partway through", which is a real
    distinction: the windows-latest Tauri cell comes up with the content
    visible, presses it successfully in the first suite, and then reports it
    invisible for the rest of the run.
    """
    print(f"Content state ({label}): {_content_state(app, selector)}")


def _launch_app(
    app: str, *, large_tree: bool = False,
) -> tuple[subprocess.Popen[bytes], str, int | None]:
    """Start the test app subprocess and wait for it to become visible.

    Returns (cleanup_proc, discovered_app_name, discovered_app_pid).

    Raises RuntimeError if the app does not appear within STARTUP_TIMEOUT.
    """
    command, env_overrides, app_names, content_ready_selector = _app_command(app)
    if large_tree:
        assert app == "electron"
        command.append("--large-tree")
        content_ready_selector = 'button[name="End of library"]'

    env = os.environ.copy()
    env.update(env_overrides)

    print(f"Launching {app} test app: {' '.join(command)}")
    if app == "uwp":
        proc = _activate_uwp_app(command)
        print(f"Activated UWP app: pid={proc.pid}")
    else:
        proc = subprocess.Popen(
            command,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

    import xa11y  # imported late so the module is optional for callers that don't need it

    # Discovery is a single waited call: `App.find` polls the accessibility
    # API internally, so the harness no longer hand-rolls a retry loop. Match
    # on the PID we just launched *or* any of the platform's candidate names
    # (the process name on Linux/macOS, the executable's file stem on
    # Windows) — matching either absorbs the per-platform registration races
    # in one place.
    def _is_test_app(candidate: "xa11y.App") -> bool:
        return candidate.pid == proc.pid or candidate.name in app_names

    started = time.monotonic()
    try:
        app = xa11y.App.find(_is_test_app, timeout=STARTUP_TIMEOUT)
    except xa11y.PermissionDeniedError:
        # No lookup happened: the provider could not be constructed because
        # accessibility (or, on macOS 26+, Screen Recording) is not granted to
        # this process. That is neither "crashed on launch" nor "never
        # registered", so report it as itself rather than wrapping it in a
        # launch failure — but reap the app we spawned, because `run()`'s
        # `finally` only sees a `proc` this function returned.
        _kill_app(proc)
        raise
    except (
        xa11y.SelectorNotMatchedError,
        xa11y.PlatformError,
        # A discovery call that ran out a UIA / AT-SPI timeout (#599). It ends
        # `App.find` early, so the elapsed time below is not the budget.
        xa11y.TimeoutError,
    ) as exc:
        elapsed = time.monotonic() - started
        native_wait = "not a Linux fixture"
        if sys.platform == "linux" and proc.poll() is None:
            # #638: collect wait resources before App.list or teardown changes
            # the evidence. A failed diagnostic must preserve the native error.
            try:
                if __package__:
                    from .linux_process_diagnostics import collect
                else:  # Direct `python tests/harness/launch.py` entry point.
                    from linux_process_diagnostics import collect
                native_wait = collect(proc.pid)
            except Exception as diagnostic_error:  # noqa: BLE001
                native_wait = f"<diagnosis failed: {diagnostic_error!r}>"
        # Distinguish "app crashed on launch" from "app never registered".
        if proc.poll() is not None:
            out = proc.stdout.read().decode() if proc.stdout else ""
            err = proc.stderr.read().decode() if proc.stderr else ""
            raise RuntimeError(
                f"Test app (pid={proc.pid}) exited early (code {proc.returncode}).\n"
                f"stdout: {out}\nstderr: {err}"
            ) from exc
        try:
            app_list = [(a.name, a.pid) for a in xa11y.App.list()]
        except Exception as list_exc:  # reported in the message, not swallowed
            app_list = f"<failed to list: {type(list_exc).__name__}: {list_exc}>"
        _kill_app(proc)
        out = proc.stdout.read().decode() if proc.stdout else ""
        err = proc.stderr.read().decode() if proc.stderr else ""
        raise RuntimeError(
            f"Test app (pid={proc.pid}) not found: discovery ended after "
            f"{elapsed:.1f}s of its {STARTUP_TIMEOUT}s budget.\n"
            f"Last error: {exc}\n"
            f"Native wait evidence: {native_wait}\n"
            f"Available apps: {app_list}\n"
            f"stdout: {out}\nstderr: {err}"
        ) from exc

    discovered_name = app.name or app_names[0]
    print(f"Test app visible: {discovered_name!r} (app pid={app.pid}, launcher pid={proc.pid})")

    # Wait for content to be ready if a selector was specified — again one
    # library call (`wait_attached`) rather than a manual poll loop.
    #
    # Its own budget, not `deadline - now`. Discovery and readiness used to
    # share one deadline, so an app that took most of the startup budget to
    # register left the content wait its 1-second floor. On Windows that is
    # what happened: WebView2 had not painted the Tauri page inside one
    # second, the gate gave up, and the suites then ran against a window
    # holding nothing but Minimize/Maximize/Close.
    if content_ready_selector is not None:
        print(f"Waiting for content: {content_ready_selector!r}")
        try:
            app.locator(content_ready_selector).wait_attached(
                timeout=CONTENT_READY_TIMEOUT
            )
        except (xa11y.SelectorNotMatchedError, xa11y.TimeoutError, xa11y.PlatformError) as exc:
            # Fail, rather than warn and continue. "Proceeding anyway" turned
            # one clear "the app never became ready" into a scatter of
            # unrelated-looking test failures in whichever suite ran first,
            # while the app finished loading behind them — the same shape as
            # issue #327, where a cell reported on work it had not really
            # done. A gate that continues is not a gate.
            try:
                tree = app.dump(max_depth=8)
            except Exception:  # noqa: BLE001 - diagnosis only
                tree = "<tree unavailable>"
            _kill_app(proc)
            raise RuntimeError(
                f"Test app (pid={proc.pid}) started but its content never became "
                f"ready: selector {content_ready_selector!r} did not resolve within "
                f"{CONTENT_READY_TIMEOUT:.0f}s.\n"
                f"Raise XA11Y_TEST_CONTENT_TIMEOUT if this machine is simply slow.\n"
                f"Last error: {exc}\n"
                f"Tree at give-up:\n{tree}"
            ) from exc
        _print_content_state(app, content_ready_selector, "after launch")

    # macOS: claim the frontmost slot before handing the app to the suites, so
    # input_sim/focus tests aren't silently misdirected to whatever onboarding
    # process the runner image booted with (issue #230).
    if sys.platform == "darwin" and app in _MACOS_FRONTMOST_APPS:
        # Imported lazily and only on macOS: this module also runs on a bare
        # interpreter (cargo xtask test-harness) where pytest-xa11y need not
        # be installed.
        from pytest_xa11y import ensure_macos_frontmost

        print(f"Ensuring test app (pid={proc.pid}) is frontmost (macOS)...")
        ok, detail = ensure_macos_frontmost(proc.pid)
        if not ok:
            _kill_app(proc)
            raise RuntimeError(detail)
        print("Test app is frontmost.")

    return proc, discovered_name, app.pid


def _kill_app(proc: subprocess.Popen[bytes]) -> None:
    """Terminate the app process gracefully, escalating to SIGKILL if needed."""
    try:
        if sys.platform == "win32":
            proc.terminate()
        else:
            proc.send_signal(signal.SIGTERM)
        proc.wait(timeout=5)
    except (ProcessLookupError, subprocess.TimeoutExpired):
        proc.kill()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass


# ---------------------------------------------------------------------------
# CLI binary discovery
# ---------------------------------------------------------------------------

# `cargo build` emits `xa11y.exe` on Windows and bare `xa11y` everywhere else.
# Probing without the suffix meant the CLI suite never once ran on a Windows
# matrix cell (issue #327). `shutil.which` applies PATHEXT itself, so only the
# explicit target/ probes below need the suffix.
EXE_SUFFIX = ".exe" if sys.platform == "win32" else ""
CLI_BINARY_NAME = f"xa11y{EXE_SUFFIX}"


def cli_binary_candidates() -> list[Path]:
    """The explicit build-output paths probed for the xa11y CLI, in order."""
    return [
        PROJECT_ROOT / "target" / "debug" / CLI_BINARY_NAME,
        PROJECT_ROOT / "target" / "release" / CLI_BINARY_NAME,
    ]


def find_cli_binary() -> str | None:
    """Return the path to the xa11y CLI binary, or None if not found.

    Public because tests/suites/cli/conftest.py resolves the CLI through this
    same function. It previously ran its own independent discovery, so the
    binary the harness located had no effect on what the suite actually
    executed — which is part of why the Windows suffix bug stayed invisible.
    """
    for candidate in cli_binary_candidates():
        if candidate.is_file():
            return str(candidate)
    # Not a fallback in the tenet-1 sense: this is the last step of one
    # tool-discovery probe, and coming up empty is a hard error at every call
    # site (see cli_binary_not_found_message).
    return shutil.which("xa11y")


# ── CLI entry points ─────────────────────────────────────────────────────────
#
# The same Rust CLI is reachable three ways: the `xa11y` binary, the Python
# console script (`xa11y._cli` -> `_cli_main`), and the Node bin
# (`xa11y-js/bin/xa11y.js` -> `cliMain`). All three forward argv into
# `cli::run_main`, so they are supposed to agree on commands, output, and exit
# codes. Nothing verified that until the MCP suite, which runs against every
# entry point that is built.


def python_cli_command() -> list[str] | None:
    """Command for the Python console script, if the wheel is importable."""
    probe = subprocess.run(
        [sys.executable, "-c", "import xa11y._native"],
        capture_output=True,
        timeout=60,
    )
    if probe.returncode != 0:
        return None
    return [sys.executable, "-m", "xa11y._cli"]


def js_cli_command() -> list[str] | None:
    """Command for the Node bin, if the native addon has been built.

    `native.js` is generated by `napi build` and gitignored, so its absence
    means "not built in this checkout", not "broken".
    """
    bin_script = PROJECT_ROOT / "xa11y-js" / "bin" / "xa11y.js"
    native = PROJECT_ROOT / "xa11y-js" / "native.js"
    if not (bin_script.is_file() and native.is_file()):
        return None
    node = shutil.which("node")
    if node is None:
        return None
    return [node, str(bin_script)]


def cli_entry_points() -> dict[str, list[str] | None]:
    """Every launcher for the CLI, mapped to its command prefix.

    A value of `None` means that launcher is not built in this checkout. The
    caller decides whether that is acceptable: the MCP suite reports which
    ones it exercised, and fails outright when `XA11Y_REQUIRE_ALL_CLI` is set
    (CI does set it) so a cell cannot quietly test one launcher and look like
    it tested three.
    """
    rust = find_cli_binary()
    return {
        "rust": [rust] if rust else None,
        "python": python_cli_command(),
        "js": js_cli_command(),
    }


def cli_binary_not_found_message() -> str:
    """Explain exactly where the CLI was looked for and how to produce it."""
    probed = "\n".join(f"  - {p}" for p in cli_binary_candidates())
    return (
        f"xa11y CLI binary ({CLI_BINARY_NAME}) not found. Probed:\n"
        f"{probed}\n"
        f"  - 'xa11y' on PATH\n"
        f"Build it with: cargo build -p xa11y"
    )


# ---------------------------------------------------------------------------
# Suite runner
# ---------------------------------------------------------------------------

def _suite_command(suite: str, report_path: Path) -> list[str]:
    """Build the command to run a suite, writing a junit report to report_path.

    Every suite reports in junit XML so the same "did this actually run
    anything?" guard applies to all three (see _check_suite_ran_tests). JS test
    files are listed explicitly because Node's ``--test`` flag does not
    auto-discover files in a directory on all supported versions.
    """
    if suite == "python":
        return [
            sys.executable, "-m", "pytest", "tests/suites/python/", "-v", "-rxXs",
            "-m", "not window_mutating",
            f"--junitxml={report_path}",
        ]
    if suite == "python-window":
        # The mutating window verbs live in their own pytest run, ordered
        # after every other suite: the harness runs all suites against one
        # shared app instance, and minimize/restore/resize churn the
        # UIA/AX cache in a way that made the *next* suite's action tests
        # flaky (see tests/suites/python/test_window_mutating.py).
        return [
            sys.executable, "-m", "pytest",
            "tests/suites/python/test_window_mutating.py", "-v", "-rxXs",
            "-m", "window_mutating",
            f"--junitxml={report_path}",
        ]
    if suite == "cli":
        return [
            sys.executable, "-m", "pytest", "tests/suites/cli/", "-v", "-rxXs",
            f"--junitxml={report_path}",
        ]
    if suite == "js":
        js_files = sorted(
            str(p.relative_to(PROJECT_ROOT))
            for p in (PROJECT_ROOT / "tests" / "suites" / "js").glob("*.test.js")
            if "mutating" not in p.name
        )
        # Two reporters: `spec` keeps the human-readable log on stdout (the
        # default reporter is replaced as soon as --test-reporter is passed),
        # `junit` gives us the machine-readable copy to audit.
        # The files drive one app: serialize them so action tests cannot
        # change focus, values or tree structure during another file's reads.
        return [
            "node", "--test", "--test-concurrency=1",
            "--test-reporter=spec", "--test-reporter-destination=stdout",
            "--test-reporter=junit", f"--test-reporter-destination={report_path}",
            *js_files,
        ]
    if suite == "js-window":
        # Same final-position rationale as the python-window suite; see
        # tests/suites/js/07_window_mutating.test.js.
        js_files = [
            str(
                (PROJECT_ROOT / "tests" / "suites" / "js" / "07_window_mutating.test.js")
                .relative_to(PROJECT_ROOT)
            )
        ]
        return [
            "node", "--test", "--test-concurrency=1",
            "--test-reporter=spec", "--test-reporter-destination=stdout",
            "--test-reporter=junit", f"--test-reporter-destination={report_path}",
            *js_files,
        ]
    raise ValueError(f"Unknown suite: {suite!r}")


def _check_suite_ran_tests(suite: str, report_path: Path) -> int:
    """Guard against a matrix cell silently running zero tests.

    pytest exits 5 when it *collects* nothing, which already fails the cell.
    The subtler gap: a run where every collected test was skipped exits 0 and
    looks green while covering nothing. Parse the junit report and require at
    least one executed (non-skipped) test.

    Counting is done over ``<testcase>`` elements rather than the ``tests=`` /
    ``skipped=`` attributes of ``<testsuite>``, because Node's junit reporter
    emits top-level test cases as direct children of ``<testsuites>`` with no
    enclosing ``<testsuite>`` at all. Per-case counting is correct for both
    pytest's and Node's output.

    Returns 0 when the suite really executed tests, 1 otherwise.
    """
    try:
        root = ET.parse(report_path).getroot()
    except (ET.ParseError, OSError) as exc:
        print(
            f"ERROR: {suite} suite produced no readable junit report "
            f"({exc}); cannot verify that any tests ran."
        )
        return 1

    cases = list(root.iter("testcase"))
    total = len(cases)
    skipped = sum(1 for case in cases if case.find("skipped") is not None)

    if total == 0:
        print(f"ERROR: {suite} suite reported zero collected tests.")
        return 1
    if skipped >= total:
        print(
            f"ERROR: {suite} suite skipped all {total} collected tests — "
            f"this matrix cell exercised nothing."
        )
        return 1
    print(f"{suite} suite executed {total - skipped} tests ({skipped} skipped).")
    return 0


def declared_suite_skips(app: str) -> set[str]:
    """Suites this app deliberately does not run, by design.

    A skip listed here is a *declared* one: it shows up in the end-of-run
    ledger as an intentional exclusion. Anything else that fails to run is an
    error, never a warning (issue #327).

    The AccessKit app's widget schema differs from the shared OK-button
    fixtures, so the CLI and JS suites (which have their own AccessKit
    coverage) stay skipped for it.

    The Python suite IS wired up for AccessKit (full APP_CONFIGS entry:
    Submit/Cancel schema, single checkbox, no dialog), but only on Linux.
    Linux is the one platform where AccessKit's AT-SPI bridge (accesskit_unix)
    is exercised, and where its hardcoded "click"-not-"toggle" action naming
    makes the toggle()-via-press fallback in xa11y-linux/src/atspi.rs
    load-bearing — exactly the gap that went uncaught before (see
    tests/matrix.yaml accesskit_python_compat_on_linux). On macOS/Windows the
    Rust integ suite remains the canonical AccessKit coverage, so the Python
    suite is skipped there.
    """
    if app != "accesskit":
        return set()
    # The mutating window suites target the same bindings as their plain
    # siblings, so they inherit the same declared skips: the CLI/JS surfaces
    # never run for AccessKit, and the Python surface runs on Linux only.
    skips = {"cli", "js", "js-window"}
    if sys.platform != "linux":
        skips.update({"python", "python-window"})
    return skips


# Ledger statuses, printed in the end-of-run recap.
_RAN = "ran"
_DECLARED_SKIP = "skipped (declared)"
_DID_NOT_RUN = "DID NOT RUN"


def _print_ledger(app: str, ledger: list[tuple[str, str, str]]) -> None:
    """Print what each requested suite actually did.

    The whole point of issue #327 is that "the CLI suite never ran" was
    indistinguishable from "the CLI suite is not part of this cell". This
    recap states the outcome of every requested suite explicitly, so a cell
    that quietly stops covering something is visible in the log even before
    the non-zero exit code lands.
    """
    width = max(len(name) for name, _, _ in ledger)
    print(f"\n=== suite ledger for {app} ===")
    for name, status, detail in ledger:
        line = f"  {name:<{width}}  {status}"
        if detail:
            line += f" — {detail}"
        print(line)


def _sample_content_state(pid: int | None, selector: str | None, label: str) -> None:
    """Print the content element's state between suites, if there is one.

    Re-resolves the app rather than holding a handle across the suite runs:
    each suite is a subprocess talking to the same app, and a stale handle
    would report what we last saw rather than what is true now.
    """
    if selector is None:
        return
    if pid is None:
        print(f"Content state ({label}): <discovered app has no PID>")
        return
    import xa11y

    try:
        app = xa11y.App.find(lambda a: a.pid == pid, timeout=5.0)
    except Exception as exc:  # noqa: BLE001 - a diagnostic must never fail a run
        print(f"Content state ({label}): <app not resolvable: {exc!r}>")
        return
    _print_content_state(app, selector, label)


def _run_suites(
    app: str,
    suites: list[str],
    proc: subprocess.Popen[bytes],
    discovered_name: str,
    discovered_pid: int | None,
    content_ready_selector: str | None = None,
) -> int:
    """Run each requested suite serially and return the worst exit code."""
    env = os.environ.copy()
    env["XA11Y_TEST_APP"] = app
    # The accessible app may be a child of the launcher (notably Electron).
    # Keep proc for cleanup, but attach suites to the app discovery proved.
    if discovered_pid is None:
        env.pop("XA11Y_TEST_APP_PID", None)
    else:
        env["XA11Y_TEST_APP_PID"] = str(discovered_pid)
    if isinstance(proc, ActivatedProcess):
        # The UWP app's own process, for the tests that check xa11y attributes
        # the frame to it (tests/suites/python/test_uwp.py).
        env["XA11Y_UWP_APP_PID"] = str(proc.pid)
    env["XA11Y_TEST_APP_NAME"] = discovered_name

    worst_rc = 0
    ledger: list[tuple[str, str, str]] = []

    declared_skips = declared_suite_skips(app)

    for suite in suites:
        if suite in declared_skips:
            print(
                f"\nSkipping {suite} suite for {app} "
                f"(see declared_suite_skips in tests/harness/launch.py)"
            )
            ledger.append((suite, _DECLARED_SKIP, f"declared for {app}"))
            continue

        if suite == "cli":
            # A requested suite whose prerequisites are missing is an error,
            # not a warning. This used to `continue` with a WARNING line, which
            # is how the CLI suite went four Windows matrix cells and an
            # unknown number of runs without ever executing (issue #327).
            cli_bin = find_cli_binary()
            if cli_bin is None:
                print(f"\nERROR: cannot run the cli suite against {app}.")
                print(cli_binary_not_found_message())
                ledger.append((suite, _DID_NOT_RUN, "xa11y CLI binary not found"))
                worst_rc = max(worst_rc, 1)
                continue
            print(f"\nUsing xa11y CLI: {cli_bin}")
            suite_env = {**env, "XA11Y_CLI": cli_bin}
        else:
            suite_env = env

        fd, report_name = tempfile.mkstemp(prefix=f"xa11y-{suite}-junit-", suffix=".xml")
        os.close(fd)
        report_path = Path(report_name)
        cmd = _suite_command(suite, report_path)

        _sample_content_state(discovered_pid, content_ready_selector, f"before {suite}")
        print(f"\n=== Running {suite} suite against {app} ===\n")
        try:
            result = subprocess.run(cmd, env=suite_env, cwd=str(PROJECT_ROOT), timeout=SUITE_TIMEOUT_S)
        except subprocess.TimeoutExpired:
            # A suite that outlives the budget is wedged — either the app's
            # accessibility backend stopped answering (blocking AX calls have
            # no interruptible timeout of their own) or the suite's own poll
            # loop is stuck. The app is in an unknown state, so stop it here:
            # running the remaining suites against it would each burn their
            # own full budget failing the same way.
            print(
                f"\nERROR: {suite} suite exceeded {SUITE_TIMEOUT_S:.0f}s and was killed; "
                f"the {app} app looks wedged, aborting the remaining suites."
            )
            _kill_app(proc)
            ledger.append((suite, _RAN, f"failed (timeout after {SUITE_TIMEOUT_S:.0f}s)"))
            for rest in suites[suites.index(suite) + 1 :]:
                if rest in declared_skips:
                    continue
                ledger.append((rest, _DID_NOT_RUN, "aborted: earlier suite timed out (app wedged)"))
            worst_rc = max(worst_rc, 1)
            break
        _sample_content_state(discovered_pid, content_ready_selector, f"after {suite}")
        rc = result.returncode
        if rc == 0:
            rc = _check_suite_ran_tests(suite, report_path)
        report_path.unlink(missing_ok=True)

        if rc != 0:
            print(f"\n--- {suite} suite exited with code {rc} ---")
            ledger.append((suite, _RAN, f"failed (exit {rc})"))
        else:
            ledger.append((suite, _RAN, ""))
        if rc > worst_rc:
            worst_rc = rc

    if ledger:
        _print_ledger(app, ledger)

    return worst_rc


# ---------------------------------------------------------------------------
# Public API
# ---------------------------------------------------------------------------

VALID_APPS = (
    "qt",
    "gtk",
    "cocoa",
    "tauri",
    "electron",
    "accesskit",
    "egui",
    "winforms",
    "wpf",
    "uwp",
)
VALID_SUITES = ("python", "js", "cli", "js-window", "python-window")
# The mutating window suites deliberately run last: every suite shares one
# app process, and window-state verbs churn the UIA/AX cache in a way that
# made a following suite's action tests flaky.
#
# js-window runs before python-window because the Cocoa python-window suite
# ends by entering fullscreen and the harness window server never completes
# the exit transition (see test_fullscreen_state_enters_and_reads_true),
# leaving the app fullscreen for whatever runs after it. python-window is
# last so the fullscreen state is the final thing the harness observes
# before tearing the app down.
DEFAULT_SUITES = list(VALID_SUITES)


def run(app_name: str, suites: Sequence[str] | None = None) -> int:
    """Launch app_name, run suites against it, then stop the app.

    Args:
        app_name: One of the supported app identifiers.
        suites:   Ordered list of suite names to run. Defaults to all five.

    Returns:
        The worst (highest) exit code from all suite runs, or 0 if all passed.
    """
    if app_name not in VALID_APPS:
        raise ValueError(f"Unknown app {app_name!r}. Valid apps: {', '.join(VALID_APPS)}")

    suite_list = list(suites) if suites is not None else DEFAULT_SUITES
    for s in suite_list:
        if s not in VALID_SUITES:
            raise ValueError(f"Unknown suite {s!r}. Valid suites: {', '.join(VALID_SUITES)}")

    if (
        sys.platform == "linux"
        and os.environ.get("DBUS_SESSION_BUS_ADDRESS")
        and not os.environ.get("XA11Y_A11Y_READY")
    ):
        _setup_linux_a11y()

    proc: subprocess.Popen[bytes] | None = None
    try:
        proc, discovered_name, discovered_pid = _launch_app(app_name)
        _, _, _, content_ready_selector = _app_command(app_name)
        return _run_suites(
            app_name, suite_list, proc, discovered_name, discovered_pid, content_ready_selector
        )
    except KeyboardInterrupt:
        print("\nInterrupted by user.")
        return 130
    finally:
        if proc is not None:
            _kill_app(proc)
            print(f"Test app (pid={proc.pid}) stopped.")


# ---------------------------------------------------------------------------
# CLI entry point
# ---------------------------------------------------------------------------

def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="python tests/harness/launch.py",
        description=(
            "Launch a test app once and run all requested language suites "
            "against it, then shut the app down."
        ),
    )
    parser.add_argument(
        "app",
        choices=VALID_APPS,
        help="Which test app to launch.",
    )
    parser.add_argument(
        "suites",
        nargs="*",
        metavar="suite",
        help=(
            f"Suites to run: {', '.join(VALID_SUITES)}. "
            "Defaults to all five if omitted."
        ),
    )
    return parser


def main(argv: list[str] | None = None) -> None:
    parser = _build_parser()
    args = parser.parse_args(argv)

    requested_suites: list[str] = args.suites or list(DEFAULT_SUITES)

    for s in requested_suites:
        if s not in VALID_SUITES:
            parser.error(f"Invalid suite {s!r}. Choose from: {', '.join(VALID_SUITES)}")

    try:
        exit_code = run(args.app, requested_suites)
    except ValueError as exc:
        print(f"Error: {exc}", file=sys.stderr)
        sys.exit(1)

    sys.exit(exit_code)


if __name__ == "__main__":
    main()
