# xa11y Test Organization

What is tested where, how to run it, and how to read the coverage matrix.

---

## Key Design Decisions

### Rust/AccessKit tests stay in `xa11y/tests/integ/`

These are the fast-path core validation suite. They test the xa11y library itself against
the AccessKit test app (a purpose-built winit + AccessKit app). They run with
`cargo xtask test-integ` and are entirely separate from the per-app compatibility matrix
below. They cover: tree traversal (`tree.rs`), actions (`actions.rs`), events
(`events_linux.rs` / `events_macos.rs` / `events_windows.rs`), and screenshot capture
(`screenshot.rs`).

### Input sim + screenshot are tested once per platform, not per-app

Input simulation and screenshot test the platform's input/screenshot APIs, not
accessibility-framework compatibility. Testing them against every app would be redundant.
The vehicle is the Tauri app (it runs on Linux, macOS, and Windows), which also has a
dedicated event-log page for verifying synthesised pointer and keyboard events end-to-end.

The JS integ suite additionally has smoke tests for input_sim and screenshot; they gate
themselves to the Tauri and Electron apps (see the top of
`tests/suites/js/03_input_sim.test.js` and `04_screenshot.test.js`) and complement — not
duplicate — the Tauri Python tests.

Two of the three input backends are also tested at the wire, with no app in the loop, so a
webview quirk stays distinguishable from a backend bug:

| Backend | Job | Readback |
| --- | --- | --- |
| Linux `uinput` | `Linux Wayland (uinput)` | `libevdev`, in `xa11y-linux/tests/wayland_input_e2e.rs` |
| Windows `SendInput` | `Windows (SendInput)` | `WH_KEYBOARD_LL` / `WH_MOUSE_LL` hooks, in `xa11y-windows/tests/send_input_wire.rs` |

Both suites are `#[ignore]`d so a plain `cargo test --workspace` neither needs `/dev/uinput`
nor injects input as a side effect. macOS has no equivalent (see the
`macos_input_sim_wire_level` gap in `matrix.yaml`), so the `macos × tauri` cell is its only
cover.

### Per-app compat tests verify a11y API surface compatibility

These tests (find, tree navigation, roles, widget discovery, actions, events) confirm that
each framework's accessibility API works correctly end-to-end with xa11y. They are written
in Python (primary), JS, and CLI (`tests/suites/cli/`, which drives the `xa11y`
binary against the live app).

### Random selectors check every resolver against the contract

Each backend resolves selectors with its own traversal, and a wrong answer there
acts on the wrong element without an error. Five tests make up selectors and
compare the answer with a small resolver that is written to be obviously right:

| Test | Runs | Covers |
|---|---|---|
| `xa11y-core/src/path_query.rs` | `cargo xtask test` | core's two resolvers, on random trees |
| `xa11y-linux/src/atspi/random_tests.rs` | `cargo xtask test`, and nightly with new cases | the Linux provider over a fake bus, on random trees, including how many calls it makes |
| `xa11y-windows/tests/random_trees.rs` | `cargo test` on Windows, and nightly with new cases | the Windows provider over real UI Automation, on random trees, including how often it lists a node's children |
| `xa11y-macos/tests/random_trees.rs` | `scripts/random_trees_macos.sh`, in the macOS CI job, and nightly with new cases | the same for the macOS provider over the real Accessibility API |
| `tests/suites/python/test_random_selectors.py` | every app × OS cell | the real provider on the real app |

A failure prints the smallest selector that still fails and the seed to repeat
it. The Windows and macOS tests start themselves again as an application that
serves the tree through the platform's own accessibility interfaces, so they
also check that the tree is read correctly. `xa11y-core/src/random_app.rs` holds
the part they share. The macOS one needs the Accessibility permission, so
`cargo test` skips it. The script grants the permission, which needs `sudo`.

To repeat a user's report on Linux, save the app's `tree()` as JSON and
name the file in `XA11Y_RANDOM_TREE`:

```bash
XA11Y_RANDOM_TREE=tree.json XA11Y_RANDOM_TREES=1 cargo test -p xa11y-linux random_selectors
```

---

## Coverage Matrix

The coverage index lives in [`matrix.yaml`](matrix.yaml) and is rendered — and
validated — by:

```bash
python tests/matrix_check.py     # or: cargo xtask test-matrix-check
```

That command prints the per-app × per-language matrix, the documented gaps, and
the platform exclusions, then checks three things CI enforces: that every empty
cell has a matching documented gap, that every claimed `(app, language,
feature)` maps to a test file that actually exists, and that every app's
`platforms:` list matches the OS × app cells of the `integ` matrix in
`.github/workflows/ci.yml`.

