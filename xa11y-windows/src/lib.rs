//! Windows accessibility backend using UI Automation (UIA).
//!
//! This backend implements the `Provider` trait using the Windows UI Automation API.
//! No special permissions are required for local UIA queries.
//!
//! # Delivery disposition of action failures
//!
//! Every error answers [`xa11y_core::Error::delivery`]. A missing pattern
//! (`E_NOINTERFACE`, `UIA_E_INVALIDOPERATION` or an empty error on acquisition)
//! is `ActionNotSupported`, a read-only `ValuePattern.SetValue` is
//! `TextValueNotSupported`, and a stale handle is `ElementStale`, all
//! `NotDelivered`. Every other HRESULT from the call that performs the action,
//! including `UIA_E_TIMEOUT`, is `Platform` and so `Unknown`. A `press` whose
//! `Invoke` opened a modal dialog and has not returned is a `Timeout` with
//! delivery `Unknown` that names the dialog (see `uia::invoke`). A failure after
//! `type_text`'s `ValuePattern.SetValue` succeeded (a COM call placing the
//! caret after the inserted text) is also `Platform`, whatever caused it,
//! because the text is already in the control. A control that stored a
//! normalised form of the written value (dropped newlines, truncation, a
//! mask) is not a failure: `type_text` answers `Ok` and leaves the caret
//! where the control put it. The full table
//! is in the "Delivery disposition" section of the platform details
//! reference.

mod splice;

// The kind → UIA registration table. Pure, so its tests run off Windows.
#[cfg(any(target_os = "windows", test))]
mod event_plan;

#[cfg(target_os = "windows")]
mod coords;
#[cfg(target_os = "windows")]
mod dpi;
#[cfg(target_os = "windows")]
mod input;
#[cfg(target_os = "windows")]
mod uia;
#[cfg(target_os = "windows")]
mod uipi;
#[cfg(target_os = "windows")]
mod uwp;

mod screenshot;

#[cfg(target_os = "windows")]
pub use input::WindowsInputProvider;
#[cfg(target_os = "windows")]
pub use uia::WindowsProvider;

/// How many times an xa11y call on this thread switched it to Per-Monitor V2
/// DPI awareness. Test support for the system-aware host test; not API.
#[doc(hidden)]
#[cfg(target_os = "windows")]
pub fn __dpi_scope_switches() -> u64 {
    dpi::scope_switches()
}

pub use screenshot::WindowsScreenshot;

#[cfg(not(target_os = "windows"))]
mod stub;

#[cfg(not(target_os = "windows"))]
pub use stub::{WindowsInputProvider, WindowsProvider};

#[cfg(target_os = "windows")]
mod ia2;
#[cfg(target_os = "windows")]
pub use ia2::Ia2Provider;

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use xa11y_core::*;

    #[test]
    fn create_provider() {
        let result = WindowsProvider::new();
        #[cfg(target_os = "windows")]
        // No E_FAIL skip: the first-touch race it hid is serialized now
        // (issue #500), so any failure is a regression.
        if let Err(e) = &result {
            panic!("WindowsProvider::new failed: {e}");
        }
        #[cfg(not(target_os = "windows"))]
        assert!(result.is_err());
    }
}
