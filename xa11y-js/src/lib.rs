//! xa11y Node.js bindings (napi-rs).
//!
//! All provider-touching methods are exposed as async functions that run the
//! blocking a11y work on napi's tokio worker pool, so they never block the
//! Node event loop.

#![deny(clippy::all)]

use std::sync::Arc;

#[macro_use]
extern crate napi_derive;

mod app;
mod capabilities;
mod capture;
mod element;
mod errors;
mod input;
mod locator;
mod mock;
mod screenshot;
mod shell;
mod subscription;
mod text;
mod types;

pub(crate) use errors::map_err;

/// Display-free input test fixture, shared with the Python binding tests.
#[napi(js_name = "_makeTestInput")]
pub fn make_test_input(delay_ms: Option<u32>) -> input::InputSim {
    input::test_input(delay_ms.unwrap_or(0))
}

fn provider() -> napi::Result<Arc<dyn xa11y::Provider>> {
    xa11y::provider().map_err(map_err)
}

/// Validate a JS-supplied desktop window coordinate.
///
/// The napi `i32` conversion applies JavaScript `ToInt32` *before* Rust sees
/// the value — `NaN`, fractions, and out-of-range numbers wrap or truncate
/// silently (`2147483648` becomes `-2147483648`), which would move a window
/// somewhere it was never asked to go. The binding therefore takes the raw
/// `f64` and checks finiteness, integrality, and the `i32` range itself,
/// before any task or OS call is built (AGENTS.md: parse before the first
/// OS call).
pub(crate) fn checked_window_coord(value: f64, what: &str) -> napi::Result<i32> {
    if value.is_finite()
        && value.fract() == 0.0
        && value >= f64::from(i32::MIN)
        && value <= f64::from(i32::MAX)
    {
        Ok(value as i32)
    } else {
        Err(crate::errors::map_err(xa11y::Error::invalid_action_data(
            format!("{what} must be a finite whole number in the i32 range, got {value}"),
        )))
    }
}

/// Validate a JS-supplied desktop window dimension.
///
/// Same coercion hazard as [`checked_window_coord`] on the `u32` side:
/// `resizeTo(-1, 100)` would become a width of `4294967295` and pass the
/// core nonzero validation. Reject non-finite, fractional, non-positive, or
/// oversized values from the uncoerced number.
pub(crate) fn checked_window_dimension(value: f64, what: &str) -> napi::Result<u32> {
    if value.is_finite() && value.fract() == 0.0 && value >= 1.0 && value <= f64::from(u32::MAX) {
        Ok(value as u32)
    } else {
        Err(crate::errors::map_err(xa11y::Error::invalid_action_data(format!(
                "{what} must be a positive whole number in the u32 range (1-4294967295), got {value}"
            ))))
    }
}

/// Set the process-wide default timeout: `setDefaultTimeout({ timeout: ms })`.
///
/// Becomes the default for every auto-waiting action method, `wait*` call,
/// and app lookup (`App.byName` / `App.byPid`) that doesn't pass an explicit
/// timeout. An explicit per-call timeout always wins. Takes precedence over
/// the `XA11Y_DEFAULT_TIMEOUT` environment variable (seconds, read once on
/// first use, shared with the other language bindings).
///
/// Pass `{ timeout: 0 }` for "single attempt, no polling" semantics. Throws
/// `InvalidActionDataError` for a bare number (this used to take seconds), a
/// missing `timeout`, or one that is not a non-negative whole number of
/// milliseconds.
#[napi(
    js_name = "setDefaultTimeout",
    ts_args_type = "options: DefaultTimeout"
)]
pub fn set_default_timeout(options: napi::Either<f64, types::TimeoutOptions>) -> napi::Result<()> {
    let timeout = types::parse_timeout_options(Some(options), "setDefaultTimeout")
        .map_err(map_err)?
        .ok_or_else(|| {
            map_err(xa11y::Error::invalid_action_data(
                "setDefaultTimeout: { timeout: ms } is required",
            ))
        })?;
    xa11y::set_default_timeout(timeout);
    Ok(())
}

/// Get the effective process-wide default timeout as `{ timeout: ms }`, the
/// shape `setDefaultTimeout` takes.
///
/// Resolution order: the [`set_default_timeout`] value, else the
/// `XA11Y_DEFAULT_TIMEOUT` environment variable, else the built-in 5000 ms.
/// A sub-millisecond remainder (only reachable through the environment
/// variable) is truncated.
#[napi(js_name = "getDefaultTimeout")]
pub fn get_default_timeout() -> napi::Result<types::DefaultTimeout> {
    let timeout = xa11y::default_timeout().map_err(map_err)?;
    // u128 -> f64: exact for any timeout below 2^53 ms (~285,000 years).
    Ok(types::DefaultTimeout {
        timeout: timeout.as_millis() as f64,
    })
}

/// Allow or stop reads of protected content (password fields), process-wide.
///
/// `true` removes the objection made by an earlier `false`; it does not
/// override `XA11Y_PROTECTED_CONTENT_READS=0`.
#[napi(js_name = "setProtectedContentReads")]
pub fn set_protected_content_reads(enabled: bool) {
    xa11y::set_protected_content_reads(enabled);
}

/// Whether xa11y may read protected content: `true` unless
/// `setProtectedContentReads(false)` or `XA11Y_PROTECTED_CONTENT_READS=0`
/// turns the reads off.
#[napi(js_name = "getProtectedContentReads")]
pub fn get_protected_content_reads() -> napi::Result<bool> {
    xa11y::protected_content_reads().map_err(map_err)
}

/// CLI entry point called from the `xa11y` bin script.
///
/// Runs the Rust CLI implementation with the given args (excluding the
/// program name) and returns the process exit code: `0` success, `1`
/// operation failed, `2` usage error. The error message is written to stderr
/// by the shared entry point, so the Node, Python, and Rust launchers render
/// failures identically.
///
/// Returns a code rather than throwing because a thrown napi `Error` cannot
/// carry one: the shim would have to re-encode the code in the message, the
/// way the `XA11Y_*` error tags already do, and every caller would have to
/// decode it.
///
/// This is intentionally synchronous. It backs a process whose only job is to
/// run one command — for `xa11y mcp` that means owning stdin and stdout for
/// the life of the process — so there is no event loop left to starve.
#[napi(js_name = "cliMain")]
pub fn cli_main(args: Vec<String>) -> i32 {
    xa11y::cli::run_main(&args)
}

/// Create a top-level [`Locator`](locator::Locator) that searches from the
/// system accessibility root (across all applications).
#[napi(js_name = "locator")]
pub fn make_locator(selector: String) -> napi::Result<locator::Locator> {
    let provider = provider()?;
    Ok(locator::Locator::from_inner(xa11y::Locator::new(
        provider, None, &selector,
    )))
}