The third check exists because the first two validate claims against *files*.
`platforms:` was unvalidated prose that read as authoritative, and it claimed a
`windows-latest × tauri` cell that had never existed — which, since Tauri is the
only app carrying the input-simulation suite, meant the Windows `SendInput`
backend was driven by no test of any kind (issue #348). An app that genuinely is
covered by something other than an `integ` cell records the covering vehicle
under `covered_outside_integ`, and that entry goes stale — and fails — as soon
as the platform is dropped or gains a cell.

This README deliberately does **not** duplicate the table. It used to, and the
copy rotted — it was still listing a `cli_integ` gap that no longer existed and
omitting three test apps that had since landed.

> **A green matrix cell is not proof a suite ran.** `matrix_check.py` validates
> that a claimed feature has a test file and that a claimed platform has a CI
> cell; neither proves the tests inside that cell executed. What guarantees
> execution is the harness: `tests/harness/launch.py` fails the run when a
> requested suite cannot start, and prints a per-suite ledger at the end of
> every cell saying whether each suite ran, was deliberately skipped
> (`declared_suite_skips`), or did not run. See issue #327 for the four Windows
> cells that claimed CLI coverage they had never once executed.

---

## How to Run

```bash
# All Python integration test suites (all apps)
cargo xtask test-apps

# Rust core suite (AccessKit app, fast-path)
cargo xtask test-integ

# Per-app suites. Each launches the app once and runs the python, js, cli
# and mutating window suites against it — the same tests/harness/launch.py
# entry point CI uses. The window suites (js-window / python-window) run
# last: every suite shares one app process, and the window-state verbs churn
# the UIA/AX cache in a way that made a following suite's action tests flaky.
# js-window runs before python-window so the Cocoa fullscreen test stays last.
# Pass an explicit suite list to narrow it, e.g. `cargo xtask test-qt python`.
cargo xtask test-qt          # Qt/PySide6
cargo xtask test-gtk         # GTK4
cargo xtask test-cocoa       # Cocoa/AppKit (macOS only)
cargo xtask test-tauri       # Tauri
cargo xtask test-electron    # Electron (Linux and macOS)
cargo xtask test-egui        # egui/eframe
cargo xtask test-winforms    # WinForms (Windows only)
cargo xtask test-wpf         # WPF (Windows only)
cargo xtask test-uwp         # UWP (Windows only; sideloads a package, needs elevation)

# Unit-test the harness and the coverage-index checker (no app launched)
cargo xtask test-harness

# Wire-level input backends (no app launched; both suites are #[ignore]d)
cargo test -p xa11y-linux   --test wayland_input_e2e -- --ignored --test-threads=1
cargo test -p xa11y-windows --test send_input_wire   -- --ignored --test-threads=1

# Linux integration tests via container
cargo xtask test-integ-container

# All pre-PR checks (fmt, lint, unit tests, Python bindings, harness)
cargo xtask check
```

### Comparing desktop performance

The Rust integration harness defaults to debug builds. Select release builds
for the fixture, CLI and test executables together with
`XA11Y_TEST_PROFILE=release`; other values besides `debug` and `release` are
rejected before setup. The harness uses `CARGO_TARGET_DIR` when locating the
built fixture and CLI.

```bash
XA11Y_TEST_PROFILE=release cargo xtask test-integ
```

```powershell
$env:XA11Y_TEST_PROFILE = "release"
cargo xtask test-integ
```

Build both revisions in release mode and save their binaries before measuring.
Start one fixture and keep its process, desktop session and window state the
same for both runs. The probe measures standalone CLI processes and a persistent
MCP session; it records individual samples, medians and the executable hash.
Compilation and fixture startup are outside the measured interval.

```bash
python tests/harness/desktop_perf_probe.py --binary path/to/before/xa11y --pid PID --repeats 5 --output before.json
python tests/harness/desktop_perf_probe.py --binary path/to/after/xa11y --pid PID --repeats 5 --output after.json
```

Add `--window-actions` to measure minimize/restore, maximize/restore,
fullscreen/restore and move/restore when the fixture advertises them. macOS
minimize/restore is reported as unmeasured because fresh enumeration removes
minimized windows, leaving no selector target for restore. Run against a fixture with
a normal, movable window. Each operation includes a fresh accessibility read
to verify its effect, and the report separates dispatch from observation.
Keep other automation idle while measuring; typing, provider queries and
window mutations can interfere with each other.

For full suites, use the harness's per-suite elapsed times and pytest durations
after the release builds and fixture setup finish. Preserve timeout tests and
stress repetitions when comparing revisions: their intentional waits remain
part of suite execution. The probes supplement the integration suites; they
do not replace their assertions or coverage.

The `cli` suite needs the `xa11y` binary (`cargo build -p xa11y`) and the `js`
suite needs the built bindings; `scripts/run_app_suite.sh` builds both on
demand. If the CLI binary is missing the harness **fails** rather than skipping
— see the note under Coverage Matrix.

`cargo xtask test-uwp` leaves its setup behind on a dev machine: the
`xa11y.UwpTestApp` package and a `CN=xa11y Test` certificate in
`LocalMachine\TrustedPeople`. Remove them from an elevated PowerShell with
`Get-AppxPackage xa11y.UwpTestApp | Remove-AppxPackage` and
`Get-ChildItem Cert:\LocalMachine\TrustedPeople | Where-Object Subject -eq 'CN=xa11y Test' | Remove-Item`.
Until #497 is fixed, the harness finds the UWP app through
`ApplicationFrameHost`, which hosts the frame of *every* running UWP app, so
close other UWP apps (Settings, Calculator, …) before running it locally.

CI configuration: see `.github/workflows/ci.yml`.

---

## Test Layout

The per-app suites are app-agnostic: one set of tests per language, parameterised
by `XA11Y_TEST_APP`, rather than a directory per framework.

The Python and CLI suites get their app fixtures from
[`pytest-xa11y`](../pytest-xa11y/README.md), the pytest plugin this repository
publishes. Launching, waiting for the app to register with the accessibility
API, gating on a readiness selector, claiming the macOS frontmost slot,
detecting a mid-run crash and tearing the process down all live there rather
than in a conftest. Running these suites therefore needs the plugin installed
(`pip install -e pytest-xa11y`); `scripts/setup_python_integ_env.sh` and the
`integ` CI cells both do that alongside the bindings.

Dogfooding it is deliberate. The plugin is the supported way to test a desktop
app with xa11y, so the most demanding consumer of it should be this repository:
nine toolkits, three operating systems, and every failure mode the launch path
has ever hit.

```
tests/
  README.md            <- this file
  matrix.yaml          <- machine-readable coverage matrix
  matrix_check.py      <- CI validator (prints coverage summary; gaps must be documented)
  test_matrix_check.py <- unit tests for the validator (cargo xtask test-harness)
  launchers.py         <- per-app AppLauncher recipes for pytest-xa11y,
                          shared by the python and cli suites
  harness/
    launch.py          <- THE entry point: launches an app once, runs the
                          requested suites against it, audits what actually ran
                          (keeps its own command table: it runs on a bare
                          interpreter, with no pytest and no plugin)
    test_launch.py     <- unit tests for the harness (cargo xtask test-harness)
  suites/
    python/            <- Python integ suite (compat, actions, events, errors,
                          input_sim, screenshot, foreground)
    js/                <- JS integ suite (numbered NN_<feature>.test.js)
    cli/               <- CLI integ suite — drives the `xa11y` binary
                          (tree, find, actions, input_sim, screenshot)

xa11y-linux/tests/
  wayland_input_e2e.rs <- wire-level uinput backend tests (libevdev readback)

xa11y-windows/tests/
  send_input_wire.rs   <- wire-level SendInput backend tests (low-level hooks)

xa11y/tests/integ/     <- Rust core suite (AccessKit app, fast-path)
  mod.rs               <- shared helpers (app_tree, one, named, act)
  tree.rs              <- tree traversal + find
  actions.rs           <- press, toggle, focus, expand/collapse
  errors.rs            <- error paths
  multi_window.rs      <- multi-window traversal
  events_linux.rs      <- AT-SPI2 event subscription
  events_macos.rs      <- AX notification event subscription
  events_windows.rs    <- UIA event subscription
  screenshot.rs        <- screenshot capture

xa11y-js/__test__/
  unit/                <- JS unit tests (no live app)
  types/               <- TypeScript type tests

xa11y-python/tests/    <- Python unit tests + CLI unit tests
  test_cli.py          <- CLI error-path unit tests (no live app)
  test_element.py
  test_locator.py
  ...
```

### Automation latency benchmarks

Run `cargo bench --locked -p xa11y-core --bench selector_scan` for release-mode
filtering and traversal over 10,000 buttons. The synthetic provider counts
child reads, including reads of empty children. Snapshot filtering excludes
fixture construction and selector parsing.

`cargo xtask test-qt` runs the live workloads in
`tests/suites/python/test_performance.py` against the Qt desktop fixture. These
time public Python API calls, including native accessibility traffic. Each row
reports five measured samples after a warm-up. Result checks and fixture resets
run outside the timer. Compare the same OS and workload across revisions.
Linux, macOS and Windows CI publish samples and medians in their job summaries.

The Linux Qt job also measures press-to-visible with an existing AT-SPI
window subscription. It registers before the action, waits for the named
window to open, then checks the dialog control. Subscription setup is outside
the timer to represent a listener shared across a sequence of actions.

The **Desktop performance** workflow compares the PR base and head on the same
Linux, macOS and Windows runners. It builds both Python bindings in release
mode before measurement, freezes identical Python dependencies, and uses the
same head fixture and tests for both versions. Each version gets a fresh
fixture. Qt runs on all three platforms; WPF also runs on Windows, retaining
the full 180-attempt typing comparison. The unchanged Qt operation trials run
first, followed by the complete Python and Python window suites for each app.
Suite timings exclude compilation, setup and
fixture startup; JUnit counts retain skips and failures. Job artifacts contain
operation JSONL, suite JSON, JUnit reports and logs, with timings in the job
summary. Correctness failures fail the job; performance differences are reported
for review without an arbitrary speed threshold. To compare another baseline,
run the workflow manually with its `base_ref` input.
