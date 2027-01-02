//! Process-wide configuration.
//!
//! Holds the global **default timeout** used wherever an operation waits but
//! the caller did not pass an explicit timeout: `Locator` auto-wait before
//! action methods, and the language bindings' `wait_*` / app-lookup defaults.
//!
//! Resolution order (first match wins):
//! 1. An explicit per-call timeout (`Locator::with_timeout`, a `timeout=`
//!    argument in the bindings).
//! 2. The programmatic global set via [`set_default_timeout`].
//! 3. The `XA11Y_DEFAULT_TIMEOUT` environment variable (seconds, e.g. `30`
//!    or `2.5`), read and parsed once on first use.
//! 4. The built-in default of 5 seconds.
//!
//! An invalid `XA11Y_DEFAULT_TIMEOUT` value is an error
//! ([`Error::InvalidConfig`]), not a silent fall-through to the built-in
//! default — see the "no silent fallbacks" design tenet.
//!
//! Also holds the **protected content reads** switch: whether xa11y may read
//! the contents of a password field. It is on by default. Either
//! [`set_protected_content_reads`]`(false)` or `XA11Y_PROTECTED_CONTENT_READS=0`
//! turns it off, and it is on again only while neither does. Unlike the
//! timeout, code does not outrank the environment: a person who set the
//! variable must be able to rely on it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::error::{Error, Result};

/// Environment variable holding the default timeout in seconds.
///
/// Read once, on the first call to [`default_timeout`] — later changes to the
/// process environment have no effect.
pub const DEFAULT_TIMEOUT_ENV_VAR: &str = "XA11Y_DEFAULT_TIMEOUT";

/// Built-in default used when neither [`set_default_timeout`] nor
/// [`DEFAULT_TIMEOUT_ENV_VAR`] provides a value.
const BUILTIN_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Programmatic override set by [`set_default_timeout`]. Takes precedence
/// over the environment variable.
static PROGRAMMATIC_DEFAULT: Mutex<Option<Duration>> = Mutex::new(None);

/// Memoized result of reading [`DEFAULT_TIMEOUT_ENV_VAR`]:
/// `Ok(None)` = unset, `Ok(Some(_))` = parsed value, `Err(_)` = present but
/// invalid (the message is replayed on every `default_timeout()` call).
static ENV_DEFAULT: OnceLock<std::result::Result<Option<Duration>, String>> = OnceLock::new();

/// Parse a timeout value in seconds (`"30"`, `"2.5"`, `"0"`).
fn parse_timeout_secs(raw: &str) -> std::result::Result<Duration, String> {
    let secs: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("expected a number of seconds, got {raw:?}"))?;
    if !secs.is_finite() || secs < 0.0 {
        return Err(format!(
            "expected a finite, non-negative number of seconds, got {raw:?}"
        ));
    }
    Ok(Duration::from_secs_f64(secs))
}

fn env_default() -> std::result::Result<Option<Duration>, String> {
    ENV_DEFAULT
        .get_or_init(|| match std::env::var(DEFAULT_TIMEOUT_ENV_VAR) {
            Ok(raw) => parse_timeout_secs(&raw)
                .map(Some)
                .map_err(|msg| format!("{DEFAULT_TIMEOUT_ENV_VAR}: {msg}")),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!(
                "{DEFAULT_TIMEOUT_ENV_VAR}: value is not valid Unicode"
            )),
        })
        .clone()
}

/// Set the process-wide default timeout.
///
/// Becomes the timeout for every auto-wait and `wait_*` operation that does
/// not pass an explicit timeout. Takes effect for *all* subsequent
/// operations, including on `Locator`s created before this call (the default
/// is resolved at use time, not construction time). Takes precedence over
/// [`DEFAULT_TIMEOUT_ENV_VAR`].
///
/// `Duration::ZERO` keeps the "single attempt, no polling" semantics.
pub fn set_default_timeout(timeout: Duration) {
    *PROGRAMMATIC_DEFAULT
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(timeout);
}

/// Get the effective process-wide default timeout.
///
/// See the [module docs](self) for the resolution order.
///
/// # Errors
///
/// Returns [`Error::InvalidConfig`] if [`DEFAULT_TIMEOUT_ENV_VAR`] is set to
/// a value that is not a finite, non-negative number of seconds (and no
/// programmatic default has been set to take precedence over it).
pub fn default_timeout() -> Result<Duration> {
    if let Some(t) = *PROGRAMMATIC_DEFAULT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
    {
        return Ok(t);
    }
    match env_default() {
        Ok(Some(t)) => Ok(t),
        Ok(None) => Ok(BUILTIN_DEFAULT_TIMEOUT),
        Err(message) => Err(Error::InvalidConfig { message }),
    }
}

/// Environment variable that turns protected content reads off: `0` / `false`
/// for off, `1` / `true` for no objection. Read once, on first use.
pub const PROTECTED_CONTENT_READS_ENV_VAR: &str = "XA11Y_PROTECTED_CONTENT_READS";

/// Whether [`set_protected_content_reads`] currently turns the reads off.
static READS_OFF_IN_CODE: AtomicBool = AtomicBool::new(false);

/// Memoized [`PROTECTED_CONTENT_READS_ENV_VAR`]: whether it allows the reads,
/// or why it is invalid.
static ENV_ALLOWS_READS: OnceLock<std::result::Result<bool, String>> = OnceLock::new();

fn parse_switch(raw: &str) -> std::result::Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(format!("expected 0, 1, true or false, got {raw:?}")),
    }
}

