//! The protected content switch, in a process of its own: it is process-wide,
//! so it must not change under tests that run beside it. One `#[test]` per
//! process for the same reason; the environment cases start another.

use std::sync::{mpsc, Arc};

use xa11y::capture::CaptureOptions;
use xa11y::mock::{build_provider, MockProvider};
use xa11y::*;

/// Set in the processes that [`child`] starts, naming what to check there.
const CASE: &str = "XA11Y_TEST_PROTECTED_CASE";

/// The mock's "Search" field, which holds "hello", in the given states.
fn field(provider: &Arc<MockProvider>, change: impl FnOnce(&mut StateSet)) -> Element {
    let app = provider.list_apps().expect("the mock lists its app")[0].clone();
    let app = App::from_data(provider.clone(), app);
    let found = app.locator("text_field").element().expect("Search");
    let mut data = found.data().clone();
    change(&mut data.states);
    Element::new(data, provider.clone())
}

/// What a subscriber receives for `event`.
fn delivered(event: Event) -> Event {
    let (tx, rx) = xa11y_core::event_provider::event_channel();
    tx.send(event).expect("the receiver is alive");
    Subscription::new(rx, xa11y_core::CancelHandle::noop())
        .try_recv()
        .expect("one event")
}

fn text_changed(target: Option<&Element>) -> Event {
    let mut event = mock::text_edit_events().remove(0);
    assert!(event.text_change.is_some());
    event.target = target.map(|t| t.data().clone());
    event
}

fn announcement(target: Option<&Element>) -> Event {
    let mut event = mock::announcement_events().remove(1);
    assert!(event.announcement.is_some());
    event.target = target.map(|t| t.data().clone());
    event
}

/// Run this test again in a new process whose variable is `value`.
fn child(case: &str, value: &str) {
    let out = std::process::Command::new(std::env::current_exe().expect("this executable"))
        .env(CASE, case)
        .env(PROTECTED_CONTENT_READS_ENV_VAR, value)
        .output()
        .expect("the child starts");
    assert!(
        out.status.success(),
        "{case}: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn protected_content_reads() {
    match std::env::var(CASE).as_deref() {
        Ok("off") => {
            assert!(!xa11y::protected_content_reads().unwrap());
            set_protected_content_reads(true);
            assert!(
                !xa11y::protected_content_reads().unwrap(),
                "code must not override the environment"
            );
        }
        Ok("on") => {
            assert!(xa11y::protected_content_reads().unwrap());
            set_protected_content_reads(false);
            assert!(!xa11y::protected_content_reads().unwrap());
        }
        Ok("invalid") => {
            let err = xa11y::protected_content_reads().unwrap_err();
            assert!(matches!(err, Error::InvalidConfig { .. }), "{err:?}");
            assert!(err.to_string().contains(PROTECTED_CONTENT_READS_ENV_VAR));
            // No backend may be reached with an unclear setting.
            let err = App::list().expect_err("an invalid setting stops everything");
            assert!(matches!(err, Error::InvalidConfig { .. }), "{err:?}");
        }
        Ok(other) => panic!("unknown case {other}"),
        Err(_) => {
            switch_in_code();
            child("off", "0");
            child("off", "false");
            child("on", "1");
            child("invalid", "nope");
            child("invalid", "");
        }
    }
}

fn switch_in_code() {
    let provider = build_provider();
    let password = field(&provider, |s| s.password = true);
    let unread = field(&provider, |s| s.content_withheld = true);
    let plain = field(&provider, |_| {});
    let detail = CaptureOptions::default().text(true);

    assert!(xa11y::protected_content_reads().unwrap(), "on by default");
    assert_eq!(password.text().read_all().unwrap(), "hello");
    assert!(delivered(text_changed(Some(&password)))
        .text_change
        .is_some());

    set_protected_content_reads(false);
    assert!(!xa11y::protected_content_reads().unwrap());
    let reads = provider.text_length_reads();
    for held in [&password, &unread] {
        for err in [
            held.text().read_all().unwrap_err(),
            held.text().length().unwrap_err(),
            held.select_text(0, 1).unwrap_err(),
        ] {
            assert!(matches!(err, Error::Unsupported { .. }), "{err:?}");
            assert!(err.to_string().contains("set_protected_content_reads"));
        }
        // The capture leaves the node's text out, and it is no failure.
        let capture = held.capture(&detail).unwrap();
        assert!(capture.nodes[0].text.is_none());
        assert!(delivered(text_changed(Some(held))).text_change.is_none());
        assert!(delivered(announcement(Some(held))).announcement.is_none());
    }
    assert_eq!(
        provider.text_length_reads(),
        reads,
        "the provider was asked"
    );
    assert!(provider.actions().is_empty(), "a selection was sent");
    // An unknown target could be a password field; the event still arrives.
    assert!(delivered(text_changed(None)).text_change.is_none());
    assert!(delivered(announcement(None)).announcement.is_some());

    // Everything else is untouched.
    assert_eq!(plain.text().read_all().unwrap(), "hello");
    plain.select_text(0, 1).unwrap();
    assert!(plain.capture(&detail).unwrap().nodes[0].text.is_some());
    assert!(delivered(text_changed(Some(&plain))).text_change.is_some());

    // A receiver that was already waiting sees the setting of the send.
    let (ready, wait) = mpsc::channel();
    std::thread::spawn(move || ready.send(xa11y::protected_content_reads().unwrap()));
    assert!(!wait.recv().unwrap(), "the setting holds on every thread");

    set_protected_content_reads(true);
    assert!(xa11y::protected_content_reads().unwrap());
    assert_eq!(password.text().read_all().unwrap(), "hello");
}
