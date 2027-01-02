//! Actions on a destroyed GTK 3 widget fail as stale (issues #491, #586).
//!
//! GTK 3 keeps a destroyed widget's accessible answering D-Bus calls for
//! roughly 15–20 s, and the zombie reports writes as performed. Every Linux
//! action path therefore checks that the object is still attached to its
//! parent before the platform call. On GTK 3 only, text and table reads run
//! the same check, since the zombie also answers them with its last
//! contents. GTK 4 answers a destroyed object at once
//! and AccessKit removes nodes outright, so neither shows the bug; these
//! tests drive `test-apps/stale/stale.py`, a GTK 3 window that
//! `scripts/run_integ_tests.sh` launches next to the AccessKit test app.
//!
//! The fixture's "Rebuild" button destroys a button, an entry, a spin button,
//! a table and a second top-level window, and builds fresh ones with the same names.
//! A handle read before the rebuild must fail every action as
//! [`Error::ElementStale`]; the same actions through a locator, which
//! re-resolves to the fresh widgets, are the control that keeps a check
//! calling *everything* stale from passing.
//!
//! Not covered: `press` / `toggle` / `select` / `expand` / `collapse` /
//! `show_menu` go through `DoAction`, whose check #578 added and
//! `tests/suites/python/test_actions.py` covers on GTK 4; `press` on the
//! doomed button is asserted here as well, for the GTK 3 zombie.

use std::process::Command;
use std::time::{Duration, Instant};

use xa11y::*;

/// The fixture's AT-SPI application name (`APP_NAME` in `stale.py`).
const FIXTURE: &str = "xa11y-stale-fixture";

const REBUILD: &str = r#"button[name="Rebuild"]"#;
const BUTTON: &str = r#"button[name="Doomed button"]"#;
const ENTRY: &str = r#"text_field[name="Doomed entry"]"#;
const SPIN: &str = r#"spin_button[name="Doomed spin"]"#;
const TABLE: &str = r#"table[name="Doomed table"]"#;
const WINDOW: &str = "Doomed window";

fn fixture() -> App {
    App::find(Duration::from_secs(5), |d| {
        d.name.as_deref() == Some(FIXTURE)
    })
    .unwrap_or_else(|e| {
        panic!(
            "the stale fixture ({FIXTURE}) is not running: scripts/run_integ_tests.sh \
             launches test-apps/stale/stale.py. {e}"
        )
    })
}

fn one(app: &App, selector: &str) -> Element {
    let found = app
        .locator(selector)
        .elements()
        .unwrap_or_else(|e| panic!("selector {selector:?} failed: {e}"));
    assert_eq!(
        found.len(),
        1,
        "selector {selector:?} matched {} elements, expected 1: {found:?}",
        found.len()
    );
    found.into_iter().next().expect("length checked above")
}

fn doomed_window(app: &App) -> Element {
    let windows = app.windows().expect("list the fixture's windows");
    let mut found: Vec<Element> = windows
        .into_iter()
        .filter(|w| w.name.as_deref() == Some(WINDOW))
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected one {WINDOW:?} window, found {}: {found:?}",
        found.len()
    );
    found.pop().expect("length checked above")
}

/// Hands the foreground back to the AccessKit test app when dropped.
///
/// A rebuild maps a fresh "Doomed window", which the window manager
/// focuses, and the control test activates it. The `tree` tests that run
/// later expect the test app to be the foreground app, so every test here
/// restores it, even on panic.
struct RestoreForeground;

impl Drop for RestoreForeground {
    fn drop(&mut self) {
        // Not `integ::app_root()`: a panic in a drop during unwinding
        // aborts. The AccessKit app's AT-SPI name on Linux.
        let result = App::find(Duration::from_secs(2), |d| {
            d.name.as_deref() == Some("xa11y-test-app")
        })
        .and_then(|app| app.locator("window").element())
        .and_then(|window| window.activate());
        if let Err(e) = result {
            eprintln!("failed to reactivate the test app during cleanup: {e}");
        }
    }
}

