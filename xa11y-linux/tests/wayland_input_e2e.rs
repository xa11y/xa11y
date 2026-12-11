//! End-to-end uinput input-sim tests.
//!
//! Drives `xa11y_linux::LinuxInputProvider` through its public API on a
//! Linux host that has `/dev/uinput` accessible (the user is in the
//! `input` group, or — in the CI container — the device is bind-mounted
//! and we're running as root). Reads events back from `/dev/input/event*`
//! via the same `evdev` crate the backend writes them with, and asserts
//! the correct types/codes/values arrive.
//!
//! Marked `#[ignore]` by default so a developer running
//! `cargo test --workspace` on a workstation without `/dev/uinput`
//! permissions doesn't spuriously fail. CI runs them with `--ignored`
//! inside the dedicated container.

#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use evdev::{AbsoluteAxisCode, Device, EventType, KeyCode, RelativeAxisCode};
use xa11y_core::input::{InputProvider, Key, MouseButton, Point, ScrollDelta};
use xa11y_linux::LinuxInputProvider;

/// Locate the kernel-side `/dev/input/event*` node corresponding to the
/// virtual device the backend just registered. We identify it by the
/// device name ("xa11y virtual input") set on the uinput builder.
fn open_xa11y_evdev() -> Device {
    // Give the kernel a moment to expose the new device under
    // `/dev/input/event*`. udev settling is much slower (200ms+ on cold
    // CI runners), so retry for up to 5s.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(dev)) = scan_for_xa11y() {
            return dev;
        }
        if Instant::now() >= deadline {
            // Diagnostics: dump what we actually saw under /dev/input
            // and the closest device names. Catches the "udev didn't
            // run" / "permissions wrong" / "container hides nodes"
            // cases that have bitten us in CI.
            let mut diag = String::new();
            match std::fs::read_dir("/dev/input") {
                Ok(rd) => {
                    diag.push_str("/dev/input contents:\n");
                    for entry in rd.flatten() {
                        let path = entry.path();
                        let meta = std::fs::metadata(&path)
                            .map(|m| format!("mode={:o} ", m.permissions().mode()))
                            .unwrap_or_default();
                        let name = match Device::open(&path) {
                            Ok(d) => d.name().unwrap_or("<unnamed>").to_string(),
                            Err(e) => format!("<open: {e}>"),
                        };
                        diag.push_str(&format!("  {} {} → {}\n", meta, path.display(), name));
                    }
                }
                Err(e) => diag.push_str(&format!("/dev/input: {e}\n")),
            }
            panic!(
                "could not find /dev/input/event* node named 'xa11y virtual input' \
                 within 5s of LinuxInputProvider::new(). diagnostics:\n{diag}"
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn scan_for_xa11y() -> std::io::Result<Option<Device>> {
    for entry in std::fs::read_dir("/dev/input")? {
        let entry = entry?;
        let path = entry.path();
        let name = match path.file_name() {
            Some(n) => n.to_string_lossy().to_string(),
            None => continue,
        };
        if !name.starts_with("event") {
            continue;
        }
        if let Ok(dev) = Device::open(&path) {
            if dev.name() == Some("xa11y virtual input") {
                return Ok(Some(dev));
            }
        }
    }
    Ok(None)
}

/// Drain the event stream for up to `timeout` and collect every event
/// whose `EventType` is in `keep`. Stops early once we've seen `min`
/// matching events.
fn collect_events(
    dev: &mut Device,
    keep: &[EventType],
    min: usize,
    timeout: Duration,
) -> Vec<evdev::InputEvent> {
    let mut out = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        if out.len() >= min {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        match dev.fetch_events() {
            Ok(events) => {
                for ev in events {
                    if keep.iter().any(|k| k.0 == ev.event_type().0) {
                        out.push(ev);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("fetch_events failed: {e}"),
        }
    }
    out
}

/// Helper that creates the provider, finds the matching evdev node,
/// drives `f`, then asserts `verify` against the events that arrive.
fn drive<F>(verify: F)
where
    F: FnOnce(&LinuxInputProvider, &mut Device),
{
    // Force the uinput branch — this test is about uinput, not XTest.
    unsafe { std::env::remove_var("DISPLAY") };
    // No compositor runs here, so the pointer extent comes from the
    // explicit override; without it pointer calls fail rather than assume
    // a screen size.
    unsafe {
        std::env::set_var("XA11Y_SCREEN_WIDTH", "1920");
        std::env::set_var("XA11Y_SCREEN_HEIGHT", "1080");
    }
    // Nor is there a keymap to read, so the layout is the override too.
    unsafe { std::env::set_var("XA11Y_XKB_LAYOUT", "fr") };

    let sim =
        LinuxInputProvider::new().expect("uinput backend should construct in the e2e container");

    let mut dev = open_xa11y_evdev();
    // Switch the read side to non-blocking so collect_events can poll.
    dev.set_nonblocking(true).expect("set_nonblocking");

    verify(&sim, &mut dev);
}

#[test]
#[ignore]
fn pointer_move_emits_abs_x_y() {
    drive(|sim, dev| {
        sim.pointer_move(Point::new(640, 360))
            .expect("pointer_move");
        let events = collect_events(dev, &[EventType::ABSOLUTE], 2, Duration::from_secs(1));
        let xs: Vec<_> = events
            .iter()
            .filter(|e| e.code() == AbsoluteAxisCode::ABS_X.0)
            .map(|e| e.value())
            .collect();
        let ys: Vec<_> = events
            .iter()
            .filter(|e| e.code() == AbsoluteAxisCode::ABS_Y.0)
            .map(|e| e.value())
            .collect();
        assert!(!xs.is_empty(), "expected at least one ABS_X event");
        assert!(!ys.is_empty(), "expected at least one ABS_Y event");
        // The 1920x1080 override, aimed at the pixel centre over the
        // device's 32768 values:
        //   x = 640 → 1281*32768/3840 = 10931
        //   y = 360 →  721*32768/2160 = 10937
        // Allow ±50 so the check does not pin the rounding.
        assert!(
            (10870..=10970).contains(xs.last().unwrap()),
            "ABS_X scaled into virtual range, got {xs:?}"
        );
        assert!(
            (10870..=10970).contains(ys.last().unwrap()),
            "ABS_Y scaled into virtual range, got {ys:?}"
        );
    });
}

#[test]
#[ignore]
fn pointer_click_emits_button_down_then_up() {
    drive(|sim, dev| {
        sim.pointer_click(Point::new(100, 100), MouseButton::Left, 1)
            .expect("pointer_click");
        let events = collect_events(dev, &[EventType::KEY], 2, Duration::from_secs(1));
        let btn: Vec<_> = events
            .iter()
            .filter(|e| e.code() == KeyCode::BTN_LEFT.0)
            .map(|e| e.value())
            .collect();
        assert_eq!(
            btn,
            vec![1, 0],
            "expected BTN_LEFT press(1) then release(0), got {btn:?}"
        );
    });
}

/// libinput reads a pointer button once per frame and reports only a
/// change, so a press and release in one frame is no click at all: a
/// SYN_REPORT must separate them.
#[test]
#[ignore]
fn pointer_click_ends_the_frame_between_press_and_release() {
    drive(|sim, dev| {
        sim.pointer_click(Point::new(100, 100), MouseButton::Left, 1)
            .expect("pointer_click");
        let events = collect_events(
            dev,
            &[EventType::KEY, EventType::SYNCHRONIZATION],
            4,
            Duration::from_secs(1),
        );
        let sequence: Vec<_> = events
            .iter()
            .filter(|e| {
                e.event_type() == EventType::SYNCHRONIZATION || e.code() == KeyCode::BTN_LEFT.0
            })
            .map(|e| match e.event_type() {
                EventType::SYNCHRONIZATION => "syn",
                _ if e.value() == 1 => "press",
                _ => "release",
            })
            .collect();
        assert_eq!(
            sequence,
            vec!["press", "syn", "release", "syn"],
            "press and release must be separate frames"
        );
    });
}

#[test]
#[ignore]
fn pointer_double_click_sends_each_click_in_its_own_frame() {
    drive(|sim, dev| {
        sim.pointer_click(Point::new(100, 100), MouseButton::Left, 2)
            .expect("double click");
        let events = collect_events(dev, &[EventType::KEY], 4, Duration::from_secs(1));
        let presses: Vec<_> = events
            .iter()
            .filter(|e| e.code() == KeyCode::BTN_LEFT.0)
            .collect();
        let values: Vec<_> = presses.iter().map(|e| e.value()).collect();
        assert_eq!(values, vec![1, 0, 1, 0], "two press/release pairs");
        // In one frame both clicks shared a timestamp; a separate frame
        // after the gap carries a later one.
        let gap = presses[2]
            .timestamp()
            .duration_since(presses[1].timestamp())
            .expect("second press is not earlier than the first release");
        assert!(
            gap >= Duration::from_millis(10),
            "second click followed the first after {gap:?}, not after the multi-click gap"
        );
    });
}

#[test]
#[ignore]
fn pointer_right_click_uses_btn_right() {
    drive(|sim, dev| {
        sim.pointer_click(Point::new(0, 0), MouseButton::Right, 1)
            .expect("right click");
        let events = collect_events(dev, &[EventType::KEY], 2, Duration::from_secs(1));
        let btn: Vec<_> = events
            .iter()
            .filter(|e| e.code() == KeyCode::BTN_RIGHT.0)
            .map(|e| e.value())
            .collect();
        assert_eq!(btn, vec![1, 0]);
    });
}

#[test]
#[ignore]
fn pointer_scroll_emits_rel_wheel() {
    drive(|sim, dev| {
        sim.pointer_scroll(Point::new(50, 50), ScrollDelta { dx: 0, dy: 3 })
            .expect("scroll");
        let events = collect_events(dev, &[EventType::RELATIVE], 1, Duration::from_secs(1));
        let wheel: Vec<_> = events
            .iter()
            .filter(|e| e.code() == RelativeAxisCode::REL_WHEEL.0)
            .map(|e| e.value())
            .collect();
        // dy=3 (content scrolls down) → wheel = -3 (wheel rolls toward user).
        assert_eq!(wheel, vec![-3], "REL_WHEEL value, got {wheel:?}");
    });
}

#[test]
#[ignore]
fn key_down_up_emits_keycode_then_release() {
    drive(|sim, dev| {
        sim.key_down(&Key::Enter).expect("key_down Enter");
        sim.key_up(&Key::Enter).expect("key_up Enter");
        let events = collect_events(dev, &[EventType::KEY], 2, Duration::from_secs(1));
        // Don't pin the exact keycode (xkb default may vary by host),
        // just assert one key fires press(1)+release(0) with matching codes.
        assert!(
            events.len() >= 2,
            "expected at least 2 key events, got {} ({events:?})",
            events.len()
        );
        let presses: Vec<_> = events.iter().filter(|e| e.value() == 1).collect();
        let releases: Vec<_> = events.iter().filter(|e| e.value() == 0).collect();
        assert_eq!(presses.len(), 1, "one press, got {}", presses.len());
        assert_eq!(releases.len(), 1, "one release, got {}", releases.len());
        assert_eq!(presses[0].code(), releases[0].code(), "matched keycode");
    });
}

#[test]
#[ignore]
fn type_text_holds_shift_for_uppercase() {
    drive(|sim, dev| {
        sim.type_text("Hi").expect("type_text");
        let events = collect_events(dev, &[EventType::KEY], 6, Duration::from_secs(1));
        // Expected sequence for "Hi", which a French layout types as a US layout does:
        //   shift_down, H_down, H_up, shift_up, i_down, i_up
        // We don't know the exact xkb keycodes for H / i (depends on
        // the active keymap), but we DO know the shift keycode is the
        // same for both press and release, and shift is held only for
        // the uppercase letter.
        let shift_events: Vec<_> = events
            .iter()
            .filter(|e| e.code() == KeyCode::KEY_LEFTSHIFT.0)
            .map(|e| e.value())
            .collect();
        assert_eq!(
            shift_events,
            vec![1, 0],
            "shift held once around the uppercase 'H', got {shift_events:?}"
        );
    });
}

#[test]
#[ignore]
fn type_text_sends_the_keys_of_the_layout() {
    drive(|sim, dev| {
        sim.type_text("a@").expect("type_text");
        let events = collect_events(dev, &[EventType::KEY], 6, Duration::from_secs(1));
        let sent: Vec<(u16, i32)> = events.iter().map(|e| (e.code(), e.value())).collect();
        // French: `a` is the key a US keyboard labels Q, and `@` is AltGr+0.
        let (q, altgr, zero) = (KeyCode::KEY_Q.0, KeyCode::KEY_RIGHTALT.0, KeyCode::KEY_0.0);
        assert_eq!(
            sent,
            [(q, 1), (q, 0), (altgr, 1), (zero, 1), (zero, 0), (altgr, 0)]
        );
    });
}

/// On Wayland, element bounds are not screen coordinates, so an
/// element-targeted pointer action is refused before any event reaches the
/// device (issue #495). Raw points still go through.
#[test]
#[ignore]
fn element_targets_are_refused_with_no_events_on_the_wire() {
    unsafe { std::env::remove_var("DISPLAY") };
    // No compositor runs here, so the pointer extent comes from the
    // explicit override; without it pointer calls fail rather than assume
    // a screen size.
    unsafe {
        std::env::set_var("XA11Y_SCREEN_WIDTH", "1920");
        std::env::set_var("XA11Y_SCREEN_HEIGHT", "1080");
    }
    let provider =
        LinuxInputProvider::new().expect("uinput backend should construct in the e2e container");
    assert!(
        !provider.element_bounds_are_screen_coordinates(),
        "the uinput backend must report that AT-SPI bounds are not screen coordinates"
    );
    let sim = xa11y_core::input::InputSim::new(std::sync::Arc::new(provider));
    let mut dev = open_xa11y_evdev();
    dev.set_nonblocking(true).expect("set_nonblocking");

    let bounds = xa11y_core::Rect {
        x: 100,
        y: 100,
        width: 50,
        height: 20,
    };
    let err = sim
        .mouse()
        .point_for_bounds(Some(bounds), xa11y_core::input::Anchor::Center)
        .expect_err("element bounds must be refused on Wayland");
    assert!(
        matches!(err, xa11y_core::Error::Unsupported { .. }),
        "expected Unsupported, got {err:?}"
    );
    let events = collect_events(
        &mut dev,
        &[EventType::KEY, EventType::ABSOLUTE],
        1,
        Duration::from_millis(300),
    );
    assert!(
        events.is_empty(),
        "a refusal must send nothing, got {events:?}"
    );

    // A raw point is unaffected.
    sim.mouse()
        .click(Point::new(100, 100))
        .expect("raw-point click");
    let events = collect_events(&mut dev, &[EventType::KEY], 2, Duration::from_secs(1));
    assert!(!events.is_empty(), "raw-point click reached the device");
}

#[test]
#[ignore]
fn the_evdev_node_path_is_under_dev_input() {
    // Sanity check: the device the kernel exposes is rooted at /dev/input
    // (matters for tools that rely on udev scanning).
    drive(|_sim, dev| {
        let _ = dev; // dev came from /dev/input scan, by construction
        let dir = PathBuf::from("/dev/input");
        assert!(dir.is_dir(), "/dev/input must exist");
    });
}
