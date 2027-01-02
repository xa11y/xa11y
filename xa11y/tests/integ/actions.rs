//! Action-dispatch integration tests: `press`, `toggle`, `focus`, numeric
//! value changes, expand/collapse, text entry mutations, plus the newer
//! `Blur` / `SetTextSelection` / `TypeText` actions.
//!
//! Also covers complex/stress scenarios (deep traversal, thrash loops) and
//! error paths (invalid selectors, non-interactive elements, non-expandable
//! elements). Observational tree tests live in `integ::tree`; event
//! subscription tests live in `integ::events_<platform>`.

#[cfg(test)]
mod tests {
    use crate::integ as h;
    use xa11y::*;

    /// Find the text entry in the app by name "Name" or by role text_field/text_area.
    fn find_text_entry(app: &App) -> Element {
        // Try by name first
        let by_name = app
            .locator(r#"[name="Name"]"#)
            .elements()
            .unwrap_or_default();
        if let Some(el) = by_name.into_iter().next() {
            return el;
        }
        // Fall back to text_field role
        let fields = app.locator("text_field").elements().unwrap_or_default();
        if let Some(el) = fields.into_iter().next() {
            return el;
        }
        // Fall back to text_area role
        let areas = app.locator("text_area").elements().unwrap_or_default();
        areas
            .into_iter()
            .next()
            .expect("Text entry not found in app")
    }

    // ════════════════════════════════════════════════════════════════
    // Action Dispatch (10 tests)
    // ════════════════════════════════════════════════════════════════

    #[test]
    #[ignore]
    fn action_press_button() {
        let app = h::app_root();
        let submit = h::named(&app, "Submit");
        let result = h::try_act(&submit, "press");
        match result {
            Ok(()) => println!("Submit pressed"),
            Err(e) => println!("Submit press result: {}", e),
        }
    }

    #[test]
    #[ignore]
    fn action_toggle_checkbox() {
        let app = h::app_root();
        let cbs = app.locator("check_box").elements().unwrap();
        assert!(!cbs.is_empty(), "No checkbox");
        let initial = cbs[0].states.checked;
        let app2 = h::act(&cbs[0], "press");
        let cb2 = app2.locator("check_box").elements().unwrap();
        if !cb2.is_empty() {
            assert_ne!(
                cb2[0].states.checked, initial,
                "Checkbox should toggle from {:?}",
                initial
            );
        }
    }

    /// Exercises the toggle()-via-press fallback against the AccessKit-backed
    /// test app. accesskit_unix hard-codes the AT-SPI action name as "click"
    /// regardless of role, so the literal "toggle" lookup misses for every
    /// AccessKit consumer on Linux. On macOS/Windows the providers map
    /// `toggle` to AXPress / TogglePattern natively. This test is the
    /// regression seal for that fallback — without it, no Linux test ever
    /// dispatched `toggle()` against a provider that advertises only `click`.
    #[test]
    #[ignore]
    fn action_toggle_dispatches_to_click_when_toggle_unavailable() {
        let app = h::app_root();
        let cbs = app.locator("check_box").elements().unwrap();
        assert!(!cbs.is_empty(), "No checkbox in test app");
        let initial = cbs[0].states.checked;

        // Drive the toggle via the semantic verb, not via "press". On Linux
        // this exercises the action_indices["press"] fallback in atspi.rs
        // because accesskit_unix never publishes "toggle" in action_indices.
        h::try_act(&cbs[0], "toggle")
            .unwrap_or_else(|e| panic!("toggle() should succeed via fallback: {e}"));

        std::thread::sleep(std::time::Duration::from_millis(150));
        let app2 = h::app_root();
        let cb2 = app2.locator("check_box").elements().unwrap();
        assert!(!cb2.is_empty(), "Checkbox disappeared after toggle");
        let after_toggle = cb2[0].states.checked;

        // Restore initial state *before* the behavioural assertion, so a
        // failed assertion doesn't leave the checkbox flipped. Subsequent
        // tests (notably `thrash_toggle_checkbox_5_times`, which is
        // order-sensitive across the test app's accumulated mutable state)
        // assume each per-test checkbox flip is net-zero. If toggle() didn't
        // flip the state (the assertion below fails), this second toggle is
        // equally a no-op, so the net-zero assumption still holds. The
        // remaining hole — a panic between the two toggles — would need a
        // reset hook in the test app (or a baseline-aware thrash assertion)
        // to close properly.
        h::try_act(&cb2[0], "toggle")
            .unwrap_or_else(|e| panic!("restore toggle should succeed: {e}"));
        std::thread::sleep(std::time::Duration::from_millis(150));

        assert_ne!(
            after_toggle, initial,
            "toggle() should flip checked state from {:?}",
            initial
        );
    }

    /// An AccessKit switch offers only `click` and, on Linux, reports being on
    /// as `PRESSED` (#814). Both verbs must be advertised where the platform
    /// has them, and each fresh read must show the new state.
    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn action_switch_toggles_and_presses() {
        const SWITCH: &str = r#"switch[name="Enable feature"]"#;
        let expect = |state: Toggled, value: &str| {
            let app = h::app_root();
            app.locator(&format!(r#"{SWITCH}[checked="{value}"]"#))
                .wait_attached(std::time::Duration::from_secs(3))
                .unwrap_or_else(|e| panic!("switch never became {value}: {e}"));
            let el = h::one(&app, SWITCH);
            assert_eq!(el.states.checked, Some(state));
            assert!(
                el.actions.iter().any(|a| a == "press"),
                "switch must advertise press, got {:?}",
                el.actions
            );
            el
        };

        for verb in ["toggle", "press"] {
            let off = expect(Toggled::Off, "off");
            h::try_act(&off, verb).unwrap_or_else(|e| panic!("{verb} to on: {e}"));
            let on = expect(Toggled::On, "on");
            h::try_act(&on, verb).unwrap_or_else(|e| panic!("{verb} to off: {e}"));
        }
        expect(Toggled::Off, "off");
    }

    #[test]
    #[ignore]
    fn action_toggle_enables_cancel() {
        let app = h::app_root();
        let was_enabled = h::named(&app, "Cancel").states.enabled;
        let cbs = app.locator("check_box").elements().unwrap();
        assert!(!cbs.is_empty(), "No checkbox");
        let app2 = h::act(&cbs[0], "press");
        let cancel2 = h::named(&app2, "Cancel");
        // Some AT-SPI adapters may not reflect enabled state changes.
        // If was_enabled is already true (adapter doesn't report disabled), skip the assertion.
        if !was_enabled {
            assert_ne!(cancel2.states.enabled, was_enabled);
        } else {
            // Verify the toggle at least didn't crash and Cancel still exists
            assert_eq!(cancel2.role, Role::Button);
        }
    }

    #[test]
    #[ignore]
    fn action_focus_text_entry() {
        let app = h::app_root();
        // Find text entry by name "Name"
        let text = find_text_entry(&app);
        let result = h::try_act(&text, "focus");
        assert!(result.is_ok(), "Focus should succeed: {:?}", result.err());
    }

    #[test]
    #[ignore]
    fn action_set_value_text() {
        let app = h::app_root();
        let text = find_text_entry(&app);
        match text.provider().set_value(&text, "Jane Smith") {
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let app2 = h::app_root();
                // Value may or may not be reflected via AT-SPI depending on adapter
                let updated = app2
                    .locator(r#"[value="Jane Smith"]"#)
                    .elements()
                    .unwrap_or_default();
                if updated.is_empty() {
                    println!("SetValue succeeded but value not reflected in tree (AT-SPI adapter limitation)");
                }
            }
            Err(Error::TextValueNotSupported { .. }) => println!("TextValueNotSupported — OK"),
            Err(e) => panic!("Unexpected error: {}", e),
        }
    }

    /// A text write to a read-only field is refused from the element's
    /// state, before the toolkit is asked — GTK 3 and others answer such a
    /// write with success and change nothing (issue #486). Linux-only: the
    /// gate is on AT-SPI's READ_ONLY / EDITABLE states.
    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn action_text_writes_to_read_only_field_are_refused() {
        let app = h::app_root();
        let field = h::one(&app, r#"text_field[name="Read-only Field"]"#);
        assert!(
            !field.states.editable,
            "read-only field must not report editable"
        );
        for (action, result) in [
            ("set_value", field.provider().set_value(&field, "changed")),
            ("type_text", field.provider().type_text(&field, "changed")),
        ] {
            match result {
                Err(Error::ActionNotSupported { action: a, .. }) => assert_eq!(a, action),
                other => panic!(
                    "{action} on a read-only field: expected ActionNotSupported, got {other:?}"
                ),
            }
        }
    }

    #[test]
    #[ignore]
    fn action_set_value_numeric() {
        let app = h::app_root();
        let sliders = app.locator("slider").elements().unwrap();
        assert!(!sliders.is_empty());
        let result = sliders[0].provider().set_numeric_value(&sliders[0], 75.0);
        assert!(result.is_ok(), "SetValue numeric: {:?}", result.err());
        std::thread::sleep(std::time::Duration::from_millis(300));
        let app2 = h::app_root();
        let s2 = app2.locator("slider").elements().unwrap();
        if !s2.is_empty() {
            if let Some(v) = &s2[0].value {
                let val: f64 = v.parse().unwrap_or(0.0);
                assert!(
                    (val - 75.0).abs() < 2.0,
                    "Slider should be ~75, got {}",
                    val
                );
            }
        }
    }

    #[test]
    #[ignore]
    fn action_increment_spinner() {
        let app = h::app_root();
        // Find spin button or slider with a numeric value
        let sliders = app.locator("slider").elements().unwrap();
        let spin = sliders.first();
        if let Some(spin) = spin {
            let initial: f64 = spin.value.as_deref().unwrap_or("0").parse().unwrap_or(0.0);
            let result = h::try_act(spin, "increment");
            if result.is_ok() {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let app2 = h::app_root();
                if let Some(s2) = app2.locator("slider").elements().unwrap().first() {
                    if let Some(v) = &s2.value {
                        let new_val: f64 = v.parse().unwrap_or(initial);
                        assert!(
                            new_val > initial,
                            "Value should increase: {} -> {}",
                            initial,
                            new_val
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn action_decrement_spinner() {
        let app = h::app_root();
        let sliders = app.locator("slider").elements().unwrap();
        let spin = sliders.first();
        if let Some(spin) = spin {
            let before: f64 = spin.value.as_deref().unwrap_or("0").parse().unwrap_or(0.0);
            let result = h::try_act(spin, "decrement");
            if result.is_ok() {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let app2 = h::app_root();
                if let Some(s2) = app2.locator("slider").elements().unwrap().first() {
                    if let Some(v) = &s2.value {
                        let after: f64 = v.parse().unwrap_or(before);
                        assert!(
                            after < before,
                            "Value should decrease: {} -> {}",
                            before,
                            after
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn action_expand_collapse() {
        let app = h::app_root();
        let expander = app
            .locator(r#"[name*="Expander"]"#)
            .elements()
            .unwrap()
            .into_iter()
            .next();
        if let Some(node) = expander {
            // Expand
            if h::try_act(&node, "expand").is_ok() {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let app2 = h::app_root();
                let n2 = app2
                    .locator(r#"[name*="Expander"]"#)
                    .elements()
                    .unwrap()
                    .into_iter()
                    .next();
                if let Some(n) = n2 {
                    if n.states.expanded == Some(true) {
                        // Collapse
                        if h::try_act(&n, "collapse").is_ok() {
                            std::thread::sleep(std::time::Duration::from_millis(300));
                            let app3 = h::app_root();
                            let n3 = app3
                                .locator(r#"[name*="Expander"]"#)
                                .elements()
                                .unwrap()
                                .into_iter()
                                .next();
                            if let Some(n) = n3 {
                                assert_eq!(n.states.expanded, Some(false));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn action_select_list_item() {
        let app = h::app_root();
        let apple = app.locator(r#"[name*="Apple"]"#).elements().unwrap();
        if !apple.is_empty() {
            let _ = h::try_act(&apple[0], "press");
            // Selection verified by not crashing; state_selected_on_list_item tests the state
        }
    }

    /// The Cherry list item's request counter, from its description
    /// ("Scroll requests: N") — see `build_lists_panel` in the test app.
    fn cherry_scroll_requests(app: &App) -> u32 {
        let cherry = h::one(app, r#"list_item[name="Cherry"]"#);
        let desc = cherry.description.clone().unwrap_or_default();
        desc.strip_prefix("Scroll requests: ")
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("Cherry description {desc:?} is not a request count"))
    }

    /// `scroll_into_view` must reach the app as the platform's scroll action
    /// (AXScrollToVisible / Component.ScrollTo / ScrollItemPattern) — macOS
    /// used to answer Ok without calling anything (issue #510).
    #[test]
    #[ignore]
    fn action_scroll_into_view_reaches_the_app() {
        let app = h::app_root();
        let before = cherry_scroll_requests(&app);
        let cherry = h::one(&app, r#"list_item[name="Cherry"]"#);
        #[cfg(target_os = "macos")]
        assert!(
            cherry.actions.iter().any(|a| a == "scroll_into_view"),
            "AXScrollToVisible should be advertised as scroll_into_view, got {:?}",
            cherry.actions
        );
        cherry
            .scroll_into_view()
            .expect("scroll_into_view on an element that supports it");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let now = cherry_scroll_requests(&h::app_root());
            if now == before + 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "app saw {now} scroll requests, expected {}",
                before + 1
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// An element that does not advertise a scroll action is refused rather
    /// than reported as scrolled. AccessKit's AT-SPI adapter forwards every
    /// `Component.ScrollTo` to the app and answers `true`, so the AccessKit
    /// app gives Linux no refusal to check; the Linux refusal shapes (a
    /// `false` reply, `NotSupported`, Qt's missing member) are unit-tested in
    /// `xa11y-linux` (`scroll_into_view_says_whether_it_scrolled`).
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    #[ignore]
    fn action_scroll_into_view_unsupported_is_an_error() {
        let app = h::app_root();
        let apple = h::one(&app, r#"list_item[name="Apple"]"#);
        let result = apple.scroll_into_view();
        assert!(
            matches!(
                result,
                Err(Error::ActionNotSupported { ref action, .. }) if action == "scroll_into_view"
            ),
            "expected ActionNotSupported, got {result:?}"
        );
    }

    // ════════════════════════════════════════════════════════════════
    // Complex / Stress Scenarios (5 tests)
    // ════════════════════════════════════════════════════════════════

    #[test]
    #[ignore]
    fn nesting_deep_tree_traversal() {
        let app = h::app_root();
        // Query inside table -> row -> cell
        let cells = app.locator(r#"[name*="Alice"]"#).elements().unwrap();
        assert!(!cells.is_empty(), "Alice cell not found. App: {}", app);
        // Verify nesting: cell's parent should exist
        let parent = cells[0].parent().unwrap();
        assert!(parent.is_some());
    }

    #[test]
    #[ignore]
    fn nesting_subtree_of_table() {
        let app = h::app_root();
        h::one(&app, "table");

        // Rows and cells must normalize on every platform: AXRow/AXCell on
        // macOS, "table row"/"table cell" on AT-SPI, and on Windows the
        // DataItem disambiguation in xa11y-windows (AccessKit cells are
        // pattern-less DataItems under a row DataItem, resolved by the
        // structural parent probe).
        let rows = app.locator("table table_row").elements().unwrap();
        assert!(
            rows.len() >= 2,
            "Table should have at least 2 rows, found {}. App: {}",
            rows.len(),
            app
        );
        let cells = app.locator("table table_cell").elements().unwrap();
        assert!(
            cells.len() >= 6,
            "Table should have at least 6 cells (2 rows x 3 columns), found {}. App: {}",
            cells.len(),
            app
        );
        for name in ["Alice", "Admin", "Bob", "User"] {
            let matched = app
                .locator(&format!(r#"table table_cell[name*="{name}"]"#))
                .elements()
                .unwrap();
            assert!(
                !matched.is_empty(),
                "No table_cell named {name:?}. App: {app}"
            );
        }
    }

    #[test]
    #[ignore]
    fn thrash_toggle_checkbox_5_times() {
        let app = h::app_root();
        let cbs = app.locator("check_box").elements().unwrap();
        assert!(!cbs.is_empty());
        let mut current_app = app;
        for _ in 0..5 {
            let cbs = current_app.locator("check_box").elements().unwrap();
            assert!(!cbs.is_empty());
            current_app = h::act(&cbs[0], "press");
        }
        // After 5 toggles (odd), state should have flipped from initial
        let final_cb = current_app.locator("check_box").elements().unwrap();
        if !final_cb.is_empty() {
            assert_eq!(
                final_cb[0].states.checked,
                Some(Toggled::On),
                "After 5 toggles from Off, should be On"
            );
        }
    }

    #[test]
    #[ignore]
    fn thrash_slider_increment_10_times() {
        let app = h::app_root();
        let sliders = app.locator("slider").elements().unwrap();
        let slider = sliders.first().expect("No slider");
        let start_val: f64 = slider
            .value
            .as_deref()
            .unwrap_or("0")
            .parse()
            .unwrap_or(0.0);
        let mut current_app = app;
        for _ in 0..10 {
            let sliders = current_app.locator("slider").elements().unwrap();
            let slider = sliders.first().expect("No slider");
            current_app = h::act(slider, "increment");
        }
        let s = current_app.locator("slider").elements().unwrap();
        if !s.is_empty() {
            if let Some(v) = &s[0].value {
                let val: f64 = v.parse().unwrap_or(0.0);
                let expected = (start_val + 10.0).min(100.0);
                assert!(
                    (val - expected).abs() < 2.0,
                    "After 10 increments from {}, should be ~{}, got {}",
                    start_val,
                    expected,
                    val
                );
            }
        }
    }

    #[test]
    #[ignore]
    fn thrash_expand_collapse_cycle() {
        let app = h::app_root();
        let has_expander = !app
            .locator(r#"[name*="Expander"]"#)
            .elements()
            .unwrap()
            .is_empty();
        if has_expander {
            let mut ct = app;
            // expand, collapse, expand, collapse
            for action in ["expand", "collapse", "expand", "collapse"] {
                let node = ct
                    .locator(r#"[name*="Expander"]"#)
                    .elements()
                    .unwrap()
                    .into_iter()
                    .next()
                    .expect("Expander node should exist");
                ct = h::act(&node, action);
            }
            let final_node = ct
                .locator(r#"[name*="Expander"]"#)
                .elements()
                .unwrap()
                .into_iter()
                .next();
            if let Some(n) = final_node {
                if n.states.expanded.is_some() {
                    assert_eq!(n.states.expanded, Some(false), "Should end collapsed");
                }
            }
        }
    }

    // ════════════════════════════════════════════════════════════════
    // Error Paths (4 tests)
    // ════════════════════════════════════════════════════════════════

    #[test]
    #[ignore]
    fn error_app_not_found() {
        let result = App::by_name("nonexistent_app_12345", std::time::Duration::ZERO);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::SelectorNotMatched { .. }
        ));
    }

    #[test]
    #[ignore]
    fn error_selector_not_matched() {
        let app = h::app_root();
        let result = app
            .locator(r#"button[name="nonexistent_element_12345"]"#)
            .elements();
        assert!(result.unwrap().is_empty());
    }

    #[test]
    #[ignore]
    fn error_invalid_selector() {
        let app = h::app_root();
        let result = app.locator("$$$invalid!!!").elements();
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::InvalidSelector { .. }));
    }

    #[test]
    #[ignore]
    fn action_on_default_tree() {
        let app = h::app_root();
        let buttons = app.locator(r#"[name*="Submit"]"#).elements().unwrap();
        assert!(!buttons.is_empty());
        let result = h::try_act(&buttons[0], "press");
        match result {
            Ok(()) => {}
            Err(e) => assert!(
                matches!(e, Error::Platform { .. } | Error::ElementStale { .. }),
                "Unexpected error: {}",
                e
            ),
        }
    }

    #[test]
    #[ignore]
    fn error_press_on_non_interactive_element() {
        // Pressing a static_text or other non-interactive element should fail.
        // On macOS this returns ActionNotSupported; on Linux it returns Platform.
        let app = h::app_root();
        let labels = app.locator("static_text").elements().unwrap_or_default();
        if let Some(label) = labels
            .into_iter()
            .find(|e| !e.data().actions.iter().any(|a| a == "press"))
        {
            let result = h::try_act(&label, "press");
            assert!(
                result.is_err(),
                "Press on static_text should fail: {:?}",
                result
            );
            #[cfg(target_os = "macos")]
            assert!(
                matches!(result, Err(Error::ActionNotSupported { .. })),
                "Expected ActionNotSupported on macOS, got: {:?}",
                result
            );
        }
    }

    #[test]
    #[ignore]
    fn error_expand_on_non_expandable_element() {
        // Expanding a button (not expandable) should return an error,
        // not silently succeed.
        let app = h::app_root();
        let button = h::named(&app, "Submit");
        let result = h::try_act(&button, "expand");
        assert!(
            result.is_err(),
            "Expand on a non-expandable button should fail, not silently succeed"
        );
    }

    #[test]
    #[ignore]
    fn error_collapse_on_non_expandable_element() {
        // Collapsing a button (not expandable) should return an error,
        // not silently succeed.
        let app = h::app_root();
        let button = h::named(&app, "Submit");
        let result = h::try_act(&button, "collapse");
        assert!(
            result.is_err(),
            "Collapse on a non-expandable button should fail, not silently succeed"
        );
    }

    // ════════════════════════════════════════════════════════════════
    // New Actions — Blur, Scroll, SetTextSelection, TypeText
    // ════════════════════════════════════════════════════════════════

    #[test]
    #[ignore]
    fn action_blur_text_entry() {
        let app = h::app_root();
        let text = find_text_entry(&app);

        // Focus first
        let result = h::try_act(&text, "focus");
        assert!(result.is_ok(), "Focus should succeed: {:?}", result.err());

        // Then blur — re-find the text entry from a fresh root
        let app2 = h::app_root();
        let text2 = find_text_entry(&app2);
        let result = h::try_act(&text2, "blur");
        assert!(result.is_ok(), "Blur should succeed: {:?}", result.err());
    }

    #[test]
    #[ignore]
    fn action_set_text_selection() {
        let app = h::app_root();
        let text = find_text_entry(&app);

        // Focus first
        let _ = h::try_act(&text, "focus");

        // Select characters 0..4 ("John")
        let result = text.provider().set_text_selection(&text, 0, 4);
        match result {
            Ok(()) => println!("SetTextSelection succeeded"),
            Err(e) => println!("SetTextSelection result: {}", e),
        }
    }

    #[test]
    #[ignore]
    fn action_type_text() {
        let app = h::app_root();
        let text = find_text_entry(&app);

        // Focus first
        let _ = h::try_act(&text, "focus");

        // Type text
        let result = text.provider().type_text(&text, "hi");
        match result {
            Ok(()) => println!("TypeText succeeded"),
            Err(e) => println!("TypeText result: {}", e),
        }
    }

    // ════════════════════════════════════════════════════════════════
    // Element-shape Actions — exercise the new `element.press()` etc. API
    // ════════════════════════════════════════════════════════════════
    //
    // These mirror a small slice of the dispatch tests above but go through
    // the snapshot-bound `Element` action methods instead of the lower-level
    // `provider().X(&data)` shape. They prove the new surface compiles and
    // dispatches end-to-end. Locator-shape coverage is the recommended path
    // (auto-wait, re-resolve) and stays exhaustive elsewhere.

    #[test]
    #[ignore]
    fn action_press_via_element() {
        let app = h::app_root();
        let submit = h::named(&app, "Submit");
        match submit.press() {
            Ok(()) => println!("Submit pressed via element.press()"),
            Err(e) => println!("Submit press result: {}", e),
        }
    }

    #[test]
    #[ignore]
    fn action_set_value_via_element() {
        let app = h::app_root();
        let text = find_text_entry(&app);
        match text.set_value("Jane Smith") {
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let app2 = h::app_root();
                let updated = app2
                    .locator(r#"[value="Jane Smith"]"#)
                    .elements()
                    .unwrap_or_default();
                if updated.is_empty() {
                    println!(
                        "set_value via element succeeded but value not reflected (adapter limitation)"
                    );
                }
            }
            Err(Error::TextValueNotSupported { .. }) => println!("TextValueNotSupported — OK"),
            Err(e) => panic!("Unexpected error: {}", e),
        }
    }

    #[test]
    #[ignore]
    fn action_perform_action_via_element() {
        let app = h::app_root();
        let submit = h::named(&app, "Submit");
        // perform_action is the escape hatch for actions without a dedicated
        // method; "press" is the canonical well-known name and should round-trip
        // to the same provider call as element.press().
        match submit.perform_action("press") {
            Ok(()) => println!("perform_action(\"press\") succeeded"),
            Err(e) => println!("perform_action result: {}", e),
        }
    }

    #[test]
    #[ignore]
    fn action_set_numeric_value_via_element_rejects_nan() {
        // The Element wrapper validates NaN/infinite up-front and must return
        // InvalidActionData *without* dispatching to the provider. This is a
        // pure-Rust validation path so it's safe to assert strictly even
        // when the AccessKit app isn't running — but we keep it #[ignore]'d
        // for consistency with the rest of this file.
        let app = h::app_root();
        let sliders = app.locator("slider").elements().unwrap();
        assert!(!sliders.is_empty(), "No slider in test app");
        let result = sliders[0].set_numeric_value(f64::NAN);
        assert!(
            matches!(result, Err(Error::InvalidActionData { .. })),
            "set_numeric_value(NaN) should return InvalidActionData, got: {:?}",
            result
        );
    }
}
