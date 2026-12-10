//! UIA `Invoke` for a provider that runs the activation inside the call
//! (issue #744).
//!
//! `IInvokeProvider::Invoke` is documented to return without blocking,
//! "particularly critical for controls that, directly or indirectly, launch
//! a modal dialog when invoked". WinForms' button provider does not: it
//! raises `Click` inside the call, so a handler that shows a `MessageBox`
//! keeps the call open until the box closes. Measured on the Windows runner,
//! the app then answers no UIA request at all, whether it addresses the
//! dialog or any other window of the process, until the dialog closes. When
//! UIA's transaction timeout ends the call on the client's side, the app is
//! still inside it.
//!
//! So nothing that goes through UIA can observe or dismiss that dialog,
//! and an `Invoke` made on the caller's thread holds the caller for the
//! whole 20 s transaction timeout before failing with an `UIA_E_TIMEOUT`
//! that names nothing. Here the call runs on a worker thread instead. While
//! it is pending, the provider watches the process's top-level windows
//! through the window manager, which does not depend on UIA. If a window
//! appears whose owner is disabled, which is how Windows shows a modal
//! dialog, the press fails at once and names the dialog. The worker's call
//! completes on its own when the dialog closes, or when UIA's transaction
//! timeout ends it.
//!
//! The press does not report success in that case: the click handler has
//! started, but whether it completes is not known, and the dialog has to be
//! dismissed some other way before the app answers again. The error is a
//! `Timeout` with delivery `Unknown`, so a caller does not press again.
use super::*;
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::time::{Duration, Instant};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::InternalGetWindowText;
use xa11y_core::{Deadline, Delivery, Diagnosis};

/// How often a pending `Invoke` checks for a modal dialog and for the
/// caller's deadline. A provider that returns at once, as the UIA contract
/// asks, is never polled.
const POLL: Duration = Duration::from_millis(50);

/// The upper bound on waiting for the worker when nothing else ends the
/// wait. UIA ends the call itself at its transaction timeout, so this only
/// matters if UIA does not.
const WORKER_BOUND: Duration =
    Duration::from_millis((UIA_CONNECTION_TIMEOUT_MS + UIA_TRANSACTION_TIMEOUT_MS) as u64 + 5_000);

/// One top-level window, as the window manager reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WindowFacts {
    pub hwnd: isize,
    pub visible: bool,
    /// The window's owner (`GetWindow(GW_OWNER)`), when it has one.
    pub owner: Option<isize>,
    /// Whether the owner accepts input. Windows disables a modal dialog's
    /// owner for as long as the dialog is shown.
    pub owner_enabled: bool,
    pub title: String,
    pub owner_title: String,
}

/// The modal dialog among `now` that `before` did not have: visible, and
/// owned by a window that is disabled.
///
/// A dialog already open before the press is not one the press opened, and
/// pressing a control inside it must not be reported as opening it.
pub(super) fn new_modal_dialog<'a>(
    before: &HashSet<isize>,
    now: &'a [WindowFacts],
) -> Option<&'a WindowFacts> {
    now.iter()
        .find(|w| w.visible && w.owner.is_some() && !w.owner_enabled && !before.contains(&w.hwnd))
}

/// Every top-level window of `pid`.
fn top_level_windows_of(pid: u32) -> Result<Vec<HWND>> {
    unsafe extern "system" fn collect(hwnd: HWND, param: LPARAM) -> BOOL {
        let (pid, all) = unsafe { &mut *(param.0 as *mut (u32, Vec<HWND>)) };
        if hwnd_pid(hwnd) == *pid {
            all.push(hwnd);
        }
        true.into()
    }
    let mut state: (u32, Vec<HWND>) = (pid, Vec::new());
    unsafe { EnumWindows(Some(collect), LPARAM((&raw mut state) as isize)) }.map_err(|e| {
        Error::platform(
            e.code().0 as i64,
            format!("EnumWindows failed while watching a pending Invoke for a modal dialog: {e}"),
        )
    })?;
    Ok(state.1)
}

/// The title the window manager holds for `hwnd`. `InternalGetWindowText`
/// never sends `WM_GETTEXT`, so a window whose thread is busy cannot stall
/// it, even when xa11y runs in the app's own process.
fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..usize::try_from(len).unwrap_or(0)])
}

/// The window-manager facts for every top-level window of `pid`. None of
/// these reads sends a message to the window, so a window whose thread is
/// inside a call cannot block them.
fn window_facts(pid: u32) -> Result<Vec<WindowFacts>> {
    Ok(top_level_windows_of(pid)?
        .into_iter()
        .map(|hwnd| {
            // `GetWindow` fails with a null HWND when there is no owner.
            let owner = match unsafe { GetWindow(hwnd, GW_OWNER) } {
                Ok(owner) if !owner.0.is_null() => Some(owner),
                _ => None,
            };
            WindowFacts {
                hwnd: hwnd.0 as isize,
                visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
                owner: owner.map(|o| o.0 as isize),
                owner_enabled: owner.is_none_or(|o| unsafe { IsWindowEnabled(o) }.as_bool()),
                title: window_title(hwnd),
                owner_title: owner.map(window_title).unwrap_or_default(),
            }
        })
        .collect())
}

fn invoke_result(result: windows::core::Result<()>) -> Result<()> {
    result.or_else(|e| {
        if is_event_subscriber_failure(&e) {
            Ok(())
        } else {
            Err(Error::platform(e.code().0 as i64, "Invoke failed"))
        }
    })
}

