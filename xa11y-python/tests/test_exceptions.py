"""Tests for exception hierarchy and error mapping."""

import contextlib

import pytest
import xa11y
from xa11y import _native

# Every documented public exception class. Kept in one place so the regression
# tests for #189 (`__module__` / `__name__` / public-vs-`_native` identity)
# stay in sync if the public surface grows.
_PUBLIC_EXCEPTIONS = [
    "XA11yError",
    "PermissionDeniedError",
    "AccessibilityNotEnabledError",
    "SelectorNotMatchedError",
    "ActionNotSupportedError",
    "UnsupportedError",
    "InvalidConfigError",
    "NoElementBoundsError",
    "TimeoutError",
    "InvalidSelectorError",
    "InvalidActionDataError",
    "PlatformError",
]

# ── Hierarchy ────────────────────────────────────────────────────────────────


def test_base_exception():
    assert issubclass(xa11y.XA11yError, Exception)


def test_permission_denied_inherits():
    assert issubclass(xa11y.PermissionDeniedError, xa11y.XA11yError)


def test_accessibility_not_enabled_inherits():
    assert issubclass(xa11y.AccessibilityNotEnabledError, xa11y.XA11yError)


def test_selector_not_matched_inherits():
    assert issubclass(xa11y.SelectorNotMatchedError, xa11y.XA11yError)


def test_action_not_supported_inherits():
    assert issubclass(xa11y.ActionNotSupportedError, xa11y.XA11yError)


def test_timeout_inherits():
    assert issubclass(xa11y.TimeoutError, xa11y.XA11yError)


def test_invalid_selector_inherits():
    assert issubclass(xa11y.InvalidSelectorError, xa11y.XA11yError)


def test_platform_error_inherits():
    assert issubclass(xa11y.PlatformError, xa11y.XA11yError)


# ── Catching with base class ────────────────────────────────────────────────


def test_catch_with_base_class(test_app):
    with contextlib.suppress(xa11y.XA11yError):
        test_app.descendant("[[[bad").elements()


def test_catch_with_specific_class(test_app):
    with contextlib.suppress(xa11y.InvalidSelectorError):
        test_app.descendant("[[[bad").elements()


# ── Error messages ───────────────────────────────────────────────────────────


def test_selector_not_matched_message(test_app):
    loc = test_app.descendant("menu_item")
    # element() raises SelectorNotMatchedError immediately (no auto-wait)
    try:
        loc.element()
    except xa11y.SelectorNotMatchedError as e:
        assert "menu_item" in str(e)


def test_invalid_selector_message(test_app):
    try:
        test_app.descendant("[[[bad").elements()
    except xa11y.InvalidSelectorError as e:
        assert "bad" in str(e) or "Invalid" in str(e)


# ── Public surface (issue #189) ──────────────────────────────────────────────
#
# These tests guard against a regression where exception classes leaked their
# private `_native` module path or an internal Rust-only class name into
# tracebacks, e.g. `_native.XA11yTimeoutError: …` for what is documented as
# `xa11y.TimeoutError`. The mismatch silently broke `try/except` blocks that
# followed the documented API and was invisible at code-review time.


@pytest.mark.parametrize("cls_name", _PUBLIC_EXCEPTIONS)
def test_exception_public_module(cls_name):
    """`__module__` is the public package, not `_native`.

    Tracebacks render as `xa11y.TimeoutError: …` rather than
    `_native.XA11yTimeoutError: …` — the latter advertises a private path and
    breaks the documented public API contract.
    """
    cls = getattr(xa11y, cls_name)
    assert cls.__module__ == "xa11y", (
        f"{cls_name}.__module__ is {cls.__module__!r}; "
        f"a `_native` prefix in tracebacks would contradict the documented "
        f"`xa11y.{cls_name}` public surface (issue #189)."
    )


@pytest.mark.parametrize("cls_name", _PUBLIC_EXCEPTIONS)
def test_exception_public_qualname(cls_name):
    """`__name__` / `__qualname__` match the documented public name."""
    cls = getattr(xa11y, cls_name)
    assert cls.__name__ == cls_name
    assert cls.__qualname__ == cls_name


@pytest.mark.parametrize("cls_name", _PUBLIC_EXCEPTIONS)
def test_exception_identity_public_eq_native(cls_name):
    """`xa11y.X` and `xa11y._native.X` are the same class object.

    `isinstance` and `except` clauses are class-identity-based, so divergence
    here would silently break documented-API exception handlers.
    """
    public = getattr(xa11y, cls_name)
    native = getattr(_native, cls_name)
    assert public is native


# ── Triggered error paths (issue #189) ───────────────────────────────────────
#
# The bug in #189 was caught while writing an E2E test — `except xa11y.X`
# didn't catch what was actually raised. These tests trigger each error path
# we can produce from the mock provider and assert `isinstance(exc, xa11y.X)`,
# matching the pattern documented in the public guide.