fn env_allows_reads() -> &'static std::result::Result<bool, String> {
    ENV_ALLOWS_READS.get_or_init(|| {
        let why = |msg: String| format!("{PROTECTED_CONTENT_READS_ENV_VAR}: {msg}");
        match std::env::var(PROTECTED_CONTENT_READS_ENV_VAR) {
            Ok(raw) => parse_switch(&raw).map_err(why),
            Err(std::env::VarError::NotPresent) => Ok(true),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(why("value is not valid Unicode".to_string()))
            }
        }
    })
}

/// Allow or stop reads of protected content, process-wide.
///
/// Protected content currently means the contents of password fields. While
/// reads are off, xa11y does not ask the platform for a password field's
/// value or text: `value` is `None`, [`StateSet::content_withheld`] is `true`,
/// and [`Element::text`](crate::Element::text) fails. A field that xa11y
/// cannot tell apart from a password field is withheld too. Writing
/// (`set_value`) still works.
///
/// `true` removes the objection made by an earlier `false`. It does not
/// override [`PROTECTED_CONTENT_READS_ENV_VAR`], so read the effective answer
/// from [`protected_content_reads`].
///
/// Set it at startup. Elements read earlier keep what they hold.
///
/// [`StateSet::content_withheld`]: crate::StateSet::content_withheld
pub fn set_protected_content_reads(enabled: bool) {
    READS_OFF_IN_CODE.store(!enabled, Ordering::SeqCst);
}

/// Whether xa11y may read protected content: `true` unless
/// [`set_protected_content_reads`] or [`PROTECTED_CONTENT_READS_ENV_VAR`]
/// turns the reads off.
///
/// # Errors
///
/// [`Error::InvalidConfig`] when the environment variable is set to something
/// other than `0`, `1`, `true` or `false`.
pub fn protected_content_reads() -> Result<bool> {
    match env_allows_reads() {
        Ok(allowed) => Ok(*allowed && !READS_OFF_IN_CODE.load(Ordering::SeqCst)),
        Err(message) => Err(Error::InvalidConfig {
            message: message.clone(),
        }),
    }
}

/// Whether a backend must leave protected content unread. An invalid
/// environment variable counts as yes: creating a provider reports it, and
/// until then the safe reading is the one that leaks nothing.
#[doc(hidden)]
pub fn withhold_protected_content() -> bool {
    !matches!(protected_content_reads(), Ok(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::locator::Locator;
    use crate::mock::build_provider;
    use crate::provider::Provider;

    #[test]
    fn parse_accepts_integers_floats_and_zero() {
        assert_eq!(parse_timeout_secs("30").unwrap(), Duration::from_secs(30));
        assert_eq!(
            parse_timeout_secs("2.5").unwrap(),
            Duration::from_secs_f64(2.5)
        );
        assert_eq!(parse_timeout_secs("0").unwrap(), Duration::ZERO);
        assert_eq!(
            parse_timeout_secs(" 10 ").unwrap(),
            Duration::from_secs(10),
            "surrounding whitespace must be tolerated"
        );
    }

    /// The switch is process-wide, so what it does is tested in a process of its
    /// own: `xa11y/tests/protected_content.rs`.
    #[test]
    fn the_switch_parses_strictly() {
        for (raw, allowed) in [
            ("1", true),
            ("TRUE", true),
            (" 0 ", false),
            ("false", false),
        ] {
            assert_eq!(parse_switch(raw), Ok(allowed), "{raw:?}");
        }
        for bad in ["", "no", "off", "2"] {
            let err = parse_switch(bad).expect_err(bad);
            assert!(err.contains("0, 1, true or false"), "{err}");
        }
    }

    #[test]
    fn parse_rejects_non_numeric_negative_and_non_finite() {
        for bad in ["abc", "", "-1", "inf", "NaN", "5s", "1,5"] {
            let err = parse_timeout_secs(bad)
                .expect_err(&format!("{bad:?} must be rejected as a timeout"));
            assert!(
                err.contains("seconds"),
                "error must explain the expected unit: {err}"
            );
        }
    }

    /// All assertions about the *global* default live in this single test so
    /// they run sequentially — `set_default_timeout` mutates process-wide
    /// state and parallel test threads would otherwise race on it.
    #[test]
    fn global_default_precedence_and_locator_integration() {
        // Built-in default applies when nothing is configured. Skip the
        // assertion if the developer's environment sets the env var — that's
        // the documented behavior, not a failure.
        if std::env::var_os(DEFAULT_TIMEOUT_ENV_VAR).is_none() {
            assert_eq!(default_timeout().unwrap(), BUILTIN_DEFAULT_TIMEOUT);
        }

        // A locator created *before* set_default_timeout must still honor
        // it: the default is resolved at use time.
        let provider: Arc<dyn Provider> = build_provider();
        let missing = Locator::new(provider.clone(), None, r#"button[name="DoesNotExist"]"#);

        set_default_timeout(Duration::from_millis(150));
        assert_eq!(default_timeout().unwrap(), Duration::from_millis(150));

        let start = std::time::Instant::now();
        let err = missing
            .press()
            .expect_err("press on a never-matching selector must time out");
        assert!(matches!(err, Error::Timeout { .. }), "got {err:?}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "auto-wait must use the 150ms global default, not the 5s built-in; took {:?}",
            start.elapsed()
        );

        // An explicit with_timeout wins over the global default.
        set_default_timeout(Duration::from_secs(30));
        let start = std::time::Instant::now();
        let err = missing
            .clone()
            .with_timeout(Duration::from_millis(150))
            .press()
            .expect_err("press on a never-matching selector must time out");
        assert!(matches!(err, Error::Timeout { .. }), "got {err:?}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "explicit with_timeout must beat the 30s global default; took {:?}",
            start.elapsed()
        );

        // Restore the built-in value so other tests in this process see the
        // documented default.
        set_default_timeout(BUILTIN_DEFAULT_TIMEOUT);
    }
}
