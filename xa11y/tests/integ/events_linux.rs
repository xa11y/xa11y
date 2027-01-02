//! Linux-only event-subscription end-to-end tests.
//!
//! The parent `mod events_linux` declaration in `integ/mod.rs` is gated
//! with `#[cfg(target_os = "linux")]`, so tests in this file don't need
//! per-item `#[cfg]` attributes.
//!
//! These tests exercise the native AT-SPI2 event subscription backend
//! against the AccessKit test app. They are `#[ignore]` like all the
//! other integration tests; CI runs them via `scripts/run_integ_tests.sh`
//! (Xvfb + dbus-run-session + at-spi2-registryd).
//!
//! AccessKit's Linux bridge (accesskit_unix) publishes AT-SPI2 signals
//! whenever a tree update touches the relevant properties:
//!
//!     AT-SPI2 signal                        → xa11y EventKind
//!     Focus:Focus                           → FocusChanged
//!     Object:StateChanged(focused,true)     → FocusChanged + StateChanged{Focused}
//!     Object:StateChanged(checked,_)        → StateChanged{Checked}
//!     Object:StateChanged(enabled,_)        → StateChanged{Enabled}
//!     Object:StateChanged(iconified,_)      → StateChanged{Minimized}
//!     Object:PropertyChange(accessible-name) → NameChanged
//!     Object:ValueChanged (slider/range)    → ValueChanged
//!     Object:ValueChanged (text role)       → ValueChanged + TextChanged
//!     Object:TextChanged(insert|delete)     → TextChanged (+ text_change)
//!     Object:TextCaretMoved                 → TextSelectionChanged
//!     Object:TextSelectionChanged           → TextSelectionChanged
//!     Object:ChildrenChanged                → StructureChanged
//!     Object:SelectionChanged               → SelectionChanged
//!     Object:Announcement                   → Announcement
//!     Window:Create / Activate              → WindowOpened / WindowActivated
//!     Window:Destroy / Deactivate           → WindowClosed / WindowDeactivated
//!
//! AT-SPI2 has no menu open/close signal, so MenuOpened/MenuClosed
//! never fire on Linux — the design doc calls this out explicitly.
//!
//! Unlike the macOS tests, these tests MUST NOT catch Error::Timeout
//! and pass silently — a hard panic on timeout is the only way to
//! surface real regressions.

#[cfg(test)]
mod tests {
    use crate::integ as h;
    use xa11y::*;

    fn ensure_checkbox_linux(app: &App, want_on: bool) {
        let chk = app
            .locator("check_box")
            .element()
            .expect("check_box not found");
        let is_on = chk.states.checked == Some(Toggled::On);
        if is_on != want_on {
            // AccessKit's AT-SPI bridge exposes checkbox toggling as the
            // generic "click" action, not a separate "toggle" — so go
            // through press() to match the existing action_toggle_checkbox
            // integration test.
            chk.press().expect("press failed");
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }

    // ── Subscription mechanics ──

    #[test]
    #[ignore]
    fn event_try_recv_returns_none_when_idle_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let sub = app.subscribe().expect("subscribe");

        // Drain any signals that may have been queued during subscription setup
        // (AT-SPI2 often replays focus/state bits to new subscribers).
        std::thread::sleep(Duration::from_millis(300));
        while sub.try_recv().is_some() {}

        assert!(sub.try_recv().is_none());
    }

    #[test]
    #[ignore]
    fn event_recv_times_out_when_idle_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let sub = app.subscribe().expect("subscribe");

        std::thread::sleep(Duration::from_millis(300));
        while sub.try_recv().is_some() {}