def test_timeout_error_is_caught_as_public_class(test_app):
    """`wait_detached` on something always present raises `xa11y.TimeoutError`.

    Regression for #189: prior to the fix this raised
    `_native.XA11yTimeoutError`, which `except xa11y.TimeoutError:` only
    caught by accident of shared class identity — and the traceback
    advertised a private path users shouldn't depend on.
    """
    with pytest.raises(xa11y.TimeoutError) as exc_info:
        test_app.descendant("button").wait_detached(timeout=0.05)
    exc = exc_info.value
    assert isinstance(exc, xa11y.TimeoutError)
    assert isinstance(exc, xa11y.XA11yError)
    # Traceback path: the class advertises itself as `xa11y.TimeoutError`,
    # not `_native.<anything>`.
    assert type(exc).__module__ == "xa11y"
    assert type(exc).__name__ == "TimeoutError"


def test_selector_not_matched_is_caught_as_public_class(test_app):
    with pytest.raises(xa11y.SelectorNotMatchedError) as exc_info:
        test_app.descendant("nonexistent_role").element()
    assert isinstance(exc_info.value, xa11y.SelectorNotMatchedError)
    assert type(exc_info.value).__module__ == "xa11y"


def test_invalid_selector_is_caught_as_public_class(test_app):
    with pytest.raises(xa11y.InvalidSelectorError) as exc_info:
        test_app.descendant("[[[bad").elements()
    assert isinstance(exc_info.value, xa11y.InvalidSelectorError)
    assert type(exc_info.value).__module__ == "xa11y"


def test_invalid_action_data_is_caught_as_public_class(test_app):
    """`Locator.nth(0)` is rejected at the binding boundary — was a panic
    before, is `InvalidActionDataError` now (see `lib.rs::Locator::nth`)."""
    with pytest.raises(xa11y.InvalidActionDataError) as exc_info:
        test_app.nth(0)
    assert isinstance(exc_info.value, xa11y.InvalidActionDataError)
    assert type(exc_info.value).__module__ == "xa11y"


def test_platform_error_is_caught_as_public_class(test_app):
    """The mock provider intentionally returns `Error::Platform` from
    `subscribe()`, which exercises the `PlatformError` mapping path."""
    with pytest.raises(xa11y.PlatformError) as exc_info:
        test_app.element().subscribe()
    assert isinstance(exc_info.value, xa11y.PlatformError)
    assert type(exc_info.value).__module__ == "xa11y"


def test_no_internal_timeout_alias_leaks():
    """The renamed-away Rust struct `XA11yTimeoutError` must not be a public
    attribute on either the package or the private `_native` submodule —
    callers should only reach the class via `xa11y.TimeoutError`."""
    assert not hasattr(xa11y, "XA11yTimeoutError")
    assert not hasattr(_native, "XA11yTimeoutError")


# ── Structured diagnosis (tenet 6) ───────────────────────────────────────────
#
# Timeouts and selector misses carry structured fields — `condition`,
# `selector`, `last_observed`, `candidates`, `scope` (plus `elapsed` on
# timeouts) — so a test harness never needs to wrap a call in try/except just
# to print the tree. The same content is rendered into the message.


def test_timeout_diagnosis_attributes_never_matched(test_app):
    with pytest.raises(xa11y.TimeoutError) as exc_info:
        test_app.descendant('button[name="Nope"]').wait_visible(timeout=0.3)
    e = exc_info.value
    assert e.condition == "visible"
    assert e.selector == 'application button[name="Nope"]'
    assert e.last_observed == "selector never matched"
    # Near-miss candidates: same-role elements from the mock tree.
    assert 'button "Back"' in e.candidates
    assert 'button "Forward"' in e.candidates
    # Rootless locator: scope lists the running applications.
    assert "TestApp" in e.scope
    assert isinstance(e.elapsed, float) and e.elapsed >= 0.3


def test_timeout_diagnosis_attributes_matched_wrong_state(test_app):
    # static_text "Status" exists but is invisible in the mock tree.
    with pytest.raises(xa11y.TimeoutError) as exc_info:
        test_app.descendant('static_text[name="Status"]').wait_visible(timeout=0.3)
    e = exc_info.value
    assert 'static_text "Status"' in e.last_observed
    assert "visible=false" in e.last_observed
    # And why it is hidden, as an attribute and in the message (#590).
    assert e.hidden_reason == "not_showing"
    assert "hidden because: not_showing" in str(e)
    # A matched element needs no candidate/scope sweep.
    assert e.candidates == []
    assert e.scope is None


def test_timeout_message_renders_diagnosis(test_app):
    """The message alone must be enough to understand the failure — no
    `print(app.dump())` wrapper required."""
    with pytest.raises(xa11y.TimeoutError) as exc_info:
        test_app.descendant('button[name="Nope"]').wait_visible(timeout=0.3)
    msg = str(exc_info.value)
    assert "waiting for: visible" in msg
    assert 'button[name="Nope"]' in msg
    assert "selector never matched" in msg
    assert 'button "Back"' in msg


def test_selector_not_matched_diagnosis_attributes(test_app):
    with pytest.raises(xa11y.SelectorNotMatchedError) as exc_info:
        test_app.descendant('button[name="Nope"]').element()
    e = exc_info.value
    assert e.selector == 'application button[name="Nope"]'
    assert 'button "Back"' in e.candidates
    assert "TestApp" in e.scope
    assert e.elapsed is None