/// The error for a press whose `Invoke` opened `dialog` and has not returned.
pub(super) fn modal_error(subject: &str, dialog: &WindowFacts, elapsed: Duration) -> Error {
    Error::timeout(elapsed).diagnose(
        Diagnosis::new()
            .condition(format!("UIA Invoke on {subject} to return"))
            .pending(format!("UIA Invoke on {subject}"))
            .last_observed(format!(
                "the app opened modal window {:?} (HWND {:#x}) over {:?}, and its \
                 Invoke has not returned. The provider is running the click inside \
                 the call, so the app answers no UIA request until the dialog \
                 closes: read or dismiss it with input simulation or by hand. The \
                 click has most likely run; do not press again",
                dialog.title, dialog.hwnd, dialog.owner_title,
            ))
            .delivery(Delivery::Unknown),
    )
}

/// `Invoke` `pattern`, returning early with [`modal_error`] when the call
/// opens a modal dialog in `pid` and does not return.
pub(super) fn invoke_watching_for_modal(
    pattern: IUIAutomationInvokePattern,
    pid: Option<u32>,
    subject: &str,
) -> Result<()> {
    let Some(pid) = pid else {
        // No process to watch: the call is made as before.
        return invoke_result(unsafe { pattern.Invoke() });
    };
    let before: HashSet<isize> = top_level_windows_of(pid)?
        .into_iter()
        .map(|h| h.0 as isize)
        .collect();
    let deadline = Deadline::current();
    let start = Instant::now();
    let (tx, rx) = sync_channel(1);
    let pattern = ComSend::new(pattern);
    std::thread::Builder::new()
        .name("xa11y-uia-invoke".to_string())
        .spawn(move || {
            let pattern = pattern;
            let result = ensure_com_initialized().and_then(|()| unsafe { pattern.get().Invoke() });
            // The receiver is gone once the press has returned early; the
            // result then has no one to report to.
            let _ = tx.send(result);
        })
        .map_err(|e| Error::platform(-1, format!("starting the UIA Invoke worker failed: {e}")))?;
    loop {
        match rx.recv_timeout(POLL) {
            Ok(result) => return invoke_result(result),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::platform(
                    -1,
                    "the UIA Invoke worker stopped without a result; the Invoke may have run",
                ))
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = window_facts(pid)?;
        if let Some(dialog) = new_modal_dialog(&before, &now) {
            return Err(modal_error(subject, dialog, start.elapsed()));
        }
        if let Some(d) = deadline.as_ref().filter(|d| d.is_expired()) {
            return Err(d.expired(Some(format!("UIA Invoke on {subject}"))));
        }
        if start.elapsed() > WORKER_BOUND {
            return Err(Error::timeout(start.elapsed()).diagnose(
                Diagnosis::new()
                    .condition(format!("UIA Invoke on {subject} to return"))
                    .pending(format!("UIA Invoke on {subject}"))
                    .last_observed(
                        "UIA did not end the call at its own transaction timeout; \
                         the Invoke may have run",
                    )
                    .delivery(Delivery::Unknown),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(hwnd: isize, owner: Option<isize>, owner_enabled: bool) -> WindowFacts {
        WindowFacts {
            hwnd,
            visible: true,
            owner,
            owner_enabled,
            title: format!("w{hwnd}"),
            owner_title: owner.map(|o| format!("w{o}")).unwrap_or_default(),
        }
    }

    #[test]
    fn a_new_window_over_a_disabled_owner_is_the_modal_dialog() {
        let before = HashSet::from([1]);
        let now = [window(1, None, true), window(2, Some(1), false)];
        assert_eq!(new_modal_dialog(&before, &now).map(|w| w.hwnd), Some(2));
    }

    #[test]
    fn a_dialog_open_before_the_press_is_not_reported() {
        // Pressing a control inside an open modal dialog: its owner is
        // disabled, but the press did not open it.
        let before = HashSet::from([1, 2]);
        let now = [window(1, None, true), window(2, Some(1), false)];
        assert_eq!(new_modal_dialog(&before, &now), None);
    }

    #[test]
    fn an_owned_window_over_an_enabled_owner_is_not_modal() {
        let before = HashSet::from([1]);
        let now = [window(1, None, true), window(3, Some(1), true)];
        assert_eq!(new_modal_dialog(&before, &now), None);
    }

    #[test]
    fn a_hidden_or_unowned_new_window_is_not_modal() {
        let before = HashSet::from([1]);
        let mut hidden = window(4, Some(1), false);
        hidden.visible = false;
        let now = [window(1, None, false), hidden, window(5, None, true)];
        assert_eq!(new_modal_dialog(&before, &now), None);
    }

    #[test]
    fn the_modal_error_names_the_dialog_and_is_not_safe_to_retry() {
        let err = modal_error(
            "button \"Show Message\"",
            &WindowFacts {
                hwnd: 0x401d2,
                visible: true,
                owner: Some(0x1),
                owner_enabled: false,
                title: "xa11y Modal".to_string(),
                owner_title: "xa11y-winforms-test-app".to_string(),
            },
            Duration::from_millis(120),
        );
        assert!(matches!(err, Error::Timeout { .. }), "{err:?}");
        assert_eq!(err.delivery(), Delivery::Unknown);
        let text = err.to_string();
        assert!(text.contains("\"xa11y Modal\""), "{text}");
        assert!(text.contains("0x401d2"), "{text}");
        assert!(text.contains("do not press again"), "{text}");
    }
}