        let r = sub.recv(Duration::from_millis(300));
        assert!(
            matches!(r, Err(Error::Timeout { .. })),
            "expected Timeout, got {:?}",
            r
        );
    }

    #[test]
    #[ignore]
    fn event_drop_unsubscribes_cleanly_linux() {
        let app = h::app_root();
        {
            let _sub = app.subscribe().expect("subscribe");
        }
        // Re-subscribing after drop must not hang or fail: the cancel
        // closure removes every match rule and joins the iterator thread
        // before returning, so the second subscribe starts clean.
        let _sub2 = app.subscribe().expect("re-subscribe");
    }

    #[test]
    #[ignore]
    fn event_metadata_populated_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let expected_pid = app.pid;

        // Drive a deterministic event via the slider — setting a distinct
        // value always fires Object:ValueChanged, independent of prior
        // test state.
        let slider = app.locator(r#"[role="slider"]"#).element().expect("slider");
        let target_val = if slider.numeric_value == Some(42.0) {
            17.0
        } else {
            42.0
        };

        let sub = app.subscribe().expect("subscribe");
        slider
            .provider()
            .set_numeric_value(&slider, target_val)
            .expect("set_numeric_value");

        let event = sub
            .wait_for(|_| true, Duration::from_secs(3))
            .expect("at least one event must arrive within 3s");

        if let Some(pid) = expected_pid {
            assert_eq!(event.app_pid, pid, "app_pid must match subscribed app");
        }
        assert!(!event.app_name.is_empty(), "app_name must be populated");
    }

    // ── Per-EventKind end-to-end tests ──

    /// FocusChanged: focus a non-default *enabled* button to force a real
    /// focus move. AccessKit's AT-SPI bridge fires `StateChanged(focused,
    /// true)` from `focus_moved()`, which we map to `FocusChanged`.
    ///
    /// "Enabled" matters: the test-app's initial focus is Submit; focusing
    /// the Cancel button (disabled by default until the Terms checkbox is
    /// ticked) produces no AT-SPI signal because AccessKit skips focus
    /// diffs involving disabled nodes. Using the always-enabled "New"
    /// toolbar button gives a deterministic focus transition.
    #[test]
    #[ignore]
    fn event_focus_changed_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let target = app
            .locator(r#"button[name="New"]"#)
            .element()
            .expect("New button not found");

        let sub = app.subscribe().expect("subscribe");
        target.focus().expect("focus failed");

        let event = sub
            .wait_for(
                |e| e.kind == EventKind::FocusChanged,
                Duration::from_secs(3),
            )
            .expect("FocusChanged must be delivered within 3s");

        assert_eq!(event.kind, EventKind::FocusChanged);
        let tgt = event.target.expect("FocusChanged target must be populated");
        assert_eq!(
            tgt.role,
            Role::Button,
            "expected Button, got {:?}",
            tgt.role
        );
    }

    /// ValueChanged: setting the slider fires Object:ValueChanged on the
    /// slider element, which the Linux backend maps to ValueChanged.
    #[test]
    #[ignore]
    fn event_value_changed_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let slider = app
            .locator(r#"[role="slider"]"#)
            .element()
            .expect("slider not found");

        let sub = app.subscribe().expect("subscribe");
        slider
            .provider()
            .set_numeric_value(&slider, 73.0)
            .expect("set_numeric_value failed");

        let event = sub
            .wait_for(
                |e| e.kind == EventKind::ValueChanged,
                Duration::from_secs(3),
            )
            .expect("ValueChanged must be delivered within 3s");
        assert_eq!(event.kind, EventKind::ValueChanged);
        let tgt = event.target.expect("target");
        assert_eq!(tgt.role, Role::Slider);
    }

    /// NameChanged: pressing Submit mutates the status label's name,
    /// which the AccessKit bridge publishes as Object:PropertyChange
    /// with detail="accessible-name".
    #[test]
    #[ignore]
    fn event_name_changed_linux() {
        use std::time::Duration;

        // Step 1: prime status to "Please agree to terms" (checkbox off).
        let app = h::app_root();
        ensure_checkbox_linux(&app, false);
        let app = h::app_root();
        let submit = h::named(&app, "Submit");
        submit
            .provider()
            .press(&submit)
            .expect("prime press failed");
        std::thread::sleep(Duration::from_millis(200));

        // Step 2: flip checkbox on so the next Submit press drives status
        // to "Submitted", guaranteed distinct from step 1.
        let app = h::app_root();
        ensure_checkbox_linux(&app, true);
        std::thread::sleep(Duration::from_millis(200));

        // Step 3: subscribe, press Submit, assert NameChanged.
        let app = h::app_root();
        let sub = app.subscribe().expect("subscribe");
        let submit = h::named(&app, "Submit");
        submit
            .provider()
            .press(&submit)
            .expect("trigger press failed");

        let event = sub
            .wait_for(|e| e.kind == EventKind::NameChanged, Duration::from_secs(3))
            .expect("NameChanged must be delivered within 3s");
        assert_eq!(event.kind, EventKind::NameChanged);

        // Cleanup: restore checkbox to Off so later alphabetically-sorted
        // tests (e.g. `state_checked_off_on_checkbox`,
        // `thrash_toggle_checkbox_*`) see the same initial state. The
        // integ suite runs `--test-threads=1` against a single long-lived
        // test-app process, so sticky widget state carries between tests.
        drop(sub);
        let app = h::app_root();
        ensure_checkbox_linux(&app, false);
    }

    // TextChanged: no end-to-end test yet on Linux.
    //
    // AccessKit's AT-SPI bridge only emits Object:TextChanged when the
    // AccessKit tree's text content changes (via TextInserted / TextRemoved
    // diffs), but the xa11y `set_value` path goes through AT-SPI's
    // EditableText interface — which AccessKit's bridge does not implement
    // — so the tree never observes a mutation and no signal fires. Driving
    // real text changes on Linux requires either a GTK/Qt test harness or
    // AccessKit test-app enhancements (e.g. exposing the text field via a
    // bridged EditableText provider). The mapping itself is covered by
    // the `signal_to_kinds` unit tests in xa11y-linux.

    /// Announcement: pressing the "Announce" button mutates the live
    /// region's value. AccessKit's AT-SPI bridge emits
    /// `Object:Announcement` for `Live::Polite` nodes whenever their name
    /// (which for `Role::Label` is derived from `value()`) changes; the
    /// Linux backend maps that to `Announcement`.
    #[test]
    #[ignore]
    fn event_announcement_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let announce = app
            .locator(r#"button[name="Announce"]"#)
            .element()
            .expect("Announce button not found");

        let sub = app.subscribe().expect("subscribe");
        announce.press().expect("press failed");

        let event = sub
            .wait_for(
                |e| e.kind == EventKind::Announcement,
                Duration::from_secs(3),
            )
            .expect("Announcement must be delivered within 3s");
        assert_eq!(event.kind, EventKind::Announcement);
        // AccessKit sends the region's new text and its politeness (#480).
        let info = event
            .announcement
            .as_ref()
            .expect("an announcement payload");
        assert_eq!(info.origin, AnnouncementOrigin::Request);
        assert!(
            info.text
                .as_deref()
                .is_some_and(|t| t.starts_with("Announcement #")),
            "{info:?}"
        );
        assert_eq!(info.politeness, Some(Politeness::Polite));
    }

    /// `subscribe_with` keeps only the kinds asked for, and refuses one this
    /// platform never sends (#480).
    #[test]
    #[ignore]
    fn subscribe_with_filters_kinds_and_refuses_undeliverable_ones() {
        use std::time::Duration;
        let app = h::app_root();
        let sub = app
            .subscribe_with(&SubscribeOptions::new().kinds(["announcement"]))
            .expect("subscribe");
        app.locator(r#"button[name="Announce"]"#)
            .press()
            .expect("press Announce");
        let event = sub.recv(Duration::from_secs(3)).expect("an event");
        assert_eq!(
            event.kind,
            EventKind::Announcement,
            "only the kind asked for"
        );
        let err = app
            .subscribe_with(&SubscribeOptions::new().kinds(["menu_opened"]))
            .err()
            .expect("AT-SPI has no menu-opened signal");
        assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    }

    /// Each filtered subscription receives its own kinds from the app's real
    /// signals, acted on as soon as `subscribe` returns, and a dialog opened
    /// after `subscribe` still reports its close when only `window_closed`
    /// was asked for.
    #[test]
    #[ignore]
    fn filtered_subscriptions_deliver_their_kinds_linux() {
        use std::time::Duration;
        let app = h::app_root();
        ensure_checkbox_linux(&app, false);
        let only = |kind: &str| {
            app.subscribe_with(&SubscribeOptions::new().kinds([kind]))
                .expect("subscribe")
        };

        let states = only("state_changed");
        app.locator("check_box").press().expect("press check_box");
        states
            .wait_for(
                |e| {
                    matches!(
                        e.kind,
                        EventKind::StateChanged {
                            flag: StateFlag::Checked,
                            value: true,
                            ..
                        }
                    ) && e.target.as_ref().is_some_and(|t| t.role == Role::CheckBox)
                },
                Duration::from_secs(5),
            )
            .expect("StateChanged{Checked} on a state_changed subscription");
        drop(states);
        ensure_checkbox_linux(&app, false);

        let opened = only("window_opened");
        let closed = only("window_closed");
        let mut dialog = DialogCleanup;
        app.locator(r#"button[name="Open Dialog"]"#)
            .press()
            .expect("press Open Dialog");
        let event = opened
            .recv(Duration::from_secs(5))
            .expect("WindowOpened on a window_opened subscription");
        assert_eq!(event.kind, EventKind::WindowOpened);
        app.locator(r#"button[name="Close Dialog"]"#)
            .press()
            .expect("press Close Dialog");
        dialog.wait_closed();
        let event = closed
            .recv(Duration::from_secs(5))
            .expect("WindowClosed on a window_closed subscription");
        assert_eq!(event.kind, EventKind::WindowClosed);
        assert_eq!(
            event.target.expect("target").name.as_deref(),
            Some("xa11y Test Dialog")
        );
    }

    /// StateChanged{Checked}: pressing the checkbox fires
    /// Object:StateChanged(checked, new_value), which the Linux backend
    /// maps to StateChanged{Checked}. AccessKit doesn't expose a distinct
    /// "toggle" action on Linux — `press` is the canonical way to flip a
    /// checkbox (see the pre-existing `action_toggle_checkbox` integration
    /// test, which also uses press).
    #[test]
    #[ignore]
    fn event_state_changed_checked_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let chk = app
            .locator("check_box")
            .element()
            .expect("check_box not found");
        let was_on = chk.states.checked == Some(Toggled::On);

        let sub = app.subscribe().expect("subscribe");
        chk.press().expect("press failed");

        let event = sub
            .wait_for(
                |e| {
                    matches!(
                        e.kind,
                        EventKind::StateChanged {
                            flag: StateFlag::Checked,
                            ..
                        }
                    )
                },
                Duration::from_secs(3),
            )
            .expect("StateChanged{Checked} must be delivered within 3s");

        match event.kind {
            EventKind::StateChanged {
                flag: StateFlag::Checked,
                value,
                ..
            } => {
                assert_eq!(value, !was_on, "checked flag must flip");
            }
            other => panic!("unexpected kind: {:?}", other),
        }

        // Restore the checkbox to its pre-test state so later tests in the
        // same `cargo test --test-threads=1` run (e.g. `state_checked_off_
        // on_checkbox`, `thrash_toggle_checkbox_5_times`) see the app in
        // its expected initial state. The macOS/Windows counterparts of
        // this test run against isolated processes in their respective
        // harnesses, so they don't need this cleanup.
        let app = h::app_root();
        let chk = app
            .locator("check_box")
            .element()
            .expect("check_box not found (post-test)");
        if (chk.states.checked == Some(Toggled::On)) != was_on {
            chk.provider()
                .press(&chk)
                .expect("post-test press to restore checkbox");
        }
    }

    /// A switch reports its change as Object:StateChanged(pressed), which must
    /// arrive as StateChanged{Checked} with a target that agrees (#814).
    #[test]
    #[ignore]
    fn event_state_changed_checked_on_a_switch_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let switch = h::one(&app, r#"switch[name="Enable feature"]"#);
        assert_eq!(switch.states.checked, Some(Toggled::Off));
        let sub = app.subscribe().expect("subscribe");

        for (value, state) in [(true, Toggled::On), (false, Toggled::Off)] {
            switch.press().expect("press failed");
            let event = sub
                .wait_for(
                    |e| {
                        matches!(
                            e.kind,
                            EventKind::StateChanged {
                                flag: StateFlag::Checked,
                                ..
                            }
                        )
                    },
                    Duration::from_secs(3),
                )
                .expect("StateChanged{Checked} must be delivered within 3s");
            assert_eq!(
                event.kind,
                EventKind::state_changed(StateFlag::Checked, value)
            );
            let target = event.target.expect("event target");
            assert_eq!(target.role, Role::Switch);
            assert_eq!(target.states.checked, Some(state));
        }
    }

    // ── Event targets are live handles (#480) ──

    /// The target of a real event is a handle into the subscribing
    /// provider, not a snapshot: wrapped in an `Element`, it advertises the
    /// actions a queried element would and `press` reaches the live node.
    ///
    /// Pressing the checkbox through its own event's target flips it back,
    /// which is both the proof and the cleanup.
    #[test]
    #[ignore]
    fn event_target_is_actionable_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let chk = app
            .locator("check_box")
            .element()
            .expect("check_box not found");
        let was_on = chk.states.checked == Some(Toggled::On);

        let sub = app.subscribe().expect("subscribe");
        chk.press().expect("press failed");
        let event = sub
            .wait_for(
                |e| {
                    matches!(
                        e.kind,
                        EventKind::StateChanged {
                            flag: StateFlag::Checked,
                            ..
                        }
                    )
                },
                Duration::from_secs(3),
            )
            .expect("StateChanged{Checked} must be delivered within 3s");
        drop(sub);

        let data = event.target.expect("StateChanged target must be populated");
        assert_ne!(data.handle, 0, "an event target is a live handle");
        assert_eq!(data.role, Role::CheckBox);
        assert_eq!(
            data.actions, chk.actions,
            "the target advertises what a queried element advertises"
        );
        let target = Element::new(data, std::sync::Arc::clone(app.provider()));
        target.check_alive().expect("the target names a live node");
        assert!(
            target.same_as(&chk).expect("identity"),
            "the target is the checkbox that changed"
        );

        target.press().expect("press through the event target");
        let flipped_back = (0..30).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            let now = app
                .locator("check_box")
                .element()
                .expect("check_box not found (after)");
            (now.states.checked == Some(Toggled::On)) == was_on
        });
        assert!(
            flipped_back,
            "pressing the event target must toggle the live checkbox back"
        );
    }

    /// A subscription covers windows the application opens after it
    /// started (#480): the dialog's "Close Dialog" button takes focus when
    /// the dialog opens, and that focus event arrives with a live target
    /// inside the dialog. Pressing the target closes the dialog, after which
    /// the same target is stale rather than acting on whatever its handle
    /// would resolve to now.
    #[test]
    #[ignore]
    fn event_subscription_covers_windows_opened_after_subscribe_linux() {
        use std::time::Duration;
        let app = h::app_root();
        let sub = app.subscribe().expect("subscribe");
        let mut dialog = DialogCleanup;
        app.locator(r#"button[name="Open Dialog"]"#)
            .press()
            .expect("press Open Dialog");

        let event = sub
            .wait_for(
                |e| {
                    e.kind == EventKind::FocusChanged
                        && e.target
                            .as_ref()
                            .is_some_and(|t| t.name.as_deref() == Some("Close Dialog"))
                },
                Duration::from_secs(5),
            )
            .expect("FocusChanged on the new dialog's button must be delivered within 5s");
        let target = Element::new(
            event.target.expect("FocusChanged target"),
            std::sync::Arc::clone(app.provider()),
        );
        assert_eq!(target.role, Role::Button);
        assert!(
            target.actions.iter().any(|a| a == "press"),
            "the target advertises press: {:?}",
            target.actions
        );
        // The handle navigates like a queried element: its window is the
        // dialog opened after `subscribe`.
        let mut window = target.clone();
        while !matches!(window.role, Role::Window | Role::Dialog) {
            window = window
                .parent()
                .expect("parent of the event target")
                .expect("the target sits in a window");
        }
        assert_eq!(window.name.as_deref(), Some("xa11y Test Dialog"));

        target
            .press()
            .expect("press Close Dialog through the event target");
        dialog.wait_closed();

        match target.press() {
            Err(Error::ElementStale { .. }) => {}
            other => panic!("press on a closed dialog's button: expected stale, got {other:?}"),
        }

        // The closed window's own target is a handle too, and an action on
        // a destroyed window is stale, not performed on whatever answers.
        let closed = sub
            .wait_for(
                |e| {
                    e.kind == EventKind::WindowClosed
                        && e.target
                            .as_ref()
                            .is_some_and(|t| t.name.as_deref() == Some("xa11y Test Dialog"))
                },
                Duration::from_secs(5),
            )
            .expect("WindowClosed for the dialog must be delivered within 5s");
        let window = Element::new(
            closed.target.expect("WindowClosed target"),
            std::sync::Arc::clone(app.provider()),
        );
        assert_ne!(window.handle, 0, "a WindowClosed target is a handle");
        match window.close() {
            Err(Error::ElementStale { .. }) => {}
            other => panic!("close on a closed window: expected stale, got {other:?}"),
        }
    }

    /// Closes the test app's dialog if a test leaves it open, so the shared
    /// app instance the suite runs against starts every test with one window.
    struct DialogCleanup;

    impl DialogCleanup {
        /// Wait until "Close Dialog" is gone from the accessibility tree.
        fn wait_closed(&mut self) {
            use std::time::Duration;
            h::app_root()
                .locator(r#"button[name="Close Dialog"]"#)
                .wait_detached(Duration::from_secs(5))
                .expect("the dialog closes");
        }
    }

    impl Drop for DialogCleanup {
        fn drop(&mut self) {
            // Best effort: `Drop` must not unwind, and a dialog that is
            // already closed has nothing to clean up.
            if let Ok(btn) = h::app_root()
                .locator(r#"button[name="Close Dialog"]"#)
                .element()
            {
                let _ = btn.press();
            }
        }
    }

    // StructureChanged, SelectionChanged, WindowOpened and the window
    // activation kinds — AccessKit's AT-SPI bridge may or may not synthesize
    // these for the specific widgets in the test app. They're covered by the
    // dispatch table's unit tests (xa11y-linux::events::tests); when the
    // bridge does emit them, the test-app-independent pathway forwards them
    // correctly. A dedicated Linux-specific test harness (or AccessKit
    // bridge widgets that reliably emit these signals) would be the right
    // place to add end-to-end coverage later. Announcement has its own test
    // above, and WindowClosed is asserted by
    // `event_subscription_covers_windows_opened_after_subscribe_linux`.
}