/// Press "Rebuild" and wait until the fixture has swapped in fresh targets.
fn rebuild(app: &App) {
    let locator = app.locator(REBUILD);
    let before = locator
        .element()
        .expect("the Rebuild button is present")
        .description
        .clone();
    locator.press().expect("press Rebuild");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // The rebuild count is in the button's description.
        match locator.element() {
            Ok(el) if el.description != before => break,
            Ok(_) | Err(Error::SelectorNotMatched { .. }) => {}
            Err(e) => panic!("re-reading the Rebuild button failed: {e}"),
        }
        assert!(
            Instant::now() < deadline,
            "the fixture never rebuilt its targets (description stayed {before:?})"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // The fresh targets can trail the description by a moment.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ready = [BUTTON, ENTRY, SPIN, TABLE]
            .iter()
            .all(|s| matches!(app.locator(s).count(), Ok(1)))
            && matches!(
                app.windows().map(|ws| ws
                    .iter()
                    .filter(|w| w.name.as_deref() == Some(WINDOW))
                    .count()),
                Ok(1)
            );
        if ready {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the fixture's fresh targets never all appeared"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore]
fn every_action_on_a_destroyed_gtk3_widget_is_stale() {
    let _restore = RestoreForeground;
    let app = fixture();
    let button = one(&app, BUTTON);
    let entry = one(&app, ENTRY);
    let spin = one(&app, SPIN);
    let window = doomed_window(&app);

    rebuild(&app);

    // Well inside GTK 3's 15–20 s zombie window: every call below reaches a
    // destroyed widget whose accessible still answers.
    let outcomes: Vec<(&str, Result<()>)> = vec![
        ("button.press", button.press()),
        ("button.focus", button.focus()),
        ("button.scroll_into_view", button.scroll_into_view()),
        ("entry.focus", entry.focus()),
        ("entry.blur", entry.blur()),
        ("entry.set_value", entry.set_value("written to a zombie")),
        ("entry.type_text", entry.type_text("typed into a zombie")),
        ("entry.select_text", entry.select_text(0, 2)),
        ("spin.set_numeric_value", spin.set_numeric_value(42.0)),
        ("spin.increment", spin.increment()),
        ("spin.decrement", spin.decrement()),
        ("window.activate", window.activate()),
    ];
    let wrong: Vec<String> = outcomes
        .iter()
        .filter(|(_, r)| !matches!(r, Err(Error::ElementStale { .. })))
        .map(|(name, r)| format!("{name}: {r:?}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "these actions on destroyed GTK 3 widgets did not fail as stale:\n  {}",
        wrong.join("\n  ")
    );
}

#[test]
#[ignore]
fn text_and_table_reads_on_a_destroyed_gtk3_widget_are_stale() {
    let _restore = RestoreForeground;
    let app = fixture();
    let entry = one(&app, ENTRY);
    let table = one(&app, TABLE);
    // Taken while the entry is live: `Text` holds the element, so its reads
    // after the rebuild go to the destroyed widget.
    let text = entry.text();
    assert_eq!(
        text.read_all().expect("read the live entry"),
        "doomed text",
        "fixture precondition"
    );
    assert!(
        table
            .cell_at(0, 0)
            .expect("cell_at on the live table")
            .is_some(),
        "fixture precondition"
    );

    rebuild(&app);

    // Inside the zombie window the destroyed widgets still answer these with
    // their last contents; each must be refused as stale instead.
    let outcomes: Vec<(&str, Result<()>)> = vec![
        ("entry.text().length", entry.text().length().map(|_| ())),
        ("text.length", text.length().map(|_| ())),
        (
            "text.read",
            text.read(TextRange { start: 0, end: 4 }).map(|_| ()),
        ),
        ("text.caret", text.caret().map(|_| ())),
        ("text.selections", text.selections().map(|_| ())),
        ("table.cell_at", table.cell_at(0, 0).map(|_| ())),
        ("table.column_headers", table.column_headers().map(|_| ())),
        ("table.selected_items", table.selected_items().map(|_| ())),
    ];
    let wrong: Vec<String> = outcomes
        .iter()
        .filter(|(_, r)| !matches!(r, Err(Error::ElementStale { .. })))
        .map(|(name, r)| format!("{name}: {r:?}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "these reads of destroyed GTK 3 widgets did not fail as stale:\n  {}",
        wrong.join("\n  ")
    );

    // The control: the rebuilt widgets read normally.
    let fresh = app.locator(ENTRY).text();
    assert_eq!(
        fresh.read_all().expect("read the fresh entry"),
        "doomed text"
    );
    let fresh_table = one(&app, TABLE);
    assert!(fresh_table
        .cell_at(0, 0)
        .expect("cell_at on the fresh table")
        .is_some());
    // GTK 3 reports a selected row's cells, so this is not a row count.
    assert!(
        !fresh_table
            .selected_items()
            .expect("selected_items on the fresh table")
            .is_empty(),
        "the fresh table selects its first row"
    );
}

#[test]
#[ignore]
fn actions_through_a_locator_reach_the_rebuilt_gtk3_widgets() {
    // The control for the test above: the attachment check must pass a live
    // widget, so the same paths succeed against the fresh targets.
    let _restore = RestoreForeground;
    let app = fixture();
    let union = app.locator(&format!("{ENTRY}, {BUTTON}, {ENTRY}"));
    let before = union.elements().expect("initial union matches");
    assert_eq!(before.len(), 2);
    assert_eq!(union.count().expect("initial union count"), 2);
    rebuild(&app);
    let after = union.elements().expect("rebuilt union matches");
    assert_eq!(union.count().expect("rebuilt union count"), 2);
    assert_eq!(after.len(), before.len());
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(old.name, new.name);
        assert_ne!(old.stable_id, new.stable_id);
    }

    let entry = app.locator(ENTRY);
    entry.focus().expect("focus the fresh entry");
    entry
        .set_value("fresh")
        .expect("set_value on the fresh entry");
    entry.type_text("!").expect("type_text on the fresh entry");
    entry
        .select_text(0, 2)
        .expect("select_text on the fresh entry");

    let spin = app.locator(SPIN);
    spin.set_numeric_value(42.0)
        .expect("set_numeric_value on the fresh spin button");
    spin.increment().expect("increment the fresh spin button");
    spin.decrement().expect("decrement the fresh spin button");

    let button = app.locator(BUTTON);
    button.focus().expect("focus the fresh button");
    // GTK 3 may decline Component.ScrollTo (ActionNotSupported); what this
    // asserts is that a live widget is not called stale.
    match button.scroll_into_view() {
        Ok(()) | Err(Error::ActionNotSupported { .. }) => {}
        Err(e) => panic!("scroll_into_view on the fresh button: {e:?}"),
    }

    doomed_window(&app)
        .activate()
        .expect("activate the fresh Doomed window");
}

/// A locator from `Element::locator` (#804) must not search a destroyed GTK 3
/// table, whose accessible still answers with its old children.
#[test]
#[ignore]
fn a_locator_inside_a_destroyed_gtk3_widget_is_stale() {
    let _restore = RestoreForeground;
    let app = fixture();
    let table = one(&app, TABLE);
    let other = one(&app, ENTRY);
    let cells = table.locator("table_cell");
    assert_eq!(
        cells.count().expect("count the live table's cells"),
        app.locator(&format!("{TABLE} table_cell"))
            .count()
            .expect("count by selector"),
    );
    assert!(cells.exists().expect("the live table has cells"));
    // Scoped: the button beside the table is not inside it.
    assert!(!table.locator(BUTTON).exists().expect("search the table"));
    assert!(!other.locator("table_cell").exists().expect("search"));
    let missing = table.locator(BUTTON);

    rebuild(&app);

    let long = Duration::from_secs(20);
    let start = Instant::now();
    let outcomes: Vec<(&str, Result<()>)> = vec![
        ("exists", cells.exists().map(drop)),
        ("count", cells.count().map(drop)),
        ("elements", cells.elements().map(drop)),
        ("element", cells.element().map(drop)),
        ("focus", cells.clone().with_timeout(long).focus()),
        ("wait_visible", cells.wait_visible(long).map(drop)),
        ("missing.exists", missing.exists().map(drop)),
        ("missing.wait_visible", missing.wait_visible(long).map(drop)),
    ];
    let wrong: Vec<String> = outcomes
        .iter()
        .filter(|(_, r)| !matches!(r, Err(Error::ElementStale { .. })))
        .map(|(name, r)| format!("{name}: {r:?}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "these searches of a destroyed GTK 3 table did not fail as stale:\n  {}",
        wrong.join("\n  ")
    );
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "a destroyed element cannot come back, so nothing should wait for it: {:?}",
        start.elapsed()
    );
    cells
        .wait_detached(long)
        .expect("the cells went away with their table");

    // The control: a fresh table is searched normally.
    assert!(one(&app, TABLE)
        .locator("table_cell")
        .exists()
        .expect("search the fresh table"));
}

/// Reads through the `App` of a process that exited fail as stale
/// (`process_exited`), as actions on its elements do. A second copy of the
/// fixture is the process that exits, so the shared one keeps running.
#[test]
#[ignore]
fn reads_through_the_app_of_an_exited_process_are_stale() {
    let python = std::env::var("XA11Y_PANEL_PYTHON").unwrap_or_else(|_| "python3".into());
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../test-apps/stale/stale.py");
    let mut child = Command::new(&python)
        .arg(script)
        .spawn()
        .unwrap_or_else(|e| panic!("start {python} {script}: {e}"));
    let app = App::by_pid(child.id(), Duration::from_secs(10));
    let app = match app {
        Ok(app) => app,
        Err(e) => {
            child.kill().expect("kill the second fixture");
            panic!("the second fixture never appeared: {e}");
        }
    };
    assert!(
        matches!(app.locator(REBUILD).count(), Ok(1)),
        "the second fixture has no Rebuild button"
    );
    child.kill().expect("kill the second fixture");
    child.wait().expect("reap the second fixture");

    let reads: [(&str, Result<()>); 2] = [
        ("locator count", app.locator(REBUILD).count().map(drop)),
        ("windows", app.windows().map(drop)),
    ];
    for (read, result) in reads {
        match result {
            Err(Error::ElementStale {
                reason: StaleReason::ProcessExited,
                ..
            }) => {}
            other => {
                panic!("{read} on an exited app: expected stale (process_exited), got {other:?}")
            }
        }
    }
}