def test_diagnosis_attributes_always_present(test_app):
    """Attributes exist (as None / []) even on paths that produce no
    diagnosis content, so consumers never need hasattr guards."""
    with pytest.raises(xa11y.TimeoutError) as exc_info:
        test_app.descendant("button").wait_detached(timeout=0.05)
    e = exc_info.value
    for attr in (
        "condition",
        "selector",
        "last_observed",
        "hidden_reason",
        "auto_scroll",
        "pending",
        "candidates",
        "scope",
        "elapsed",
    ):
        assert hasattr(e, attr), f"missing diagnosis attribute {attr!r}"


# ── Delivery disposition ─────────────────────────────────────────────────────
#
# Every error xa11y raises says whether the failed action may already have
# taken effect, so a caller can tell a safe retry from a double-submit.


def test_selector_miss_is_not_delivered(test_app):
    with pytest.raises(xa11y.SelectorNotMatchedError) as exc_info:
        test_app.descendant('button[name="Nope"]').element()
    assert exc_info.value.delivery == "not_delivered"


def test_wait_timeout_is_not_delivered(test_app):
    with pytest.raises(xa11y.TimeoutError) as exc_info:
        test_app.descendant("button").wait_detached(timeout=0.05)
    assert exc_info.value.delivery == "not_delivered"


def test_invalid_selector_is_not_delivered(test_app):
    with pytest.raises(xa11y.InvalidSelectorError) as exc_info:
        test_app.descendant("[[[bad").elements()
    assert exc_info.value.delivery == "not_delivered"


def test_platform_error_is_unknown(test_app):
    with pytest.raises(xa11y.PlatformError) as exc_info:
        test_app.element().subscribe()
    assert exc_info.value.delivery == "unknown"


# ── Error codes ──────────────────────────────────────────────────────────────
#
# Every error carries the core variant as `code`, spelled as JS's
# `XA11yError.code`, because several variants share one Python class.


def test_codes_name_the_core_variant(test_app):
    with pytest.raises(xa11y.SelectorNotMatchedError) as miss:
        test_app.descendant('button[name="Nope"]').element()
    assert miss.value.code == "XA11Y_SELECTOR_NOT_MATCHED"
    with pytest.raises(xa11y.TimeoutError) as timeout:
        test_app.descendant("button").wait_detached(timeout=0.05)
    assert timeout.value.code == "XA11Y_TIMEOUT"
    with pytest.raises(xa11y.InvalidSelectorError) as bad:
        test_app.descendant("[[[bad").elements()
    assert bad.value.code == "XA11Y_INVALID_SELECTOR"
    with pytest.raises(xa11y.PlatformError) as platform:
        test_app.element().subscribe()
    assert platform.value.code == "XA11Y_PLATFORM"


def test_unsupported_is_its_own_class_and_still_an_action_not_supported():
    """The class and `code` both tell the two apart; the parent catches both."""
    with pytest.raises(xa11y.ActionNotSupportedError) as not_offered:
        _native._make_test_table_locator('list[name="Results"]').element().column_headers()
    assert not_offered.value.code == "XA11Y_ACTION_NOT_SUPPORTED"
    assert type(not_offered.value) is xa11y.ActionNotSupportedError
    with pytest.raises(xa11y.ActionNotSupportedError) as unsupported:
        xa11y.capabilities("linux", backend="ia2")
    assert unsupported.value.code == "XA11Y_UNSUPPORTED"
    assert type(unsupported.value) is xa11y.UnsupportedError


@pytest.mark.parametrize("name", ["InvalidConfigError", "NoElementBoundsError"])
def test_value_errors_are_xa11y_errors_too(name):
    exc = getattr(xa11y, name)
    assert issubclass(exc, xa11y.XA11yError)
    assert issubclass(exc, ValueError)


def test_an_element_without_bounds_raises_an_xa11y_error():
    boundless = next(
        e for e in _native._make_test_locator().descendant("*").elements() if e.bounds is None
    )
    with pytest.raises(xa11y.XA11yError) as caught:
        xa11y.screenshot(element=boundless)
    assert type(caught.value) is xa11y.NoElementBoundsError
    assert isinstance(caught.value, ValueError)
    assert caught.value.code == "XA11Y_NO_ELEMENT_BOUNDS"
    assert caught.value.delivery == "not_delivered"


def test_codes_match_the_js_binding():
    """The Python tags are the JS binding's `codes`, character for character."""
    import pathlib
    import re

    errors_rs = pathlib.Path(__file__).resolve().parents[2] / "xa11y-js" / "src" / "errors.rs"
    if not errors_rs.exists():
        pytest.skip("not run from a source checkout")
    js = set(re.findall(r'"(XA11Y_[A-Z_]+)"', errors_rs.read_text()))
    lib_rs = pathlib.Path(__file__).resolve().parents[1] / "src" / "lib.rs"
    py = set(re.findall(r'=> "(XA11Y_[A-Z_]+)"', lib_rs.read_text()))
    assert py == js, (sorted(py - js), sorted(js - py))
