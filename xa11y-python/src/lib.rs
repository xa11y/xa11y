use std::sync::Arc;
use std::time::Duration;

use pyo3::exceptions::*;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyList, PyTuple, PyType};

mod capabilities;
mod capture;
mod rich;
mod semantics;

// ── Singleton provider ─────────────────────────────────────────────────────

fn get_provider() -> PyResult<Arc<dyn xa11y::Provider>> {
    // `to_py_err`, not a flattened `PlatformError`. Provider construction is
    // where macOS reports a missing Accessibility or Screen Recording grant,
    // and the documented Python surface is `PermissionDeniedError` for that
    // (see the error reference and `how-it-works`). Stringifying here turned
    // every construction failure into `Platform(-1)` — a second, inconsistent
    // mapping next to the `to_py_err` every other binding path uses.
    xa11y::provider().map_err(to_py_err)
}

/// The provider for an optional ``backend=`` argument: the named
/// accessibility source, or the environment default when omitted. Built
/// with the GIL released, since connecting can block.
fn provider_for(py: Python<'_>, backend: Option<&str>) -> PyResult<Arc<dyn xa11y::Provider>> {
    match backend {
        Some(b) => py
            .detach(|| xa11y::provider_for_backend(b))
            .map_err(to_py_err),
        None => get_provider(),
    }
}

// ── Exceptions ──────────────────────────────────────────────────────────────

// Exception class names are kept identical to the public `xa11y` package
// names so tracebacks read `xa11y.TimeoutError: ...` rather than leaking the
// `_native` private module path or an internal Rust-only name. The class's
// `__module__` is patched to `"xa11y"` in `_native()` below. See issue #189.
pyo3::create_exception!(_native, XA11yError, PyException);
pyo3::create_exception!(_native, PermissionDeniedError, XA11yError);
pyo3::create_exception!(_native, AccessibilityNotEnabledError, XA11yError);
pyo3::create_exception!(_native, SelectorNotMatchedError, XA11yError);
pyo3::create_exception!(_native, ElementStaleError, SelectorNotMatchedError);
pyo3::create_exception!(_native, ActionNotSupportedError, XA11yError);
pyo3::create_exception!(_native, UnsupportedError, ActionNotSupportedError);
pyo3::create_exception!(_native, TimeoutError, XA11yError);
pyo3::create_exception!(_native, InvalidSelectorError, XA11yError);
pyo3::create_exception!(_native, InvalidActionDataError, XA11yError);
pyo3::create_exception!(_native, InvalidTextRangeError, InvalidActionDataError);
pyo3::create_exception!(_native, PlatformError, XA11yError);

/// The two exceptions that are both an `XA11yError` and a `ValueError`: a
/// caller can catch every xa11y failure with one class, and code written when
/// these raised a plain `ValueError` still works. `create_exception!` takes
/// one base, so the classes are built here, once per process.
static INVALID_CONFIG_ERROR: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static NO_ELEMENT_BOUNDS_ERROR: PyOnceLock<Py<PyType>> = PyOnceLock::new();

fn value_error_class<'py>(
    py: Python<'py>,
    cell: &'static PyOnceLock<Py<PyType>>,
    name: &str,
) -> PyResult<Bound<'py, PyType>> {
    let class = cell.get_or_try_init(py, || {
        let bases = PyTuple::new(
            py,
            [py.get_type::<XA11yError>(), py.get_type::<PyValueError>()],
        )?;
        let namespace = PyDict::new(py);
        namespace.set_item("__module__", "xa11y")?;
        // `type(name, bases, namespace)`: what a `class` statement calls.
        let class = py.get_type::<PyType>().call1((name, bases, namespace))?;
        Ok::<_, PyErr>(class.cast_into::<PyType>()?.unbind())
    })?;
    Ok(class.bind(py).clone())
}

fn invalid_config_error(py: Python<'_>) -> PyResult<Bound<'_, PyType>> {
    value_error_class(py, &INVALID_CONFIG_ERROR, "InvalidConfigError")
}

fn no_element_bounds_error(py: Python<'_>) -> PyResult<Bound<'_, PyType>> {
    value_error_class(py, &NO_ELEMENT_BOUNDS_ERROR, "NoElementBoundsError")
}

/// An instance of `class`, or the error that kept the class from existing.
fn new_err_of(class: fn(Python<'_>) -> PyResult<Bound<'_, PyType>>, message: String) -> PyErr {
    Python::attach(|py| match class(py) {
        Ok(ty) => PyErr::from_type(ty, message),
        Err(e) => e,
    })
}

/// Add an exception class to `m` and re-anchor its `__module__` to the
/// public `xa11y` package.
///
/// `pyo3::create_exception!(_native, …)` bakes `__module__ = "_native"` into
/// the heap type, which leaks the private submodule path into tracebacks
/// (e.g. `_native.TimeoutError: …`). The documented surface is `xa11y`, so we
/// patch `__module__` before exposing the type. This is purely cosmetic for
/// `isinstance` checks — they're based on class identity, which is unchanged —
/// but it keeps tracebacks honest about the public path. See issue #189.
fn register_exception<E>(m: &Bound<'_, PyModule>, name: &str) -> PyResult<()>
where
    E: pyo3::type_object::PyTypeInfo,
{
    let ty = m.py().get_type::<E>();
    ty.setattr("__module__", "xa11y")?;
    m.add(name, ty)?;
    Ok(())
}

/// Attach the structured diagnosis fields (tenet 6) as attributes on an
/// exception instance, so harnesses can read `e.selector`, `e.condition`,
/// `e.last_observed`, `e.hidden_reason`, `e.auto_scroll`, `e.pending`, `e.candidates`,
/// `e.scope` (and
/// `e.elapsed` on timeouts) instead of parsing the message. Every attribute is always set
/// (`None` / `[]` when absent) so consumers don't need `hasattr` guards.
fn attach_diagnosis_attrs(
    err: PyErr,
    selector: Option<String>,
    elapsed_secs: Option<f64>,
    diagnosis: Option<&xa11y::Diagnosis>,
) -> PyErr {
    Python::attach(|py| {
        let value = err.value(py);
        // Every `let _` below is best-effort by design: the rendered message
        // already carries the same content, and replacing the original
        // exception with an attribute-setting failure would mask the real
        // error.
        let _ = value.setattr("selector", selector);
        let _ = value.setattr("elapsed", elapsed_secs);
        let _ = value.setattr("condition", diagnosis.and_then(|d| d.condition.clone()));
        let _ = value.setattr(
            "last_observed",
            diagnosis.and_then(|d| d.last_observed.clone()),
        );
        let _ = value.setattr(
            "hidden_reason",
            diagnosis.and_then(|d| d.hidden_reason.map(|r| r.to_snake_case())),
        );
        let _ = value.setattr(
            "auto_scroll",
            diagnosis.and_then(|d| d.auto_scroll.map(|o| o.to_snake_case())),
        );
        let _ = value.setattr("pending", diagnosis.and_then(|d| d.pending.clone()));
        let _ = value.setattr(
            "candidates",
            diagnosis.map(|d| d.candidates.clone()).unwrap_or_default(),
        );
        let _ = value.setattr("scope", diagnosis.and_then(|d| d.scope.clone()));
        let geometry = serde_json::json!(diagnosis.and_then(|d| d.pointer_target.as_ref()));
        let _ = json_to_py(py, &geometry)
            .and_then(|geometry| value.setattr("pointer_target", geometry));
    });
    err
}

/// Set `pointer_target` on an `InvalidActionDataError`: the geometry of an
/// off-display pointer target as a plain dict, otherwise `None`. Always set,
/// so a caller never needs `hasattr`.
fn attach_pointer_target(err: PyErr, diagnosis: Option<&xa11y::Diagnosis>) -> PyErr {
    Python::attach(|py| {
        let geometry = serde_json::json!(diagnosis.and_then(|d| d.pointer_target.as_ref()));
        // Best-effort like `attach_diagnosis_attrs`: the message already
        // renders the geometry, and a failed setattr must not replace the
        // real error.
        let _ = json_to_py(py, &geometry)
            .and_then(|geometry| err.value(py).setattr("pointer_target", geometry));
    });
    err
}

/// `err` with the diagnosis it was matched with put back, so its `Display`
/// renders the suffix.
fn with_diagnosis(err: xa11y::Error, diagnosis: Option<Box<xa11y::Diagnosis>>) -> xa11y::Error {
    match diagnosis {
        Some(d) => err.diagnose(*d),
        None => err,
    }
}

/// Convert a core error into the matching Python exception, with the
/// structured `delivery` attribute set on every one of them: whether the
/// failed action may already have taken effect (`"not_delivered"` is safe to
/// retry, `"unknown"` is not).
fn to_py_err(e: xa11y::Error) -> PyErr {
    let delivery = e.delivery();
    let code = error_code(&e);
    let err = map_to_py_err(e);
    Python::attach(|py| {
        // A failed setattr is surfaced, not dropped: a missing `delivery` would
        // read as "unknown" to a caller that checks `hasattr`, and the
        // original error stays reachable as the cause.
        let value = err.value(py);
        match value
            .setattr("delivery", delivery.to_snake_case())
            .and_then(|()| value.setattr("code", code))
        {
            Ok(()) => err,
            Err(set_failed) => {
                set_failed.set_cause(py, Some(err));
                set_failed
            }
        }
    })
}

/// The `code` attribute of every exception [`to_py_err`] raises: the core
/// variant, spelled exactly as the JS binding's `XA11yError.code`
/// (`xa11y-js/src/errors.rs`'s `codes`). Several variants share a Python
/// class (`TextValueNotSupported` and `ActionNotSupported` both raise
/// `ActionNotSupportedError`), and this is what tells them apart.
fn error_code(e: &xa11y::Error) -> &'static str {
    match e {
        xa11y::Error::PermissionDenied { .. } => "XA11Y_PERMISSION_DENIED",
        xa11y::Error::AccessibilityNotEnabled { .. } => "XA11Y_ACCESSIBILITY_NOT_ENABLED",
        xa11y::Error::SelectorNotMatched { .. } => "XA11Y_SELECTOR_NOT_MATCHED",
        xa11y::Error::ElementStale { .. } => "XA11Y_ELEMENT_STALE",
        xa11y::Error::ActionNotSupported { .. } => "XA11Y_ACTION_NOT_SUPPORTED",
        xa11y::Error::TextValueNotSupported { .. } => "XA11Y_TEXT_VALUE_NOT_SUPPORTED",
        xa11y::Error::Timeout { .. } => "XA11Y_TIMEOUT",
        xa11y::Error::InvalidSelector { .. } => "XA11Y_INVALID_SELECTOR",
        xa11y::Error::InvalidActionData { .. } => "XA11Y_INVALID_ACTION_DATA",
        xa11y::Error::InvalidTextRange { .. } => "XA11Y_INVALID_TEXT_RANGE",
        xa11y::Error::InvalidConfig { .. } => "XA11Y_INVALID_CONFIG",
        xa11y::Error::Platform { .. } => "XA11Y_PLATFORM",
        xa11y::Error::NoElementBounds { .. } => "XA11Y_NO_ELEMENT_BOUNDS",
        xa11y::Error::Unsupported { .. } => "XA11Y_UNSUPPORTED",
        // `xa11y::Error` is `#[non_exhaustive]`; the parity check's variant
        // coverage of this file fails before a new variant reaches this arm.
        // The same fallback tag as JS's `codes::UNKNOWN`.
        _ => "XA11Y_UNKNOWN",
    }
}

/// The Python spelling of a stale reason (`ElementStaleError.reason`).
fn stale_reason_name(reason: xa11y::StaleReason) -> &'static str {
    match reason {
        xa11y::StaleReason::Removed => "removed",
        xa11y::StaleReason::ProcessExited => "process_exited",
        xa11y::StaleReason::ProcessRestarted => "process_restarted",
        xa11y::StaleReason::IdentityChanged => "identity_changed",
        xa11y::StaleReason::Evicted => "evicted",
        // `StaleReason` is `#[non_exhaustive]`; the parity check's variant
        // coverage fails the build before a new one reaches this arm.
        other => other.to_snake_case(),
    }
}

fn map_to_py_err(e: xa11y::Error) -> PyErr {
    match e {
        xa11y::Error::PermissionDenied { instructions, .. } => {
            PermissionDeniedError::new_err(instructions)
        }
        xa11y::Error::AccessibilityNotEnabled {
            app, instructions, ..
        } => AccessibilityNotEnabledError::new_err(format!(
            "Accessibility not enabled for {app}: {instructions}"
        )),
        xa11y::Error::SelectorNotMatched {
            selector,
            diagnosis,
            ..
        } => {
            // Reassemble so Display renders the diagnosis suffix into the
            // message; the same fields are exposed as attributes below.
            let err = with_diagnosis(
                xa11y::Error::selector_not_matched(selector.clone()),
                diagnosis,
            );
            let py_err = SelectorNotMatchedError::new_err(err.to_string());
            attach_diagnosis_attrs(py_err, Some(selector), None, err.diagnosis())
        }
        xa11y::Error::ElementStale {
            reason, element, ..
        } => {
            let message = xa11y::Error::stale(reason, element.clone()).to_string();
            // `selector` carries what core says went stale, as it did when
            // `ElementStale { selector }` raised a plain
            // SelectorNotMatchedError (through 0.15): core has never had the
            // locator's selector here, and its field held this same
            // description (`handle:42`, a D-Bus path). A handler written
            // against the parent class keeps reading something, not `None`.
            let py_err = attach_diagnosis_attrs(
                ElementStaleError::new_err(message),
                Some(element.clone()),
                None,
                None,
            );
            // A subclass of SelectorNotMatchedError, so existing handlers keep
            // catching it; `reason` and `element` say why and what.
            Python::attach(|py| {
                let value = py_err.value(py);
                match value
                    .setattr("reason", stale_reason_name(reason))
                    .and_then(|()| value.setattr("element", element))
                {
                    Ok(()) => py_err,
                    Err(set_failed) => {
                        set_failed.set_cause(py, Some(py_err));
                        set_failed
                    }
                }
            })
        }
        xa11y::Error::ActionNotSupported { action, role, .. } => {
            ActionNotSupportedError::new_err(format!("{action} not supported on {role}"))
        }
        xa11y::Error::TextValueNotSupported { .. } => {
            ActionNotSupportedError::new_err("Text value not supported for this element")
        }
        xa11y::Error::Timeout {
            elapsed, diagnosis, ..
        } => {
            let err = with_diagnosis(xa11y::Error::timeout(elapsed), diagnosis);
            let py_err = TimeoutError::new_err(err.to_string());
            let selector = err.diagnosis().and_then(|d| d.selector.clone());
            attach_diagnosis_attrs(
                py_err,
                selector,
                Some(elapsed.as_secs_f64()),
                err.diagnosis(),
            )
        }
        xa11y::Error::InvalidSelector {
            selector, message, ..
        } => InvalidSelectorError::new_err(format!("Invalid selector '{selector}': {message}")),
        xa11y::Error::InvalidTextRange {
            start,
            end,
            length,
            message,
            ..
        } => {
            let err = xa11y::Error::invalid_text_range(start, end, length, message);
            // A subclass of InvalidActionDataError, so it carries that
            // class's `pointer_target` too (always `None` here).
            let py_err =
                attach_pointer_target(InvalidTextRangeError::new_err(err.to_string()), None);
            Python::attach(|py| {
                let value = py_err.value(py);
                // Best-effort like `attach_diagnosis_attrs`: the message already
                // carries the same numbers, and a failed setattr must not
                // replace the real error.
                let _ = value.setattr("start", start);
                let _ = value.setattr("end", end);
                let _ = value.setattr("length", length);
            });
            py_err
        }
        xa11y::Error::InvalidActionData {
            message, diagnosis, ..
        } => {
            // Reassemble so Display renders the diagnosis suffix (an
            // off-display pointer target's geometry) into the message.
            let err = with_diagnosis(xa11y::Error::invalid_action_data(message), diagnosis);
            attach_pointer_target(
                InvalidActionDataError::new_err(err.to_string()),
                err.diagnosis(),
            )
        }
        // Config errors are also value errors (e.g. an unparsable
        // XA11Y_DEFAULT_TIMEOUT), matching the ValueError raised for an
        // invalid per-call timeout argument.
        xa11y::Error::InvalidConfig { message, .. } => new_err_of(
            invalid_config_error,
            format!("Invalid configuration: {message}"),
        ),
        xa11y::Error::Platform { code, message, .. } => {
            PlatformError::new_err(format!("Platform error ({code}): {message}"))
        }
        xa11y::Error::NoElementBounds { .. } => new_err_of(
            no_element_bounds_error,
            "Element has no bounds; cannot compute a screen point".to_string(),
        ),
        xa11y::Error::Unsupported { feature, .. } => {
            UnsupportedError::new_err(format!("Unsupported: {feature}"))
        }
        // `xa11y::Error` is `#[non_exhaustive]`, so the compiler no longer
        // forces a new variant to be mapped here. `cargo xtask
        // check-bindings-parity` does instead: it fails when a core variant
        // is not named in this function. This arm exists so a core built
        // ahead of the bindings still raises something meaningful rather
        // than failing to compile.
        other => XA11yError::new_err(other.to_string()),
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────────

/// Convert a `serde_json::Value` to a Python object. Used by `Element.raw` to
/// expose platform-specific data that arrives as JSON (the provider traits
/// store it as `HashMap<String, serde_json::Value>`).
fn json_to_py(py: Python<'_>, value: &serde_json::Value) -> PyResult<Py<PyAny>> {
    Ok(match value {
        serde_json::Value::Null => py.None(),
        serde_json::Value::Bool(b) => b.into_pyobject(py)?.to_owned().into_any().unbind(),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into_pyobject(py)?.into_any().unbind()
            } else if let Some(u) = n.as_u64() {
                u.into_pyobject(py)?.into_any().unbind()
            } else if let Some(f) = n.as_f64() {
                f.into_pyobject(py)?.into_any().unbind()
            } else {
                // serde_json::Number always holds one of i64/u64/f64; the
                // above branches are exhaustive.
                return Err(PyValueError::new_err(format!(
                    "Unrepresentable JSON number: {n}"
                )));
            }
        }
        serde_json::Value::String(s) => s.into_pyobject(py)?.into_any().unbind(),
        serde_json::Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(json_to_py(py, item)?)?;
            }
            list.into_any().unbind()
        }
        serde_json::Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_to_py(py, v)?)?;
            }
            dict.into_any().unbind()
        }
    })
}

/// Create a Python Element from Rust ElementData.
fn make_py_element(
    py: Python<'_>,
    data: &xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
) -> PyResult<Py<Element>> {
    let checked = data.states.checked.map(|t| match t {
        xa11y::Toggled::Off => "off".to_string(),
        xa11y::Toggled::On => "on".to_string(),
        xa11y::Toggled::Mixed => "mixed".to_string(),
    });
    let actions: Vec<String> = data.actions.clone();
    Py::new(
        py,
        Element {
            role: data.role.to_snake_case().to_string(),
            name: data.name.clone(),
            value: data.value.clone(),
            description: data.description.clone(),
            numeric_value: data.numeric_value,
            min_value: data.min_value,
            max_value: data.max_value,
            stable_id: data.stable_id.clone(),
            pid: data.pid,
            actions,
            bounds_data: data.bounds.as_ref().map(|r| (r.x, r.y, r.width, r.height)),
            enabled: data.states.enabled,
            visible: data.states.visible,
            hidden_reason: data
                .states
                .hidden_reason
                .map(|r| r.to_snake_case().to_string()),
            focused: data.states.focused,
            active: data.states.active,
            checked,
            selected: data.states.selected,
            expanded: data.states.expanded,
            editable: data.states.editable,
            focusable: data.states.focusable,
            modal: data.states.modal,
            required: data.states.required,
            busy: data.states.busy,
            password: data.states.password,
            content_withheld: data.states.content_withheld,
            minimized: data.states.minimized,
            maximized: data.states.maximized,
            fullscreen: data.states.fullscreen,
            inner_data: data.clone(),
            provider,
        },
    )
}

fn tree_node_to_py(py: Python<'_>, node: &xa11y::TreeNode) -> PyResult<Py<PyAny>> {
    let dict = PyDict::new(py);
    dict.set_item("role", &node.role)?;
    match &node.name {
        Some(n) => dict.set_item("name", n)?,
        None => dict.set_item("name", py.None())?,
    }
    match &node.value {
        Some(v) => dict.set_item("value", v)?,
        None => dict.set_item("value", py.None())?,
    }
    let children: Vec<Py<PyAny>> = node
        .children
        .iter()
        .map(|child| tree_node_to_py(py, child))
        .collect::<PyResult<_>>()?;
    dict.set_item("children", children)?;
    Ok(dict.into_any().unbind())
}

// ── Data Classes ────────────────────────────────────────────────────────────

#[pyclass(frozen, from_py_object)]
#[derive(Clone)]
struct Rect {
    #[pyo3(get)]
    x: i32,
    #[pyo3(get)]
    y: i32,
    #[pyo3(get)]
    width: u32,
    #[pyo3(get)]
    height: u32,
}

impl From<xa11y::Rect> for Rect {
    fn from(r: xa11y::Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

#[pymethods]
impl Rect {
    fn __repr__(&self) -> String {
        format!(
            "Rect(x={}, y={}, width={}, height={})",
            self.x, self.y, self.width, self.height
        )
    }

    fn __eq__(&self, other: &Rect) -> bool {
        self.x == other.x
            && self.y == other.y
            && self.width == other.width
            && self.height == other.height
    }
}

// ── Element ──────────────────────────────────────────────────────────────────

/// A live element with lazy navigation.
#[pyclass]
struct Element {
    #[pyo3(get)]
    role: String,
    #[pyo3(get)]
    name: Option<String>,
    #[pyo3(get)]
    value: Option<String>,
    #[pyo3(get)]
    description: Option<String>,
    #[pyo3(get)]
    numeric_value: Option<f64>,
    #[pyo3(get)]
    min_value: Option<f64>,
    #[pyo3(get)]
    max_value: Option<f64>,
    #[pyo3(get)]
    stable_id: Option<String>,
    #[pyo3(get)]
    pid: Option<u32>,
    #[pyo3(get)]
    actions: Vec<String>,

    bounds_data: Option<(i32, i32, u32, u32)>,
    #[pyo3(get)]
    enabled: bool,
    #[pyo3(get)]
    visible: bool,
    /// Why the element is not visible: ``'scrolled_out'``,
    /// ``'window_minimized'``, ``'not_showing'`` or ``'unknown'``. ``None``
    /// exactly when ``visible`` is ``True``.
    #[pyo3(get)]
    hidden_reason: Option<String>,
    #[pyo3(get)]
    focused: bool,
    /// Whether this element is the active (foreground) window — the window that
    /// currently receives the user's input. Meaningful for window-like elements
    /// (windows, dialogs); ``False`` elsewhere. Distinct from ``focused``, which
    /// is element-level keyboard focus.
    #[pyo3(get)]
    active: bool,
    #[pyo3(get)]
    checked: Option<String>,
    #[pyo3(get)]
    selected: bool,
    #[pyo3(get)]
    expanded: Option<bool>,
    #[pyo3(get)]
    editable: bool,
    #[pyo3(get)]
    focusable: bool,
    #[pyo3(get)]
    modal: bool,
    #[pyo3(get)]
    required: bool,
    #[pyo3(get)]
    busy: bool,
    /// Whether this is a password (secure text) field. The role stays
    /// ``text_field``. Its contents are read like any other field's unless
    /// ``set_protected_content_reads(False)`` is in effect.
    #[pyo3(get)]
    password: bool,
    /// Whether the contents were left unread because protected content reads
    /// are off. ``value`` is then ``None`` whether or not the field is empty.
    #[pyo3(get)]
    content_withheld: bool,
    /// Whether the window is minimized. ``None`` = unknown / not a window —
    /// a platform that cannot report the state says so rather than guessing.
    #[pyo3(get)]
    minimized: Option<bool>,
    /// Whether the window is maximized. ``None`` = unknown / not a window.
    #[pyo3(get)]
    maximized: Option<bool>,
    /// Whether the window is fullscreen. ``None`` = unknown / not a window.
    #[pyo3(get)]
    fullscreen: Option<bool>,

    /// The underlying Rust ElementData (for provider calls).
    inner_data: xa11y::ElementData,
    /// Provider reference for lazy navigation.
    provider: Arc<dyn xa11y::Provider>,
}

#[pymethods]
impl Element {
    /// Whether ``other`` names the same platform node. Two elements found
    /// separately are the same node when this returns ``True``; two that
    /// merely share a role and name are not.
    ///
    /// This is a live check: it asks the provider for both nodes' identity
    /// (a platform call on Windows). ``==`` and ``hash`` are deliberately
    /// *not* overloaded and keep Python's object identity, so ``in``,
    /// ``set`` and ``dict`` never make a platform call or raise.
    ///
    /// Raises :class:`ElementStaleError` (``reason="evicted"``) when either
    /// handle is no longer held by the provider.
    fn same_as(&self, py: Python<'_>, other: PyRef<'_, Element>) -> PyResult<bool> {
        let a = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let b = xa11y::Element::new(other.inner_data.clone(), other.provider.clone());
        py.detach(move || a.same_as(&b)).map_err(to_py_err)
    }

    /// Prove this element still names the node it was found as: the node
    /// exists, its process is the same instance, and it reports the role it
    /// had. Raises :class:`ElementStaleError` with the ``reason`` otherwise.
    ///
    /// Every action runs this check first, so call it only to test liveness
    /// without acting.
    fn check_alive(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.check_alive()).map_err(to_py_err)
    }

    /// Get direct children (lazy — each call queries the provider).
    fn children(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let provider = self.provider.clone();
        let data = self.inner_data.clone();
        let children = py
            .detach(move || provider.get_children(Some(&data)))
            .map_err(to_py_err)?;
        children
            .iter()
            .map(|c| make_py_element(py, c, self.provider.clone()))
            .collect()
    }

    /// Get parent element (lazy — each call queries the provider).
    fn parent(&self, py: Python<'_>) -> PyResult<Option<Py<Element>>> {
        let provider = self.provider.clone();
        let data = self.inner_data.clone();
        let parent = py
            .detach(move || provider.get_parent(&data))
            .map_err(to_py_err)?;
        match parent {
            Some(p) => Ok(Some(make_py_element(py, &p, self.provider.clone())?)),
            None => Ok(None),
        }
    }

    /// Create a Locator that searches inside this element.
    ///
    /// Matches descendants, never this element itself. The selector is
    /// searched again on every use, but this element is not: once it is
    /// removed or replaced, using the locator raises
    /// :class:`ElementStaleError` at once, ``exists()`` included.
    /// ``wait_detached`` and ``wait_hidden`` instead succeed when this element
    /// was removed or its process is gone.
    fn locator(&self, selector: &str) -> Locator {
        Locator {
            inner: xa11y::Locator::new_for_element(
                self.provider.clone(),
                self.inner_data.clone(),
                selector,
            ),
        }
    }

    /// Subscribe to accessibility events for this element (typically an app).
    ///
    /// ``kinds`` keeps only those event kinds (``["announcement",
    /// "focus_changed"]``); a kind this platform never sends raises
    /// :class:`UnsupportedError` at once rather than never arriving.
    /// ``buffer`` bounds the queue (default 4096 events, oldest dropped
    /// first; see ``Subscription.dropped``).
    #[pyo3(signature = (*, kinds=None, buffer=None))]
    fn subscribe(
        &self,
        py: Python<'_>,
        kinds: Option<Vec<String>>,
        buffer: Option<usize>,
    ) -> PyResult<Subscription> {
        let options = subscribe_options(kinds, buffer);
        let provider = self.provider.clone();
        let data = self.inner_data.clone();
        let sub = py
            .detach(move || xa11y::subscribe_with(&*provider, &data, &options))
            .map_err(to_py_err)?;
        Ok(Subscription::new(sub, self.provider.clone()))
    }

    /// Read the subtree into a bounded :class:`Capture`: every node read,
    /// pre-order, with which limits cut it. Read breadth-first, so when
    /// ``max_nodes`` cuts, the top of the tree is complete.
    ///
    /// ``max_depth`` stops at that depth (the root is 0); ``max_nodes``
    /// counts the root; ``detail`` adds ``"text"`` (full text within
    /// ``max_text_bytes`` in total), ``"formatting"`` (the text's formatting
    /// runs, at most ``max_runs`` in total; implies ``"text"``) and/or
    /// ``"relations"``; ``timeout`` (seconds) returns what was read when it
    /// runs out, with ``truncated.by_time``; cancelling ``cancel`` (a
    /// :class:`CancelToken`) from another thread does the same, with
    /// ``truncated.by_cancel``. Releases the GIL while it reads.
    #[pyo3(signature = (*, max_depth=None, max_nodes=2000, max_text_bytes=65536, detail=None, timeout=None, max_runs=4096, cancel=None))]
    fn capture(
        &self,
        py: Python<'_>,
        max_depth: Option<usize>,
        max_nodes: usize,
        max_text_bytes: usize,
        detail: Option<Bound<'_, PyAny>>,
        timeout: Option<f64>,
        max_runs: usize,
        cancel: Option<PyRef<'_, capture::CancelToken>>,
    ) -> PyResult<capture::Capture> {
        let options = capture::parse_options(
            max_depth,
            max_nodes,
            max_text_bytes,
            detail.as_ref(),
            timeout,
            max_runs,
            cancel.as_deref(),
        )?;
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let cap = py
            .detach(move || element.capture(&options))
            .map_err(to_py_err)?;
        capture::to_py(py, cap)
    }

    /// Capture the subtree rooted at this element as a recursive dict snapshot.
    ///
    /// Each dict has keys ``role``, ``name``, ``value``, and ``children``
    /// (a list of dicts with the same shape). ``max_depth`` limits traversal:
    /// ``0`` = only this node, ``1`` = node + direct children, ``None`` = full subtree.
    #[pyo3(signature = (max_depth=None))]
    fn tree(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<Py<PyAny>> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let node = py
            .detach(move || element.tree(max_depth))
            .map_err(to_py_err)?;
        tree_node_to_py(py, &node)
    }

    /// Render the subtree rooted at this element as an indented string.
    ///
    /// Returns the string without printing it. Same depth semantics as ``tree()``.
    #[pyo3(signature = (max_depth=None))]
    fn dump(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<String> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.dump(max_depth))
            .map_err(to_py_err)
    }

    #[getter]
    fn bounds(&self) -> Option<Rect> {
        self.bounds_data.map(|(x, y, w, h)| Rect {
            x,
            y,
            width: w,
            height: h,
        })
    }

    /// Platform-specific raw data attached to this element, as a Python dict.
    ///
    /// Keys are provider-defined (e.g. `"ax_role"`, `"ax_subrole"` on macOS;
    /// `"uia_control_type"` on Windows). Values are the JSON representation
    /// the provider produced — strings, numbers, booleans, nested objects.
    ///
    /// Intended for debugging and platform-specific advanced queries. Prefer
    /// the cross-platform fields (`role`, `name`, `states`, etc.) for
    /// portable logic.
    #[getter]
    fn raw(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let dict = PyDict::new(py);
        for (k, v) in &self.inner_data.raw {
            dict.set_item(k, json_to_py(py, v)?)?;
        }
        Ok(dict.into_any().unbind())
    }

    // ── Actions ──
    //
    // These act on the captured snapshot rather than re-resolving the selector
    // (contrast with Locator, which re-queries the provider on every call).

    /// Click / invoke this element.
    fn press(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.press()).map_err(to_py_err)
    }
    /// Move keyboard focus to this element.
    fn focus(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.focus()).map_err(to_py_err)
    }
    /// Remove keyboard focus from this element.
    fn blur(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.blur()).map_err(to_py_err)
    }
    /// Toggle this element's checked state.
    fn toggle(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.toggle()).map_err(to_py_err)
    }
    /// Expand this element (e.g. tree node, combo box).
    fn expand(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.expand()).map_err(to_py_err)
    }
    /// Collapse this element.
    fn collapse(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.collapse()).map_err(to_py_err)
    }
    /// Select this element (e.g. list item, tab).
    fn select(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.select()).map_err(to_py_err)
    }
    /// Show this element's context menu.
    fn show_menu(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.show_menu()).map_err(to_py_err)
    }
    /// Scroll this element into view.
    fn scroll_into_view(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.scroll_into_view())
            .map_err(to_py_err)
    }
    /// Increment this element's value (e.g. slider, spinner).
    fn increment(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.increment()).map_err(to_py_err)
    }
    /// Decrement this element's value.
    fn decrement(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.decrement()).map_err(to_py_err)
    }
    /// Replace this element's text value.
    fn set_value(&self, py: Python<'_>, value: &str) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.set_value(value))
            .map_err(to_py_err)
    }
    /// Set this element's numeric value.
    fn set_numeric_value(&self, py: Python<'_>, value: f64) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.set_numeric_value(value))
            .map_err(to_py_err)
    }
    /// Insert text at the current cursor position.
    fn type_text(&self, py: Python<'_>, text: &str) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.type_text(text))
            .map_err(to_py_err)
    }
    /// Select a text range: ``select_text(start, end)``, or
    /// ``select_text(range)`` with a ``TextRange`` or ``(start, end)`` tuple.
    /// Offsets are 0-based UTF-16 code units.
    #[pyo3(signature = (start, end=None))]
    fn select_text(
        &self,
        py: Python<'_>,
        start: &Bound<'_, PyAny>,
        end: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let r = select_range(start, end)?;
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.select_text(r.start, r.end))
            .map_err(to_py_err)
    }

    // ── Tables, collections, text ──

    /// Size of a table, grid or tree grid; ``None`` when not a table or not
    /// reported.
    #[getter]
    fn table(&self) -> Option<rich::TableInfo> {
        rich::table_info(&self.inner_data)
    }
    /// Row, column and spans of a table cell (0-based); ``None`` otherwise.
    #[getter]
    fn cell(&self) -> Option<rich::CellInfo> {
        rich::cell_info(&self.inner_data)
    }
    /// Row index of a table row (0-based); ``None`` otherwise.
    #[getter]
    fn table_row(&self) -> Option<rich::RowInfo> {
        rich::row_info(&self.inner_data)
    }
    /// Position in a list, tree, tab list or radio group (0-based index and
    /// depth); ``None`` otherwise.
    #[getter]
    fn collection(&self) -> Option<rich::CollectionInfo> {
        rich::collection_info(&self.inner_data)
    }
    /// A heading's level, ``1`` for a top-level heading (a level, not an
    /// index); ``None`` on a non-heading or when not reported.
    #[getter]
    fn heading_level(&self) -> Option<u32> {
        self.inner_data.heading_level
    }
    /// Which landmark a ``landmark`` element is, as its ARIA role
    /// (``"main"``, ``"navigation"``, ``"contentinfo"``, ...); ``None`` on
    /// every other role.
    #[getter]
    fn landmark_type(&self) -> Option<&'static str> {
        self.inner_data.landmark_type.map(semantics::landmark_name)
    }
    /// The ARIA role web content declares, verbatim; ``None`` outside web
    /// content and on macOS.
    #[getter]
    fn web_role(&self) -> Option<String> {
        self.inner_data.web_role.clone()
    }
    /// A link's target URL; ``None`` on a non-link or when not reported.
    #[getter]
    fn link_url(&self) -> Option<String> {
        self.inner_data.link_url.clone()
    }
    /// A text input's hint text; ``None`` when not reported, and always on
    /// Windows UI Automation.
    #[getter]
    fn placeholder(&self) -> Option<String> {
        self.inner_data.placeholder.clone()
    }
    /// Live-region settings; ``None`` when the element has none.
    #[getter]
    fn live_region(&self) -> Option<semantics::LiveRegionInfo> {
        self.inner_data
            .live_region
            .clone()
            .map(semantics::LiveRegionInfo::new)
    }
    /// The elements this one is related to, as a list of :class:`Relation`
    /// (``kind`` such as ``"labelled_by"`` or ``"controls"``, and its
    /// ``elements``), in the order asked for. ``kinds=None`` asks for every
    /// kind this platform reports. A kind it never reports raises
    /// :class:`UnsupportedError` naming it; a
    /// reported kind with no targets has ``elements == []``.
    #[pyo3(signature = (kinds=None))]
    fn relations(
        &self,
        py: Python<'_>,
        kinds: Option<Vec<String>>,
    ) -> PyResult<Vec<Py<semantics::Relation>>> {
        let kinds: Vec<xa11y::RelationKind> = kinds
            .unwrap_or_default()
            .iter()
            .map(|k| {
                xa11y::RelationKind::from_snake_case(k).ok_or_else(|| {
                    xa11y::Error::unknown_name(
                        "relation kind",
                        k,
                        xa11y::RelationKind::ALL.map(xa11y::RelationKind::to_snake_case),
                    )
                })
            })
            .collect::<xa11y::Result<_>>()
            .map_err(to_py_err)?;
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let found = py
            .detach(move || element.relations(&kinds))
            .map_err(to_py_err)?;
        found
            .iter()
            .map(|r| Py::new(py, semantics::Relation::from_core(py, r)?))
            .collect()
    }
    /// This element's text, read by range (UTF-16 offsets). Reads nothing
    /// yet: every read first checks the element is still live (raising
    /// :class:`ElementStaleError` if not), and raises
    /// ``ActionNotSupportedError`` when the element has no text interface.
    fn text(&self) -> rich::Text {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        rich::Text::new(element.text())
    }
    /// On a table: the cell at 0-based ``row`` / ``column`` (a merged cell
    /// for a slot it covers), or ``None``.
    fn cell_at(
        &self,
        py: Python<'_>,
        row: &Bound<'_, PyAny>,
        column: &Bound<'_, PyAny>,
    ) -> PyResult<Option<Py<Element>>> {
        let (row, column) = (rich::u32_arg(row, "row")?, rich::u32_arg(column, "column")?);
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let found = py
            .detach(move || element.cell_at(row, column))
            .map_err(to_py_err)?;
        found
            .map(|e| make_py_element(py, e.data(), self.provider.clone()))
            .transpose()
    }
    /// On a table: its column header cells.
    fn column_headers(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let found = py
            .detach(move || element.column_headers())
            .map_err(to_py_err)?;
        rich::wrap_elements(py, found, &self.provider)
    }
    /// On a table: its row header cells.
    fn row_headers(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let found = py
            .detach(move || element.row_headers())
            .map_err(to_py_err)?;
        rich::wrap_elements(py, found, &self.provider)
    }
    /// On a cell: the column header cells that head it.
    fn column_header_cells(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let found = py
            .detach(move || element.column_header_cells())
            .map_err(to_py_err)?;
        rich::wrap_elements(py, found, &self.provider)
    }
    /// On a cell: the row header cells that head it.
    fn row_header_cells(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let found = py
            .detach(move || element.row_header_cells())
            .map_err(to_py_err)?;
        rich::wrap_elements(py, found, &self.provider)
    }
    /// On a list, tree, table or tab list: the selected items.
    fn selected_items(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let found = py
            .detach(move || element.selected_items())
            .map_err(to_py_err)?;
        rich::wrap_elements(py, found, &self.provider)
    }
    /// Perform an action by its ``snake_case`` name.
    fn perform_action(&self, py: Python<'_>, action: &str) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.perform_action(action))
            .map_err(to_py_err)
    }

    // ── Window management ──

    /// Activate this window: bring it to the foreground and give it focus.
    fn activate(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.activate()).map_err(to_py_err)
    }
    /// Minimize this window.
    fn minimize(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.minimize()).map_err(to_py_err)
    }
    /// Maximize this window.
    ///
    /// Distinct from ``enter_fullscreen``: this drives the platform's
    /// maximized state, not native fullscreen. Raises
    /// ``UnsupportedError`` on a platform without an accessible
    /// maximize (macOS exposes no readable or writable zoom state).
    fn maximize(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.maximize()).map_err(to_py_err)
    }
    /// Put this window in native fullscreen (macOS ``AXFullScreen``).
    ///
    /// Distinct from ``maximize``; ``restore`` leaves fullscreen. Raises
    /// ``UnsupportedError`` on platforms with no fullscreen
    /// accessibility API (Windows/Linux).
    fn enter_fullscreen(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.enter_fullscreen())
            .map_err(to_py_err)
    }
    /// Restore this window to its normal state (from
    /// minimized/maximized/fullscreen).
    fn restore(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.restore()).map_err(to_py_err)
    }
    /// Close this window.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.close()).map_err(to_py_err)
    }
    /// Move this window in desktop coordinates (physical pixels on Windows).
    fn move_to(&self, py: Python<'_>, x: i32, y: i32) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.move_to(x, y)).map_err(to_py_err)
    }
    /// Resize this window in desktop units (physical pixels on Windows).
    ///
    /// Raises ``InvalidActionDataError`` if ``width`` or ``height`` is 0.
    /// ``OverflowError`` if either is negative or exceeds ``u32``.
    fn resize_to(&self, py: Python<'_>, width: u32, height: u32) -> PyResult<()> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.resize_to(width, height))
            .map_err(to_py_err)
    }

    fn __repr__(&self) -> String {
        let mut parts = vec![format!("role='{}'", self.role)];
        if let Some(ref n) = self.name {
            parts.push(format!("name='{n}'"));
        }
        if let Some(ref v) = self.value {
            parts.push(format!("value='{v}'"));
        }
        if !self.enabled {
            parts.push("enabled=False".to_string());
        }
        if !self.visible {
            parts.push("visible=False".to_string());
        }
        if self.focused {
            parts.push("focused=True".to_string());
        }
        if self.active {
            parts.push("active=True".to_string());
        }
        format!("Element({})", parts.join(", "))
    }

    fn __str__(&self) -> String {
        self.__repr__()
    }
}

// ── Locator ─────────────────────────────────────────────────────────────────

#[pyclass]
struct Locator {
    inner: xa11y::Locator,
}

#[pymethods]
impl Locator {
    #[getter]
    fn selector(&self) -> &str {
        self.inner.selector()
    }

    fn nth(&self, n: usize) -> PyResult<Self> {
        // Reject n == 0 at the binding boundary instead of forwarding to
        // `Locator::nth`, which asserts and panics (crashes Python).
        if n == 0 {
            return Err(to_py_err(xa11y::Error::invalid_action_data(
                "Locator.nth is 1-based; got 0",
            )));
        }
        Ok(Self {
            inner: self.inner.clone().nth(n),
        })
    }

    fn first(&self) -> Self {
        Self {
            inner: self.inner.clone().first(),
        }
    }

    fn child(&self, selector: &str) -> Self {
        Self {
            inner: self.inner.clone().child(selector),
        }
    }

    fn descendant(&self, selector: &str) -> Self {
        Self {
            inner: self.inner.clone().descendant(selector),
        }
    }

    // ── Queries ──

    fn exists(&self, py: Python<'_>) -> PyResult<bool> {
        let inner = self.inner.clone();
        py.detach(move || inner.exists()).map_err(to_py_err)
    }

    fn count(&self, py: Python<'_>) -> PyResult<usize> {
        let inner = self.inner.clone();
        py.detach(move || inner.count()).map_err(to_py_err)
    }

    fn element(&self, py: Python<'_>) -> PyResult<Py<Element>> {
        let inner = self.inner.clone();
        let el = py.detach(move || inner.element()).map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    fn elements(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let inner = self.inner.clone();
        let els = py.detach(move || inner.elements()).map_err(to_py_err)?;
        els.iter()
            .map(|el| make_py_element(py, el.data(), el.provider().clone()))
            .collect()
    }

    /// Capture the subtree rooted at the matched element as a recursive dict.
    ///
    /// Each dict has keys ``role``, ``name``, ``value``, and ``children``
    /// (a list of dicts with the same shape). ``max_depth`` limits traversal:
    /// ``0`` = only this node, ``1`` = node + direct children, ``None`` =
    /// full subtree.
    ///
    /// Resolves the selector once; fails fast with
    /// :class:`SelectorNotMatchedError` if no match — does not auto-wait.
    #[pyo3(signature = (max_depth=None))]
    fn tree(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<Py<PyAny>> {
        let locator = self.inner.clone();
        let node = py
            .detach(move || locator.tree(max_depth))
            .map_err(to_py_err)?;
        tree_node_to_py(py, &node)
    }

    /// Read the subtree into a bounded :class:`Capture`: every node read,
    /// pre-order, with which limits cut it. Read breadth-first, so when
    /// ``max_nodes`` cuts, the top of the tree is complete.
    ///
    /// ``max_depth`` stops at that depth (the root is 0); ``max_nodes``
    /// counts the root; ``detail`` adds ``"text"`` (full text within
    /// ``max_text_bytes`` in total), ``"formatting"`` (the text's formatting
    /// runs, at most ``max_runs`` in total; implies ``"text"``) and/or
    /// ``"relations"``; ``timeout`` (seconds) returns what was read when it
    /// runs out, with ``truncated.by_time``; cancelling ``cancel`` (a
    /// :class:`CancelToken`) from another thread does the same, with
    /// ``truncated.by_cancel``. Releases the GIL while it reads.
    ///
    /// Resolves the selector once, like :meth:`tree`; does not auto-wait.
    #[pyo3(signature = (*, max_depth=None, max_nodes=2000, max_text_bytes=65536, detail=None, timeout=None, max_runs=4096, cancel=None))]
    fn capture(
        &self,
        py: Python<'_>,
        max_depth: Option<usize>,
        max_nodes: usize,
        max_text_bytes: usize,
        detail: Option<Bound<'_, PyAny>>,
        timeout: Option<f64>,
        max_runs: usize,
        cancel: Option<PyRef<'_, capture::CancelToken>>,
    ) -> PyResult<capture::Capture> {
        let options = capture::parse_options(
            max_depth,
            max_nodes,
            max_text_bytes,
            detail.as_ref(),
            timeout,
            max_runs,
            cancel.as_deref(),
        )?;
        let locator = self.inner.clone();
        let cap = py
            .detach(move || locator.capture(&options))
            .map_err(to_py_err)?;
        capture::to_py(py, cap)
    }

    /// Render the subtree rooted at the matched element as an indented string.
    ///
    /// Returns the string without printing it. Same depth and resolution
    /// semantics as :meth:`tree`.
    #[pyo3(signature = (max_depth=None))]
    fn dump(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<String> {
        let locator = self.inner.clone();
        py.detach(move || locator.dump(max_depth))
            .map_err(to_py_err)
    }

    // ── Actions ──

    fn press(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.press()).map_err(to_py_err)
    }
    fn focus(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.focus()).map_err(to_py_err)
    }
    fn blur(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.blur()).map_err(to_py_err)
    }
    fn toggle(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.toggle()).map_err(to_py_err)
    }
    fn expand(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.expand()).map_err(to_py_err)
    }
    fn collapse(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.collapse()).map_err(to_py_err)
    }
    fn select(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.select()).map_err(to_py_err)
    }
    fn show_menu(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.show_menu()).map_err(to_py_err)
    }
    fn scroll_into_view(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.scroll_into_view())
            .map_err(to_py_err)
    }
    fn increment(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.increment()).map_err(to_py_err)
    }
    fn decrement(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.decrement()).map_err(to_py_err)
    }
    fn set_value(&self, py: Python<'_>, value: &str) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.set_value(value)).map_err(to_py_err)
    }
    fn set_numeric_value(&self, py: Python<'_>, value: f64) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.set_numeric_value(value))
            .map_err(to_py_err)
    }
    fn type_text(&self, py: Python<'_>, text: &str) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.type_text(text)).map_err(to_py_err)
    }
    #[pyo3(signature = (start, end=None))]
    fn select_text(
        &self,
        py: Python<'_>,
        start: &Bound<'_, PyAny>,
        end: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let r = select_range(start, end)?;
        let inner = self.inner.clone();
        py.detach(move || inner.select_text(r.start, r.end))
            .map_err(to_py_err)
    }
    /// The matched element's text, read by range. Re-resolves the locator on
    /// every read, waiting only for the element to exist.
    fn text(&self) -> rich::Text {
        rich::Text::new(self.inner.text())
    }
    fn perform_action(&self, py: Python<'_>, action: &str) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.perform_action(action))
            .map_err(to_py_err)
    }

    // ── Window management ──
    //
    // Window verbs wait only for the window to be `enabled`: a minimized
    // window is legitimately not visible, and these actions are exactly what
    // must reach it.

    /// Activate the matched window: bring it to the foreground and give it
    /// focus.
    fn activate(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.activate()).map_err(to_py_err)
    }
    /// Minimize the matched window.
    fn minimize(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.minimize()).map_err(to_py_err)
    }
    /// Maximize the matched window.
    ///
    /// Distinct from ``enter_fullscreen``: this drives the platform's
    /// maximized state, not native fullscreen.
    fn maximize(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.maximize()).map_err(to_py_err)
    }
    /// Put the matched window in native fullscreen.
    ///
    /// Distinct from ``maximize``; ``restore`` leaves fullscreen.
    fn enter_fullscreen(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.enter_fullscreen())
            .map_err(to_py_err)
    }
    /// Restore the matched window to its normal state (from minimized,
    /// maximized, or fullscreen).
    ///
    /// This is the inverse of ``minimize``, ``maximize``, and
    /// ``enter_fullscreen``: it clears every special state the platform can
    /// clear. There is deliberately no separate "exit fullscreen" method —
    /// leaving fullscreen is the same absolute state write this performs.
    fn restore(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.restore()).map_err(to_py_err)
    }
    /// Close the matched window.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.close()).map_err(to_py_err)
    }
    /// Move the matched window to the given desktop coordinates
    /// (top-left origin).
    fn move_to(&self, py: Python<'_>, x: i32, y: i32) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.move_to(x, y)).map_err(to_py_err)
    }
    /// Resize the matched window to the given desktop dimensions.
    ///
    /// Raises ``InvalidActionDataError`` if ``width`` or ``height`` is 0,
    /// before any auto-wait polling begins. ``OverflowError`` if either is
    /// negative or exceeds ``u32``.
    fn resize_to(&self, py: Python<'_>, width: u32, height: u32) -> PyResult<()> {
        let inner = self.inner.clone();
        py.detach(move || inner.resize_to(width, height))
            .map_err(to_py_err)
    }

    // ── Wait operations ──
    //
    // `timeout=None` (the default) resolves to the process-wide default —
    // 5 seconds unless overridden via `set_default_timeout()` or the
    // `XA11Y_DEFAULT_TIMEOUT` environment variable. An explicit per-call
    // `timeout=` always wins.

    #[pyo3(signature = (timeout=None))]
    fn wait_visible(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Py<Element>> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        let el = py
            .detach(move || inner.wait_visible(timeout))
            .map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    #[pyo3(signature = (timeout=None))]
    fn wait_attached(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Py<Element>> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        let el = py
            .detach(move || inner.wait_attached(timeout))
            .map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    #[pyo3(signature = (timeout=None))]
    fn wait_detached(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<()> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        py.detach(move || inner.wait_detached(timeout))
            .map_err(to_py_err)
    }

    #[pyo3(signature = (timeout=None))]
    fn wait_enabled(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Py<Element>> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        let el = py
            .detach(move || inner.wait_enabled(timeout))
            .map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    #[pyo3(signature = (timeout=None))]
    fn wait_hidden(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<()> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        py.detach(move || inner.wait_hidden(timeout))
            .map_err(to_py_err)
    }

    #[pyo3(signature = (timeout=None))]
    fn wait_disabled(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Py<Element>> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        let el = py
            .detach(move || inner.wait_disabled(timeout))
            .map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    #[pyo3(signature = (timeout=None))]
    fn wait_focused(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Py<Element>> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        let el = py
            .detach(move || inner.wait_focused(timeout))
            .map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    #[pyo3(signature = (timeout=None))]
    fn wait_unfocused(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Py<Element>> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        let el = py
            .detach(move || inner.wait_unfocused(timeout))
            .map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    /// Wait until visible bounds are observed unchanged for at least 750 ms
    /// across repeated fresh polls, then return the element.
    /// Changes, missing matches, hidden elements, or absent bounds reset the
    /// window. This measures observed geometry; native snapshots can lag motion.
    ///
    /// Use before an `InputSim` pointer action on an element that may still
    /// be animating, so the click lands where it settles:
    /// `sim.click(locator.wait_stable())`. Unrelated to `stable_id`.
    #[pyo3(signature = (timeout=None))]
    fn wait_stable(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Py<Element>> {
        let timeout = effective_timeout(timeout)?;
        let inner = self.inner.clone();
        let el = py
            .detach(move || inner.wait_stable(timeout))
            .map_err(to_py_err)?;
        make_py_element(py, el.data(), el.provider().clone())
    }

    /// Wait until an arbitrary Python predicate is satisfied.
    ///
    /// A predicate that *raises* aborts the wait immediately and propagates
    /// the exception — it is not swallowed as "not yet" (which would
    /// resurface later as a misleading timeout). Mirrors `App.find`.
    #[pyo3(signature = (predicate, timeout=None))]
    fn wait_until(
        &self,
        py: Python<'_>,
        predicate: Py<PyAny>,
        timeout: Option<f64>,
    ) -> PyResult<()> {
        let timeout = effective_timeout(timeout)?;
        let provider = self.inner.provider().clone();
        let inner = self.inner.clone();
        // The poll loop runs with the GIL released (tenet 5); the predicate
        // closure reacquires it per call. A raised predicate exception is
        // stashed here and re-raised below. The closure reports `true` after
        // stashing so the core loop terminates on this tick instead of
        // burning the remaining timeout; the stash check after the loop
        // takes precedence over the loop's own result.
        let pred_err: std::sync::Mutex<Option<PyErr>> = std::sync::Mutex::new(None);
        let result = py.detach(|| {
            inner.wait_until(
                |element_data: Option<&xa11y::ElementData>| {
                    Python::attach(|py| -> bool {
                        let mut stash = pred_err.lock().unwrap_or_else(|e| e.into_inner());
                        if stash.is_some() {
                            return true;
                        }
                        let arg: Py<PyAny> = match element_data {
                            Some(data) => match make_py_element(py, data, provider.clone()) {
                                Ok(el) => el.into_any(),
                                Err(e) => {
                                    *stash = Some(e);
                                    return true;
                                }
                            },
                            None => py.None(),
                        };
                        match predicate
                            .call1(py, (arg,))
                            .and_then(|r| r.extract::<bool>(py))
                        {
                            Ok(matched) => matched,
                            Err(e) => {
                                *stash = Some(e);
                                true
                            }
                        }
                    })
                },
                timeout,
            )
        });
        // A stashed predicate error takes precedence — re-raise the exact
        // Python exception the predicate threw rather than a timeout.
        if let Some(e) = pred_err.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(e);
        }
        result.map_err(to_py_err)?;
        Ok(())
    }

    fn __repr__(&self) -> String {
        format!("Locator(selector='{}')", self.inner.selector())
    }
}

// ── EventKind ─────────────────────────────────────────────────────────────

fn event_kind_to_str(kind: &xa11y::EventKind) -> &'static str {
    match kind {
        xa11y::EventKind::FocusChanged => "focus_changed",
        xa11y::EventKind::ValueChanged => "value_changed",
        xa11y::EventKind::NameChanged => "name_changed",
        xa11y::EventKind::StateChanged { .. } => "state_changed",
        xa11y::EventKind::StructureChanged => "structure_changed",
        xa11y::EventKind::WindowOpened => "window_opened",
        xa11y::EventKind::WindowClosed => "window_closed",
        xa11y::EventKind::WindowActivated => "window_activated",
        xa11y::EventKind::WindowDeactivated => "window_deactivated",
        xa11y::EventKind::SelectionChanged => "selection_changed",
        xa11y::EventKind::MenuOpened => "menu_opened",
        xa11y::EventKind::MenuClosed => "menu_closed",
        xa11y::EventKind::TextChanged => "text_changed",
        xa11y::EventKind::TextSelectionChanged => "text_selection_changed",
        xa11y::EventKind::Announcement => "announcement",
        // See the note on `to_py_err`: variant coverage is enforced by
        // `cargo xtask check-bindings-parity`, not by the compiler.
        _ => "unknown",
    }
}

fn state_flag_to_str(flag: xa11y::StateFlag) -> &'static str {
    match flag {
        xa11y::StateFlag::Enabled => "enabled",
        xa11y::StateFlag::Visible => "visible",
        xa11y::StateFlag::Focused => "focused",
        xa11y::StateFlag::Checked => "checked",
        xa11y::StateFlag::Selected => "selected",
        xa11y::StateFlag::Expanded => "expanded",
        xa11y::StateFlag::Editable => "editable",
        xa11y::StateFlag::Focusable => "focusable",
        xa11y::StateFlag::Modal => "modal",
        xa11y::StateFlag::Required => "required",
        xa11y::StateFlag::Busy => "busy",
        xa11y::StateFlag::Minimized => "minimized",
        xa11y::StateFlag::Maximized => "maximized",
        xa11y::StateFlag::Fullscreen => "fullscreen",
        // See the note on `to_py_err`: variant coverage is enforced by
        // `cargo xtask check-bindings-parity`, not by the compiler.
        _ => "unknown",
    }
}

#[pyclass(frozen)]
struct EventType;

#[pymethods]
impl EventType {
    #[classattr]
    const FOCUS_CHANGED: &'static str = "focus_changed";
    #[classattr]
    const VALUE_CHANGED: &'static str = "value_changed";
    #[classattr]
    const NAME_CHANGED: &'static str = "name_changed";
    #[classattr]
    const STATE_CHANGED: &'static str = "state_changed";
    #[classattr]
    const STRUCTURE_CHANGED: &'static str = "structure_changed";
    #[classattr]
    const WINDOW_OPENED: &'static str = "window_opened";
    #[classattr]
    const WINDOW_CLOSED: &'static str = "window_closed";
    #[classattr]
    const WINDOW_ACTIVATED: &'static str = "window_activated";
    #[classattr]
    const WINDOW_DEACTIVATED: &'static str = "window_deactivated";
    #[classattr]
    const SELECTION_CHANGED: &'static str = "selection_changed";
    #[classattr]
    const MENU_OPENED: &'static str = "menu_opened";
    #[classattr]
    const MENU_CLOSED: &'static str = "menu_closed";
    #[classattr]
    const TEXT_CHANGED: &'static str = "text_changed";
    #[classattr]
    const TEXT_SELECTION_CHANGED: &'static str = "text_selection_changed";
    #[classattr]
    const ANNOUNCEMENT: &'static str = "announcement";
}

// ── Event ──────────────────────────────────────────────────────────────────

#[pyclass(frozen, from_py_object)]
#[derive(Clone)]
struct Event {
    /// String representation of the event kind (e.g. "focus_changed").
    #[pyo3(get)]
    event_type: String,
    #[pyo3(get)]
    app_name: String,
    #[pyo3(get)]
    app_pid: u32,
    target_data: Option<xa11y::ElementData>,
    provider: Arc<dyn xa11y::Provider>,
    /// For state_changed events: which flag changed (e.g. "checked").
    #[pyo3(get)]
    state_flag: Option<String>,
    /// For state_changed events: the new boolean value.
    #[pyo3(get)]
    state_value: Option<bool>,
    /// For text_changed events: the inserted or deleted text, when the
    /// platform reports it.
    #[pyo3(get)]
    text_change: Option<rich::TextChange>,
    /// Position in this subscription's stream, from 0. A gap means events
    /// were dropped because the buffer was full (see ``Subscription.dropped``).
    #[pyo3(get)]
    sequence: u64,
    /// For announcement events: the origin and, where sent, the text.
    #[pyo3(get)]
    announcement: Option<semantics::AnnouncementInfo>,
    /// When the event was received, in seconds since the epoch.
    #[pyo3(get)]
    time: f64,
}

impl Event {
    fn from_core(event: xa11y::Event, provider: Arc<dyn xa11y::Provider>) -> Self {
        let (state_flag, state_value) = match &event.kind {
            xa11y::EventKind::StateChanged { flag, value, .. } => {
                (Some(state_flag_to_str(*flag).to_string()), Some(*value))
            }
            _ => (None, None),
        };
        let time = epoch_seconds(event.time());
        Self {
            event_type: event_kind_to_str(&event.kind).to_string(),
            app_name: event.app_name,
            app_pid: event.app_pid,
            target_data: event.target,
            provider,
            state_flag,
            state_value,
            text_change: event.text_change.map(rich::TextChange::from),
            sequence: event.sequence,
            time,
            announcement: event.announcement.map(semantics::AnnouncementInfo::new),
        }
    }
}

#[pymethods]
impl Event {
    #[getter]
    fn target(&self, py: Python<'_>) -> PyResult<Option<Py<Element>>> {
        match self.target_data.as_ref() {
            Some(data) => Ok(Some(make_py_element(py, data, self.provider.clone())?)),
            None => Ok(None),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "Event(event_type='{}', app_name='{}', app_pid={})",
            self.event_type, self.app_name, self.app_pid
        )
    }
}

/// A wall-clock time as seconds since the epoch (negative before it).
fn epoch_seconds(t: std::time::SystemTime) -> f64 {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

// ── Subscription ───────────────────────────────────────────────────────────

#[pyclass]
struct Subscription {
    inner: std::sync::Mutex<Option<xa11y::Subscription>>,
    /// The drop count as last read under `inner`. `dropped` answers from
    /// here when a `recv` holds the lock, and after `close`, so the getter
    /// never waits and keeps answering once the subscription is gone.
    /// A `recv` blocks only on an empty buffer, and an empty buffer drops
    /// nothing, so the count cannot move while the lock is held that way.
    dropped: std::sync::atomic::AtomicU64,
    provider: Arc<dyn xa11y::Provider>,
}

/// The core options for ``subscribe(kinds=, buffer=)``. Validation of the
/// names happens in core, before the platform is asked.
fn subscribe_options(kinds: Option<Vec<String>>, buffer: Option<usize>) -> xa11y::SubscribeOptions {
    let mut options = xa11y::SubscribeOptions::new().kinds(kinds.unwrap_or_default());
    if let Some(buffer) = buffer {
        options = options.buffer(buffer);
    }
    options
}

impl Subscription {
    fn new(sub: xa11y::Subscription, provider: Arc<dyn xa11y::Provider>) -> Self {
        Self {
            dropped: std::sync::atomic::AtomicU64::new(sub.dropped()),
            inner: std::sync::Mutex::new(Some(sub)),
            provider,
        }
    }

    fn record_dropped(&self, sub: &xa11y::Subscription) {
        self.dropped
            .store(sub.dropped(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Run `f` on the open subscription. `recv` holds this lock for its
    /// whole timeout, so every caller must already have released the GIL
    /// (`py.detach`); a thread waiting here with the GIL held would freeze
    /// the interpreter for as long as another thread's `recv` blocks.
    fn with_sub<T>(&self, f: impl FnOnce(&xa11y::Subscription) -> T) -> PyResult<T> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let sub = guard
            .as_ref()
            .ok_or_else(|| to_py_err(xa11y::Error::platform(-1, "Subscription is closed")))?;
        let out = f(sub);
        self.record_dropped(sub);
        Ok(out)
    }
}

#[pymethods]
impl Subscription {
    /// How many events the buffer has dropped, in total, because it was full.
    /// A dropped event leaves a gap in ``Event.sequence``. Never blocks,
    /// even while another thread waits in ``recv``, and still answers after
    /// ``close`` with the final count.
    #[getter]
    fn dropped(&self) -> u64 {
        // `try_lock`, not `lock`: a `recv` on another thread holds `inner`
        // for its whole timeout, and the cached count is exact meanwhile
        // (see the field).
        match self.inner.try_lock() {
            Ok(guard) => {
                if let Some(sub) = guard.as_ref() {
                    self.record_dropped(sub);
                }
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                if let Some(sub) = e.into_inner().as_ref() {
                    self.record_dropped(sub);
                }
            }
            // A `recv` holds the lock; the cached count is current.
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn try_recv(&self, py: Python<'_>) -> PyResult<Option<Event>> {
        let provider = self.provider.clone();
        py.detach(|| self.with_sub(|sub| sub.try_recv().map(|e| Event::from_core(e, provider))))
    }

    /// Block until the next event. ``timeout`` is in seconds and defaults to
    /// the process-wide default timeout (see ``set_default_timeout()``).
    #[pyo3(signature = (timeout=None))]
    fn recv(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<Event> {
        let dur = effective_timeout(timeout)?;
        let provider = self.provider.clone();
        py.detach(|| self.with_sub(|sub| sub.recv(dur).map(|e| Event::from_core(e, provider))))
            .and_then(|r| r.map_err(to_py_err))
    }

    /// Block until an event satisfies ``predicate``. ``timeout`` is in
    /// seconds and defaults to the process-wide default timeout (see
    /// ``set_default_timeout()``).
    #[pyo3(signature = (predicate, timeout=None))]
    fn wait_for(
        &self,
        py: Python<'_>,
        predicate: Py<PyAny>,
        timeout: Option<f64>,
    ) -> PyResult<Event> {
        let dur = effective_timeout(timeout)?;
        let start = std::time::Instant::now();
        let mut seen: usize = 0;

        loop {
            let remaining = dur.saturating_sub(start.elapsed());
            let poll = remaining.min(Duration::from_millis(50));
            let provider = self.provider.clone();
            // Use recv_status so a sender-disconnect is surfaced explicitly
            // rather than silently spinning forever (tenet 1).
            let status = py.detach(|| self.with_sub(|sub| sub.recv_status(poll)))?;
            // Checked after the receive, so that an expired (or zero) timeout
            // still sees what was queued, up to a full buffer of it. As in
            // core's `Subscription::wait_for`.
            if remaining.is_zero()
                && (matches!(status, xa11y::RecvStatus::Timeout)
                    || seen >= xa11y::DEFAULT_EVENT_BUFFER)
            {
                return Err(to_py_err(
                    xa11y::Error::timeout(start.elapsed()).diagnose(
                        xa11y::Diagnosis::new()
                            .condition("event matching predicate")
                            .last_observed(format!("{seen} event(s) received, none matched"))
                            .delivery(xa11y::Delivery::NotDelivered),
                    ),
                ));
            }
            let py_event = match status {
                xa11y::RecvStatus::Event(evt) => Event::from_core(*evt, provider),
                xa11y::RecvStatus::Timeout => {
                    py.check_signals()?;
                    continue;
                }
                xa11y::RecvStatus::Disconnected => {
                    if let Some(error) = self.with_sub(|sub| sub.source_error())? {
                        return Err(to_py_err(error));
                    }
                    // Event source is gone — no further events can match the
                    // predicate. Surface this as a platform error rather than
                    // hanging until the overall timeout elapses.
                    return Err(to_py_err(xa11y::Error::platform(
                        -1,
                        "Subscription event source disconnected before predicate matched"
                            .to_string(),
                    )));
                }
            };
            let matched = {
                let py_ref = Py::new(py, py_event.clone())?;
                let result = predicate.call1(py, (py_ref,))?;
                result.extract::<bool>(py)?
            };
            if matched {
                return Ok(py_event);
            }
            seen += 1;
        }
    }

    fn close(&self, py: Python<'_>) {
        // Released GIL: a concurrent `recv` holds this lock until it returns.
        let sub = py.detach(|| {
            let sub = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(sub) = &sub {
                // `dropped` keeps answering with the final count.
                self.record_dropped(sub);
            }
            sub
        });
        // Dropping cancels the platform subscription, which can block too.
        py.detach(move || drop(sub));
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, pyo3::types::PyAny>>,
        _exc_val: Option<&Bound<'_, pyo3::types::PyAny>>,
        _exc_tb: Option<&Bound<'_, pyo3::types::PyAny>>,
    ) -> bool {
        self.close(py);
        false
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Event> {
        // Loop, polling in short bursts so KeyboardInterrupt is responsive.
        // Distinguish:
        //   - Event     → yield it
        //   - Timeout   → continue polling (stream still live)
        //   - Disconnect → raise StopIteration (sender gone, stream finished)
        // Returning `Ok(None)` from __next__ would terminate iteration on the
        // first timeout, which is wrong — the stream is still open. Using
        // recv_status lets us surface only the actual end-of-stream condition
        // as StopIteration (tenet 1: no silent fallbacks).
        loop {
            let status =
                py.detach(|| self.with_sub(|sub| sub.recv_status(Duration::from_millis(100))))?;
            match status {
                xa11y::RecvStatus::Event(evt) => {
                    return Ok(Event::from_core(*evt, self.provider.clone()));
                }
                xa11y::RecvStatus::Timeout => {
                    py.check_signals()?;
                    continue;
                }
                xa11y::RecvStatus::Disconnected => {
                    if let Some(error) = self.with_sub(|sub| sub.source_error())? {
                        return Err(to_py_err(error));
                    }
                    return Err(PyStopIteration::new_err(()));
                }
            }
        }
    }

    fn __repr__(&self) -> String {
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            "Subscription(active)".to_string()
        } else {
            "Subscription(closed)".to_string()
        }
    }
}

// ── App ─────────────────────────────────────────────────────────────────────

/// A running application — the entry point for accessibility queries.
///
/// Convert a `timeout` in seconds (as exposed to Python) to a [`Duration`].
/// Zero means "no polling, single attempt". Negative or non-finite values
/// raise `ValueError`.
fn timeout_from(timeout: f64) -> PyResult<Duration> {
    if timeout.is_finite() && timeout >= 0.0 {
        Ok(Duration::from_secs_f64(timeout))
    } else {
        Err(PyValueError::new_err(format!(
            "timeout must be a non-negative number of seconds, got {timeout}"
        )))
    }
}

/// Resolve an optional per-call `timeout` (seconds) to a [`Duration`]: an
/// explicit value wins; `None` falls back to the process-wide default (see
/// `set_default_timeout` / the `XA11Y_DEFAULT_TIMEOUT` environment variable).
fn effective_timeout(timeout: Option<f64>) -> PyResult<Duration> {
    match timeout {
        Some(secs) => timeout_from(secs),
        None => xa11y::default_timeout().map_err(to_py_err),
    }
}

/// `App` is **not** an `Element`. It represents the application as a whole
/// and provides a `locator()` to search its accessibility tree.
#[pyclass(frozen)]
struct App {
    #[pyo3(get)]
    name: String,
    #[pyo3(get)]
    pid: Option<u32>,
    inner_data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
}

#[pymethods]
impl App {
    /// Find an application by exact name.
    ///
    /// Polls the accessibility API until the app appears or `timeout`
    /// (in seconds) elapses. Defaults to the process-wide default timeout
    /// (5 seconds unless overridden via `set_default_timeout()` /
    /// `XA11Y_DEFAULT_TIMEOUT`) — pass `timeout=0` for a single attempt
    /// with no waiting. Only "not found" errors trigger a retry; other
    /// errors fail fast.
    #[staticmethod]
    #[pyo3(signature = (name, *, timeout=None, backend=None))]
    fn by_name(
        py: Python<'_>,
        name: &str,
        timeout: Option<f64>,
        backend: Option<&str>,
    ) -> PyResult<Self> {
        // Validate `timeout` before touching the provider so callers get a
        // crisp `ValueError` regardless of whether accessibility is set up.
        let timeout = effective_timeout(timeout)?;
        let provider = provider_for(py, backend)?;
        let app = py
            .detach(move || xa11y::App::by_name_with(provider, name, timeout))
            .map_err(to_py_err)?;
        Ok(Self::from_core(app))
    }

    /// Find an application by process ID.
    ///
    /// This is the supported way to *wait* for a freshly launched process to
    /// surface in the accessibility tree: the lookup polls until the app
    /// becomes reachable through the platform bridge or `timeout` (in
    /// seconds) elapses, covering the gap between the process starting and
    /// its accessibility registration completing (slow CI runners, toolkits
    /// that initialise accessibility lazily). There is no need to hand-roll
    /// a poll over `App.list()`.
    ///
    /// Where the platform supports it (macOS AX, Windows UIA), the lookup
    /// attaches to the process directly instead of filtering app
    /// enumeration, so an app whose window is still unnamed mid-startup is
    /// found as soon as the accessibility API can reach it.
    ///
    /// See [`by_name`] for `timeout` semantics.
    #[staticmethod]
    #[pyo3(signature = (pid, *, timeout=None, backend=None))]
    fn by_pid(
        py: Python<'_>,
        pid: u32,
        timeout: Option<f64>,
        backend: Option<&str>,
    ) -> PyResult<Self> {
        let timeout = effective_timeout(timeout)?;
        let provider = provider_for(py, backend)?;
        let app = py
            .detach(move || xa11y::App::by_pid_with(provider, pid, timeout))
            .map_err(to_py_err)?;
        Ok(Self::from_core(app))
    }

    /// Resolve the application that currently holds the system foreground.
    ///
    /// Queries the platform's foreground mechanism directly rather than
    /// enumerating and tagging by pid. The result is the foreground
    /// *process*'s ``Application`` node — one per process on every platform —
    /// not the exact window holding the focus; on Windows that is the
    /// synthesized node of the foreground process (the modal case, issues
    /// #304/#305), and this stays reliable when an app shows a modal dialog.
    /// To reach the exact foreground window, call ``windows()`` and pick the
    /// entry reporting ``active``. "Nothing focused" retries until `timeout`;
    /// see `by_name` for timeout semantics. The returned app has
    /// `is_foreground == True`.
    #[staticmethod]
    #[pyo3(signature = (*, timeout=None, backend=None))]
    fn foreground(py: Python<'_>, timeout: Option<f64>, backend: Option<&str>) -> PyResult<Self> {
        let timeout = effective_timeout(timeout)?;
        let provider = provider_for(py, backend)?;
        let app = py
            .detach(move || xa11y::App::foreground_with(provider, timeout))
            .map_err(to_py_err)?;
        Ok(Self::from_core(app))
    }

    /// List all running applications.
    ///
    /// Single enumeration, no polling. To wait for an app that is still
    /// starting up, use `by_pid` / `by_name` / `find` with a `timeout`
    /// instead of polling this in a loop.
    ///
    /// ``backend`` names the accessibility source to enumerate, as for
    /// ``by_name``; omitted, the environment default.
    #[staticmethod]
    #[pyo3(signature = (*, backend=None))]
    fn list(py: Python<'_>, backend: Option<&str>) -> PyResult<Vec<Self>> {
        let provider = provider_for(py, backend)?;
        let apps = py
            .detach(move || xa11y::App::list_with(provider))
            .map_err(to_py_err)?;
        Ok(apps.into_iter().map(Self::from_core).collect())
    }

    /// Find an application matching `predicate`.
    ///
    /// `predicate` is called with an `App` for each running application on
    /// every poll; the first for which it returns truthy is returned. Polls
    /// until a match appears or `timeout` (in seconds) elapses — see
    /// `by_name` for timeout semantics.
    ///
    /// A falsy return means "not this one, keep polling". If the predicate
    /// *raises*, the search aborts immediately and that exception propagates
    /// — it is not swallowed as "no match".
    ///
    /// ```python
    /// app = xa11y.App.find(
    ///     lambda a: a.pid == pid or a.name in ("my-app", "My App"),
    ///     timeout=30.0,
    /// )
    /// ```
    ///
    /// ``backend`` names the accessibility source, as for ``by_name``.
    #[staticmethod]
    #[pyo3(signature = (predicate, *, timeout=None, backend=None))]
    fn find(
        py: Python<'_>,
        predicate: Py<PyAny>,
        timeout: Option<f64>,
        backend: Option<&str>,
    ) -> PyResult<Self> {
        let timeout = effective_timeout(timeout)?;
        let provider = provider_for(py, backend)?;
        // The poll loop runs with the GIL released (tenet 5); the predicate
        // closure reacquires it per call. This mirrors `Locator.wait_until`.
        // Holding the GIL for the loop would freeze every other thread in the
        // consumer's process for the full timeout — and the loop *sleeps*
        // between polls (`poll_lookup` in xa11y-core), so it is not even doing
        // useful work while it blocks them.
        //
        // We route through `try_find_with` so a raised exception fails fast:
        // stash the real `PyErr` here and return an error from the closure
        // (which `poll_lookup` short-circuits on), then re-raise the original
        // Python exception below rather than coercing it to a misleading
        // "no match".
        //
        // A `Mutex` rather than a `RefCell`: the closure crosses
        // `detach`, which requires it to be `Send`, and `&RefCell` is
        // not. There is no contention — the predicate runs on this thread —
        // so the lock costs nothing.
        let pred_err: std::sync::Mutex<Option<PyErr>> = std::sync::Mutex::new(None);
        let result = py.detach(|| {
            xa11y::App::try_find_with(provider.clone(), timeout, |data| {
                Python::attach(|py| -> xa11y::Result<bool> {
                    let outcome: PyResult<bool> = (|| {
                        let app = Py::new(py, App::from_data(data, provider.clone()))?;
                        predicate.call1(py, (app,))?.bind(py).is_truthy()
                    })();
                    match outcome {
                        Ok(matched) => Ok(matched),
                        Err(e) => {
                            // Poisoning cannot lose anything that matters here:
                            // the stashed error is write-once and read once.
                            *pred_err.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                            Err(xa11y::Error::platform(-1, "find() predicate raised"))
                        }
                    }
                })
            })
        });
        let stashed = pred_err.into_inner().unwrap_or_else(|p| p.into_inner());
        match result {
            Ok(app) => Ok(Self::from_core(app)),
            // A stashed predicate error takes precedence — re-raise the exact
            // Python exception the predicate threw.
            Err(e) => Err(stashed.unwrap_or_else(|| to_py_err(e))),
        }
    }

    /// Whether this application is the foreground application.
    ///
    /// Named ``is_foreground`` because "focused" is reserved for element-level
    /// keyboard focus (``Element.focused``) elsewhere in the API; this is the
    /// foreground-*application* flag. Populated for apps obtained via
    /// ``App.list()`` and the predicate finders (``App.find()``). A
    /// point-in-time snapshot taken when the ``App`` was resolved.
    ///
    /// This identifies the foreground process, including all of its native
    /// registrations. Use ``App.foreground()`` to resolve that process, then
    /// inspect ``active`` on its ``windows()`` for the exact foreground window.
    #[getter]
    fn is_foreground(&self) -> bool {
        self.inner_data.states.foreground
    }

    /// Create a Locator scoped to this application's accessibility tree.
    fn locator(&self, selector: &str) -> Locator {
        Locator {
            inner: xa11y::Locator::new_for_app(
                self.provider.clone(),
                self.inner_data.clone(),
                selector,
            ),
        }
    }

    /// Subscribe to accessibility events from this application.
    ///
    /// ``kinds`` keeps only those event kinds (``["announcement",
    /// "focus_changed"]``); a kind this platform never sends raises
    /// :class:`UnsupportedError` at once rather than never arriving.
    /// ``buffer`` bounds the queue (default 4096 events, oldest dropped
    /// first; see ``Subscription.dropped``).
    #[pyo3(signature = (*, kinds=None, buffer=None))]
    fn subscribe(
        &self,
        py: Python<'_>,
        kinds: Option<Vec<String>>,
        buffer: Option<usize>,
    ) -> PyResult<Subscription> {
        let options = subscribe_options(kinds, buffer);
        let app = xa11y::App::from_data(self.provider.clone(), self.inner_data.clone());
        let sub = py
            .detach(move || app.subscribe_with(&options))
            .map_err(to_py_err)?;
        Ok(Subscription::new(sub, self.provider.clone()))
    }

    /// Get direct children (typically windows) of this application.
    fn children(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let provider = self.provider.clone();
        let data = self.inner_data.clone();
        let children = py
            .detach(move || xa11y::App::from_data(provider, data).children())
            .map_err(to_py_err)?;
        children
            .iter()
            .map(|c| make_py_element(py, c.data(), self.provider.clone()))
            .collect()
    }

    /// List the top-level windows of this application.
    ///
    /// Each call queries the provider; results are not cached. The windows
    /// are the application's top-level windows with role ``window`` or
    /// ``dialog``, in enumeration order. On Windows the application entry is
    /// a synthesized process node whose children are the process's top-level
    /// windows (main window plus modal dialogs). On Linux the answer is
    /// process-complete: ``App::windows_with`` merges the filtered children
    /// of every same-pid AT-SPI Application entry (an app that registers
    /// several entries reports its whole process), so the results need not
    /// be the direct children of this node and no single z-order spans them.
    /// Calling ``windows`` on a non-application element fails with
    /// ``ActionNotSupportedError``.
    fn windows(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let provider = self.provider.clone();
        let data = self.inner_data.clone();
        let windows = py
            .detach(move || xa11y::App::windows_with(provider, &data))
            .map_err(to_py_err)?;
        windows
            .iter()
            .map(|w| make_py_element(py, w.data(), w.provider().clone()))
            .collect()
    }

    /// Turn on the accessibility tree for the app's web content, then wait
    /// for that content to appear.
    ///
    /// Chromium and Electron build the accessibility tree for their web
    /// content only when a client asks for it. Until then a selector for an
    /// element on the page finds nothing. This makes that request; xa11y
    /// never makes it implicitly.
    ///
    /// On macOS it sets ``AXManualAccessibility`` (Electron) on the
    /// application element, raising ``AccessibilityNotEnabledError`` when the
    /// app neither accepts the write nor reads it back as set;
    /// relaunch such an app with ``--force-renderer-accessibility``. It
    /// never sets ``AXEnhancedUserInterface``. It does not check that the
    /// app is Chromium-based: an app that keeps the value counts as having
    /// taken the request, and the call then raises ``TimeoutError`` because
    /// no web content appears. The attribute stays set to true afterwards
    /// and is not restored. It then waits up to
    /// ``timeout`` seconds (default: the
    /// process-wide default timeout) until some ``web_area`` has a child,
    /// raising ``TimeoutError`` with a diagnosis otherwise. On Linux and
    /// Windows it raises ``UnsupportedError`` saying what to do
    /// instead: on Linux, launch the app with
    /// ``--force-renderer-accessibility``.
    #[pyo3(signature = (*, timeout=None))]
    fn enable_web_accessibility(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<()> {
        let timeout = effective_timeout(timeout)?;
        let app = xa11y::App::from_data(self.provider.clone(), self.inner_data.clone());
        py.detach(move || app.enable_web_accessibility(timeout))
            .map_err(to_py_err)
    }

    /// Get an :class:`Element` handle for the application root.
    ///
    /// Useful for invoking Element-level methods (``children()``,
    /// ``parent()``, etc.) without going through a locator.
    fn as_element(&self, py: Python<'_>) -> PyResult<Py<Element>> {
        make_py_element(py, &self.inner_data, self.provider.clone())
    }

    /// Capture this application's accessibility tree as a recursive dict snapshot.
    ///
    /// Each dict has keys ``role``, ``name``, ``value``, and ``children``
    /// (a list of dicts with the same shape). ``max_depth`` limits traversal:
    /// ``0`` = only the application node, ``1`` = application + direct
    /// children (typically windows), ``None`` = full subtree.
    ///
    /// Includes every native application registration belonging to the process.
    #[pyo3(signature = (max_depth=None))]
    fn tree(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<Py<PyAny>> {
        let app = xa11y::App::from_data(self.provider.clone(), self.inner_data.clone());
        let node = py.detach(move || app.tree(max_depth)).map_err(to_py_err)?;
        tree_node_to_py(py, &node)
    }

    /// Read the subtree into a bounded :class:`Capture`: every node read,
    /// pre-order, with which limits cut it. Read breadth-first, so when
    /// ``max_nodes`` cuts, the top of the tree is complete.
    ///
    /// ``max_depth`` stops at that depth (the root is 0); ``max_nodes``
    /// counts the root; ``detail`` adds ``"text"`` (full text within
    /// ``max_text_bytes`` in total), ``"formatting"`` (the text's formatting
    /// runs, at most ``max_runs`` in total; implies ``"text"``) and/or
    /// ``"relations"``; ``timeout`` (seconds) returns what was read when it
    /// runs out, with ``truncated.by_time``; cancelling ``cancel`` (a
    /// :class:`CancelToken`) from another thread does the same, with
    /// ``truncated.by_cancel``. Releases the GIL while it reads.
    ///
    /// The root is the application; its children are those of every native
    /// registration of the process, as in :meth:`children`.
    #[pyo3(signature = (*, max_depth=None, max_nodes=2000, max_text_bytes=65536, detail=None, timeout=None, max_runs=4096, cancel=None))]
    fn capture(
        &self,
        py: Python<'_>,
        max_depth: Option<usize>,
        max_nodes: usize,
        max_text_bytes: usize,
        detail: Option<Bound<'_, PyAny>>,
        timeout: Option<f64>,
        max_runs: usize,
        cancel: Option<PyRef<'_, capture::CancelToken>>,
    ) -> PyResult<capture::Capture> {
        let options = capture::parse_options(
            max_depth,
            max_nodes,
            max_text_bytes,
            detail.as_ref(),
            timeout,
            max_runs,
            cancel.as_deref(),
        )?;
        let app = xa11y::App::from_data(self.provider.clone(), self.inner_data.clone());
        let cap = py
            .detach(move || app.capture(&options))
            .map_err(to_py_err)?;
        capture::to_py(py, cap)
    }

    /// Render this application's accessibility tree as an indented string.
    ///
    /// Returns the string without printing it. Same depth semantics as
    /// ``tree()``. This is the primary inspection helper — call
    /// ``print(app.dump())`` to discover the role and name of every element
    /// in the app before writing selectors.
    ///
    /// For the same output from the shell, use ``xa11y tree --app NAME``.
    #[pyo3(signature = (max_depth=None))]
    fn dump(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<String> {
        let app = xa11y::App::from_data(self.provider.clone(), self.inner_data.clone());
        py.detach(move || app.dump(max_depth)).map_err(to_py_err)
    }

    fn __repr__(&self) -> String {
        match self.pid {
            Some(pid) => format!("App(name='{}', pid={})", self.name, pid),
            None => format!("App(name='{}')", self.name),
        }
    }

    fn __str__(&self) -> String {
        self.__repr__()
    }
}

impl App {
    fn from_core(app: xa11y::App) -> Self {
        Self {
            name: app.name.clone(),
            pid: app.pid,
            provider: app.provider().clone(),
            inner_data: app.data.clone(),
        }
    }

    /// Build a Python `App` view from raw element data — used to hand the
    /// `find` predicate an `App` (with `.name` / `.pid`) per candidate.
    fn from_data(data: &xa11y::ElementData, provider: Arc<dyn xa11y::Provider>) -> Self {
        Self {
            name: data.name.clone().unwrap_or_default(),
            pid: data.pid,
            provider,
            inner_data: data.clone(),
        }
    }
}

// ── ShellSurface ────────────────────────────────────────────────────────────

/// The `kind` spellings a caller may pass, named in the parse error.
///
/// Derived from `ShellSurfaceKind::ALL`, not written out: the enum is
/// `#[non_exhaustive]`, so a `match` here could not fail to compile when a
/// variant is added, and a hand-written list would go on naming eight kinds
/// out of nine in an error whose whole job is to say what is accepted.
/// Parsing itself goes through `from_snake_case`, the same way
/// `parse_button` / `parse_anchor` work.
fn shell_surface_kinds() -> &'static [&'static str] {
    static KINDS: std::sync::LazyLock<Vec<&'static str>> = std::sync::LazyLock::new(|| {
        xa11y::ShellSurfaceKind::ALL
            .iter()
            .map(|k| k.to_snake_case())
            .collect()
    });
    KINDS.as_slice()
}

/// Parse a snake_case shell-surface kind name.
///
/// Runs before the provider is resolved and before any OS call, per the
/// "parse arguments before the first OS call" convention: an unknown kind is
/// a `ValueError` whether or not accessibility is set up on the machine.
fn parse_shell_kind(name: &str) -> PyResult<xa11y::ShellSurfaceKind> {
    xa11y::ShellSurfaceKind::from_snake_case(name).ok_or_else(|| {
        PyValueError::new_err(format!(
            "unknown shell surface kind '{name}'; expected one of: {}",
            shell_surface_kinds().join(", ")
        ))
    })
}

/// One OS-owned shell surface — the taskbar, a desktop panel, the dock, the
/// menu bar, a process's status items, the desktop, or an open flyout.
///
/// `ShellSurface` is **not** an `Element`. It represents the surface as a
/// whole and provides a `locator()` to search its accessibility tree, exactly
/// as `App` does for an application.
#[pyclass(frozen)]
struct ShellSurface {
    #[pyo3(get)]
    kind: String,
    #[pyo3(get)]
    name: String,
    #[pyo3(get)]
    pid: Option<u32>,
    inner_data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
}

#[pymethods]
impl ShellSurface {
    /// List the OS shell surfaces currently on screen.
    ///
    /// Single enumeration, no polling. The listing is live: ``flyout``
    /// surfaces appear only while they are open, and enumerating never opens,
    /// closes, focuses, or presses anything. A platform with no surface of a
    /// given kind simply returns none — that is honest scope, not a failure.
    #[staticmethod]
    fn list(py: Python<'_>) -> PyResult<Vec<Self>> {
        let provider = get_provider()?;
        Self::list_impl(py, provider)
    }

    /// Wait for exactly one shell surface of `kind`.
    ///
    /// `kind` is the snake_case name of the surface kind: `"menu_bar"`,
    /// `"status_items"`, `"taskbar"`, `"panel"`, `"dock"`, `"desktop"`,
    /// `"flyout"`, `"unknown"`. An unknown name raises `ValueError` before
    /// the accessibility API is touched.
    ///
    /// Polls until a single surface of that kind exists or `timeout` (in
    /// seconds) elapses; see `App.by_name` for `timeout` semantics
    /// (`None` = the process-wide default, `0` = a single attempt with no
    /// waiting). The wait is what makes the Windows overflow workflow a
    /// one-liner: press the taskbar's "Show Hidden Icons" button, then wait
    /// for the flyout to materialise.
    ///
    /// Raises `SelectorNotMatchedError` when no surface of that kind is
    /// present *and* when several are — ambiguity is refused rather than
    /// first-matched, with the candidates on the exception's `candidates`
    /// attribute so the caller can disambiguate via `list()` and a pid.
    #[staticmethod]
    #[pyo3(signature = (kind, *, timeout=None))]
    fn by_kind(py: Python<'_>, kind: &str, timeout: Option<f64>) -> PyResult<Self> {
        // Both arguments are validated before the provider is resolved, so a
        // bad kind or timeout is a crisp `ValueError` regardless of whether
        // accessibility is set up.
        let kind = parse_shell_kind(kind)?;
        let timeout = effective_timeout(timeout)?;
        let provider = get_provider()?;
        Self::by_kind_impl(py, provider, kind, timeout)
    }

    /// Create a Locator scoped to this surface's accessibility tree.
    fn locator(&self, selector: &str) -> Locator {
        Locator {
            inner: xa11y::Locator::new(
                self.provider.clone(),
                Some(self.inner_data.clone()),
                selector,
            ),
        }
    }

    /// Get direct children of the surface root.
    fn children(&self, py: Python<'_>) -> PyResult<Vec<Py<Element>>> {
        let provider = self.provider.clone();
        let data = self.inner_data.clone();
        let children = py
            .detach(move || provider.get_children(Some(&data)))
            .map_err(to_py_err)?;
        children
            .iter()
            .map(|c| make_py_element(py, c, self.provider.clone()))
            .collect()
    }

    /// Get an :class:`Element` handle for the surface root.
    ///
    /// Useful for invoking Element-level methods (``children()``,
    /// ``parent()``, etc.) without going through a locator.
    fn as_element(&self, py: Python<'_>) -> PyResult<Py<Element>> {
        make_py_element(py, &self.inner_data, self.provider.clone())
    }

    /// Capture this surface's accessibility tree as a recursive dict snapshot.
    ///
    /// Each dict has keys ``role``, ``name``, ``value``, and ``children``
    /// (a list of dicts with the same shape). ``max_depth`` limits traversal:
    /// ``0`` = only the surface root, ``1`` = root + direct children,
    /// ``None`` = full subtree.
    ///
    /// Equivalent to ``Element.tree(...)`` on the surface's root element.
    #[pyo3(signature = (max_depth=None))]
    fn tree(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<Py<PyAny>> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let node = py
            .detach(move || element.tree(max_depth))
            .map_err(to_py_err)?;
        tree_node_to_py(py, &node)
    }

    /// Read the subtree into a bounded :class:`Capture`: every node read,
    /// pre-order, with which limits cut it. Read breadth-first, so when
    /// ``max_nodes`` cuts, the top of the tree is complete.
    ///
    /// ``max_depth`` stops at that depth (the root is 0); ``max_nodes``
    /// counts the root; ``detail`` adds ``"text"`` (full text within
    /// ``max_text_bytes`` in total), ``"formatting"`` (the text's formatting
    /// runs, at most ``max_runs`` in total; implies ``"text"``) and/or
    /// ``"relations"``; ``timeout`` (seconds) returns what was read when it
    /// runs out, with ``truncated.by_time``; cancelling ``cancel`` (a
    /// :class:`CancelToken`) from another thread does the same, with
    /// ``truncated.by_cancel``. Releases the GIL while it reads.
    #[pyo3(signature = (*, max_depth=None, max_nodes=2000, max_text_bytes=65536, detail=None, timeout=None, max_runs=4096, cancel=None))]
    fn capture(
        &self,
        py: Python<'_>,
        max_depth: Option<usize>,
        max_nodes: usize,
        max_text_bytes: usize,
        detail: Option<Bound<'_, PyAny>>,
        timeout: Option<f64>,
        max_runs: usize,
        cancel: Option<PyRef<'_, capture::CancelToken>>,
    ) -> PyResult<capture::Capture> {
        let options = capture::parse_options(
            max_depth,
            max_nodes,
            max_text_bytes,
            detail.as_ref(),
            timeout,
            max_runs,
            cancel.as_deref(),
        )?;
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        let cap = py
            .detach(move || element.capture(&options))
            .map_err(to_py_err)?;
        capture::to_py(py, cap)
    }

    /// Render this surface's accessibility tree as an indented string.
    ///
    /// Returns the string without printing it. Same depth semantics as
    /// ``tree()``. This is the primary inspection helper — call
    /// ``print(surface.dump())`` to discover the role and name of every
    /// element in the surface before writing selectors.
    #[pyo3(signature = (max_depth=None))]
    fn dump(&self, py: Python<'_>, max_depth: Option<usize>) -> PyResult<String> {
        let element = xa11y::Element::new(self.inner_data.clone(), self.provider.clone());
        py.detach(move || element.dump(max_depth))
            .map_err(to_py_err)
    }

    fn __repr__(&self) -> String {
        match self.pid {
            Some(pid) => format!(
                "ShellSurface(kind='{}', name='{}', pid={})",
                self.kind, self.name, pid
            ),
            None => format!("ShellSurface(kind='{}', name='{}')", self.kind, self.name),
        }
    }

    fn __str__(&self) -> String {
        self.__repr__()
    }
}

impl ShellSurface {
    fn from_core(surface: &xa11y::ShellSurface, provider: Arc<dyn xa11y::Provider>) -> Self {
        Self {
            kind: surface.kind.to_snake_case().to_string(),
            name: surface.name.clone(),
            pid: surface.pid,
            inner_data: surface.data.clone(),
            provider,
        }
    }

    /// Enumeration against an explicit provider. `list` supplies the platform
    /// singleton; the mock-backed test helper supplies the mock, so both go
    /// through the same GIL-release and error-mapping path.
    fn list_impl(py: Python<'_>, provider: Arc<dyn xa11y::Provider>) -> PyResult<Vec<Self>> {
        let enumerating = provider.clone();
        // Enumeration blocks — on macOS it fans out over every running process
        // — so it runs with the GIL released (tenet 5).
        let surfaces = py
            .detach(move || xa11y::ShellSurface::list_with(enumerating))
            .map_err(to_py_err)?;
        Ok(surfaces
            .iter()
            .map(|s| Self::from_core(s, provider.clone()))
            .collect())
    }

    /// Lookup against an explicit provider, with `kind` and `timeout` already
    /// parsed by the caller (parse-before-OS-call).
    fn by_kind_impl(
        py: Python<'_>,
        provider: Arc<dyn xa11y::Provider>,
        kind: xa11y::ShellSurfaceKind,
        timeout: Duration,
    ) -> PyResult<Self> {
        let polling = provider.clone();
        // The poll loop sleeps between attempts; holding the GIL across it
        // would freeze every other thread in the process for the whole
        // timeout (tenet 5).
        let surface = py
            .detach(move || xa11y::ShellSurface::by_kind_with(polling, kind, timeout))
            .map_err(to_py_err)?;
        Ok(Self::from_core(&surface, provider))
    }
}

// ── Input simulation ────────────────────────────────────────────────────────
//
// The worked example for "Binding Shape Conventions" in AGENTS.md: core's
// `click_with` / `drag_with` folded into keyword-only arguments of `click` /
// `drag`, enum values as identically-spelled snake_case strings in both
// bindings, durations in seconds on the Python side, every argument parsed
// before an OS event is posted, and each OS call inside `detach`.
// Read that section before adding a method here.

/// Input-simulation façade. Constructed via [`input_sim()`][input_sim_fn].
///
/// Methods accept targets as either a `(x, y)` tuple or an `Element` (uses
/// centre bounds). `Key` values are Python strings — see [`_parse_key`] for
/// the grammar; short version: printable characters are literal
/// (`"a"`, `"7"`, `";"`), named keys use their Pascal name (`"Enter"`,
/// `"ArrowUp"`, `"F5"`), modifiers are `"Shift"`, `"Ctrl"`, `"Alt"`, `"Meta"`.
/// Mouse buttons are `"left"`, `"right"`, `"middle"`.
///
/// Built-in backends reject points outside all active displays before sending
/// input (Wayland checks the compositor's logical output layout, or the
/// `XA11Y_SCREEN_WIDTH` / `XA11Y_SCREEN_HEIGHT` override). This checks screen
/// membership, not visibility or hit testing. The refusal is an
/// `InvalidActionDataError` whose `pointer_target` contains the point, checked
/// coordinate space, displays, and element bounds/anchor.
/// Both drag endpoints are checked before the gesture. Captured moves while this
/// simulator holds a button, and releases, remain possible; explicit clicks and
/// scrolls still require an on-display target.
#[pyclass]
struct InputSim {
    inner: xa11y::InputSim,
}

#[pymethods]
impl InputSim {
    /// Click at `target`.
    ///
    /// The keyword arguments are core's `ClickOptions`: `button` selects the
    /// mouse button, `count` repeats the click (2 = double-click), `held`
    /// lists keys held down for the duration, and `anchor` picks the point
    /// inside an `Element`'s bounds. `anchor` is ignored when `target` is a
    /// raw `(x, y)` tuple.
    ///
    /// On a Linux Wayland session an `Element` target raises
    /// `UnsupportedError`: Wayland clients do
    /// not know their global position, so accessibility bounds are not screen
    /// coordinates. Use a semantic action (`press`, `focus`) or pass a raw
    /// `(x, y)`.
    #[pyo3(signature = (target, *, button="left", count=1, held=None, anchor=None))]
    fn click(
        &self,
        py: Python<'_>,
        target: Bound<'_, PyAny>,
        button: &str,
        count: u32,
        held: Option<Vec<String>>,
        anchor: Option<Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let pt = parse_target_anchored(&self.inner, &target, parse_anchor(anchor.as_ref())?)?;
        let opts = xa11y::ClickOptions::new()
            .button(parse_button(button)?)
            .count(count)
            .held(parse_keys(held)?);
        py.detach(move || {
            self.inner
                .mouse()
                .click_with(xa11y::ClickTarget::Point(pt.point), opts)
                .map_err(|error| xa11y::input::enrich_pointer_error(error, pt.bounds, pt.anchor))
        })
        .map_err(to_py_err)
    }

    /// Left double-click at `target`.
    fn double_click(&self, py: Python<'_>, target: Bound<'_, PyAny>) -> PyResult<()> {
        let pt = parse_target(&self.inner, &target)?;
        py.detach(move || self.inner.mouse().double_click(pt))
            .map_err(to_py_err)
    }

    /// Right-click at `target`.
    fn right_click(&self, py: Python<'_>, target: Bound<'_, PyAny>) -> PyResult<()> {
        let pt = parse_target(&self.inner, &target)?;
        py.detach(move || self.inner.mouse().right_click(pt))
            .map_err(to_py_err)
    }

    /// Move the pointer to `target` without pressing any button.
    fn move_to(&self, py: Python<'_>, target: Bound<'_, PyAny>) -> PyResult<()> {
        let pt = parse_target(&self.inner, &target)?;
        py.detach(move || self.inner.mouse().move_to(pt))
            .map_err(to_py_err)
    }

    /// Press a mouse button at the current pointer location, without
    /// releasing it. Pair with `mouse_up()`; for a whole click use `click()`.
    ///
    /// Takes no target: the button is pressed wherever the pointer already
    /// is, matching the OS primitive. Call `move_to()` first to position it.
    #[pyo3(signature = (button="left"))]
    fn mouse_down(&self, py: Python<'_>, button: &str) -> PyResult<()> {
        let b = parse_button(button)?;
        py.detach(move || self.inner.mouse().down(b))
            .map_err(to_py_err)
    }

    /// Release a mouse button at the current pointer location.
    #[pyo3(signature = (button="left"))]
    fn mouse_up(&self, py: Python<'_>, button: &str) -> PyResult<()> {
        let b = parse_button(button)?;
        py.detach(move || self.inner.mouse().up(b))
            .map_err(to_py_err)
    }

    /// Drag from `start` to `end`.
    ///
    /// The keyword arguments are core's `DragOptions`: `button` selects the
    /// button held during the drag, `held` lists keys held for its duration,
    /// and `duration` is the time spent moving the pointer from start to end,
    /// **in seconds** (the unit every other Python timing argument uses). On
    /// macOS the drag also holds 200 ms after press and 500 ms before release.
    #[pyo3(signature = (start, end, *, button="left", held=None, duration=0.15))]
    fn drag(
        &self,
        py: Python<'_>,
        start: Bound<'_, PyAny>,
        end: Bound<'_, PyAny>,
        button: &str,
        held: Option<Vec<String>>,
        duration: f64,
    ) -> PyResult<()> {
        let from = parse_target(&self.inner, &start)?;
        let to = parse_target(&self.inner, &end)?;
        let opts = xa11y::DragOptions::new()
            .button(parse_button(button)?)
            .held(parse_keys(held)?)
            .duration(parse_duration(duration)?);
        py.detach(move || self.inner.mouse().drag_with(from, to, opts))
            .map_err(to_py_err)
    }

    /// Scroll at `target`, in wheel ticks. Positive `dy` scrolls down, toward
    /// the end of the content; positive `dx` scrolls right.
    #[pyo3(signature = (target, dx=0, dy=0))]
    fn scroll(&self, py: Python<'_>, target: Bound<'_, PyAny>, dx: i32, dy: i32) -> PyResult<()> {
        let pt = parse_target(&self.inner, &target)?;
        py.detach(move || {
            self.inner
                .mouse()
                .scroll(pt, xa11y::ScrollDelta::new(dx, dy))
        })
        .map_err(to_py_err)
    }

    /// Tap a key (press + release). See the class docstring for key names.
    fn press(&self, py: Python<'_>, key: &str) -> PyResult<()> {
        let k = parse_key(key)?;
        py.detach(move || self.inner.keyboard().press(k))
            .map_err(to_py_err)
    }

    /// Tap `key` while `held` (list of key names) are held.
    #[pyo3(signature = (key, held=Vec::new()))]
    fn chord(&self, py: Python<'_>, key: &str, held: Vec<String>) -> PyResult<()> {
        let k = parse_key(key)?;
        let held: Vec<_> = held.iter().map(|s| parse_key(s)).collect::<PyResult<_>>()?;
        py.detach(move || self.inner.keyboard().chord(k, &held))
            .map_err(to_py_err)
    }

    /// Press `key` without releasing it. Pair with `key_up()`.
    ///
    /// For a whole tap use `press()`; to hold modifiers around one tap use
    /// `chord()`. This is the primitive for sequences neither expresses, such
    /// as holding a key across several other actions.
    fn key_down(&self, py: Python<'_>, key: &str) -> PyResult<()> {
        let k = parse_key(key)?;
        py.detach(move || self.inner.keyboard().down(k))
            .map_err(to_py_err)
    }

    /// Release a key previously pressed with `key_down()`.
    fn key_up(&self, py: Python<'_>, key: &str) -> PyResult<()> {
        let k = parse_key(key)?;
        py.detach(move || self.inner.keyboard().up(k))
            .map_err(to_py_err)
    }

    /// Type literal text into the currently focused control.
    ///
    /// ``"\r\n"``, ``"\r"`` and ``"\n"`` each type one Return/Enter
    /// keypress, so in a single-line field this may activate the default
    /// button. ``"\t"`` types the Tab key, which can move focus to the next
    /// control.
    ///
    /// Raises ``InvalidActionDataError``, typing nothing, while a modifier
    /// pressed with :meth:`key_down` is still held: release it with
    /// :meth:`key_up` first, or use :meth:`chord` for a shortcut.
    fn type_text(&self, py: Python<'_>, text: &str) -> PyResult<()> {
        py.detach(move || self.inner.keyboard().type_text(text))
            .map_err(to_py_err)
    }
}

/// Convert a Python target (`(int, int)` tuple or `Element`) to an
/// [`xa11y::Point`]. Keeps the target-resolution cost explicit at the call
/// site, matching the Rust [`IntoPoint`] contract.
#[derive(Clone, Copy)]
struct ParsedPointerTarget {
    point: xa11y::Point,
    bounds: Option<xa11y::Rect>,
    anchor: xa11y::Anchor,
}

impl xa11y::IntoPoint for ParsedPointerTarget {
    fn into_point(self) -> xa11y::Result<xa11y::Point> {
        Ok(self.point)
    }

    fn is_element_target(&self) -> bool {
        self.bounds.is_some()
    }

    fn element_bounds(&self) -> Option<xa11y::Rect> {
        self.bounds
    }
}

fn parse_target(sim: &xa11y::InputSim, target: &Bound<'_, PyAny>) -> PyResult<ParsedPointerTarget> {
    parse_target_anchored(sim, target, xa11y::Anchor::Center)
}

/// [`parse_target`] with an explicit anchor for `Element` targets.
///
/// `anchor` is ignored for raw points, matching core's
/// `ClickTarget::Point` arm.
///
/// Element targets go through core's `Mouse::point_for_bounds`, which refuses
/// them on backends whose accessibility bounds are not screen coordinates
/// (Wayland, issue #495) — the same check core applies to its own `Element`
/// targets. That check is not an OS call, so parsing still finishes before
/// the first event is posted.
fn parse_target_anchored(
    sim: &xa11y::InputSim,
    target: &Bound<'_, PyAny>,
    anchor: xa11y::Anchor,
) -> PyResult<ParsedPointerTarget> {
    if let Ok(el) = target.cast::<Element>() {
        let element = el.borrow();
        // The bounds go in as an `Option`: core checks the capability
        // first, so a Wayland refusal wins over "no bounds", and a missing
        // rect is core's own `NoElementBounds`.
        let bounds = element
            .bounds_data
            .map(|(x, y, width, height)| xa11y::Rect {
                x,
                y,
                width,
                height,
            });
        let point = sim
            .mouse()
            .point_for_bounds(bounds, anchor)
            .map_err(to_py_err)?;
        return Ok(ParsedPointerTarget {
            point,
            bounds,
            anchor,
        });
    }
    let (x, y): (f64, f64) = target.extract().map_err(|_| {
        PyTypeError::new_err("expected a numeric (x, y) tuple or Element for target")
    })?;
    Ok(ParsedPointerTarget {
        point: xa11y::Point::try_from_f64(x, y).map_err(to_py_err)?,
        bounds: None,
        anchor: xa11y::Anchor::Center,
    })
}

/// Parse an anchor: one of the named corners/centre as a string, or a
/// `(dx, dy)` tuple for a pixel offset from the element's top-left.
///
/// The strings are identical in the JS binding — like key names and mouse
/// buttons, input-layer string values are shared across bindings rather than
/// spelled per-language.
fn parse_anchor(anchor: Option<&Bound<'_, PyAny>>) -> PyResult<xa11y::Anchor> {
    let Some(anchor) = anchor else {
        return Ok(xa11y::Anchor::Center);
    };
    if let Ok(name) = anchor.extract::<String>() {
        return match name.as_str() {
            "center" => Ok(xa11y::Anchor::Center),
            "top_left" => Ok(xa11y::Anchor::TopLeft),
            "top_right" => Ok(xa11y::Anchor::TopRight),
            "bottom_left" => Ok(xa11y::Anchor::BottomLeft),
            "bottom_right" => Ok(xa11y::Anchor::BottomRight),
            other => Err(PyValueError::new_err(format!(
                "Unknown anchor: {other}. Expected \"center\", \"top_left\", \
                 \"top_right\", \"bottom_left\", \"bottom_right\", or a (dx, dy) tuple"
            ))),
        };
    }
    let (dx, dy): (i32, i32) = anchor.extract().map_err(|_| {
        PyTypeError::new_err(
            "expected an anchor name (\"center\", \"top_left\", \"top_right\", \
             \"bottom_left\", \"bottom_right\") or an (dx, dy) offset tuple",
        )
    })?;
    Ok(xa11y::Anchor::Offset { dx, dy })
}

/// Parse a mouse-button name into an [`xa11y::MouseButton`].
fn parse_button(name: &str) -> PyResult<xa11y::MouseButton> {
    match name {
        "left" => Ok(xa11y::MouseButton::Left),
        "right" => Ok(xa11y::MouseButton::Right),
        "middle" => Ok(xa11y::MouseButton::Middle),
        other => Err(PyValueError::new_err(format!(
            "Unknown mouse button: {other}. Expected \"left\", \"right\", or \"middle\""
        ))),
    }
}

/// Parse an optional list of key names, defaulting to "none held".
fn parse_keys(keys: Option<Vec<String>>) -> PyResult<Vec<xa11y::Key>> {
    keys.unwrap_or_default()
        .iter()
        .map(|s| parse_key(s))
        .collect()
}

/// Convert a seconds float into a [`Duration`], rejecting values it cannot
/// represent rather than panicking inside `Duration::from_secs_f64`.
fn parse_duration(seconds: f64) -> PyResult<std::time::Duration> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(PyValueError::new_err(format!(
            "duration must be a non-negative, finite number of seconds, got {seconds}"
        )));
    }
    Ok(std::time::Duration::from_secs_f64(seconds))
}

/// Parse a key-name string into an [`xa11y::Key`]. Accepts:
/// single chars (`"a"`, `"7"`), named modifiers (`"Shift"`, `"Ctrl"`,
/// `"Alt"`, `"Meta"`), named keys (`"Enter"`, `"Tab"`, `"Escape"`,
/// `"Backspace"`, `"Space"`, `"Delete"`, `"Insert"`, `"Home"`, `"End"`,
/// `"PageUp"`, `"PageDown"`, `"ArrowUp/Down/Left/Right"`), and function
/// keys `"F1"` through `"F24"`.
fn parse_key(name: &str) -> PyResult<xa11y::Key> {
    let k = match name {
        "Shift" => xa11y::Key::Shift,
        "Ctrl" | "Control" => xa11y::Key::Ctrl,
        "Alt" | "Option" => xa11y::Key::Alt,
        "Meta" | "Cmd" | "Command" | "Super" | "Win" => xa11y::Key::Meta,
        "Enter" | "Return" => xa11y::Key::Enter,
        "Escape" | "Esc" => xa11y::Key::Escape,
        "Backspace" => xa11y::Key::Backspace,
        "Tab" => xa11y::Key::Tab,
        "Space" => xa11y::Key::Space,
        "Delete" => xa11y::Key::Delete,
        "Insert" => xa11y::Key::Insert,
        "ArrowUp" | "Up" => xa11y::Key::ArrowUp,
        "ArrowDown" | "Down" => xa11y::Key::ArrowDown,
        "ArrowLeft" | "Left" => xa11y::Key::ArrowLeft,
        "ArrowRight" | "Right" => xa11y::Key::ArrowRight,
        "Home" => xa11y::Key::Home,
        "End" => xa11y::Key::End,
        "PageUp" => xa11y::Key::PageUp,
        "PageDown" => xa11y::Key::PageDown,
        s if s.starts_with('F') && s.len() >= 2 && s[1..].chars().all(|c| c.is_ascii_digit()) => {
            let n: u8 = s[1..]
                .parse()
                .map_err(|_| PyValueError::new_err(format!("Invalid function key: {s}")))?;
            xa11y::Key::F(n)
        }
        s if s.chars().count() == 1 => xa11y::Key::Char(s.chars().next().unwrap()),
        _ => return Err(PyValueError::new_err(format!("Unknown key name: {name}"))),
    };
    Ok(k)
}

/// Construct an [`InputSim`] backed by the platform's native input path.
#[pyfunction]
fn input_sim() -> PyResult<InputSim> {
    let sim = xa11y::input_sim().map_err(to_py_err)?;
    Ok(InputSim { inner: sim })
}

// ── Screenshot ──────────────────────────────────────────────────────────────

/// One drawn annotation box: the tag in the image, and the element it came
/// from.
///
/// `bounds` is in desktop coordinates — the same space as
/// `Element.bounds`, not the capture's pixel space. `color` is the RGB triple
/// the box was drawn in, for correlating a box with its entry by eye.
#[pyclass(frozen, from_py_object)]
#[derive(Clone)]
struct LegendEntry {
    /// What is drawn in the box — ``"B7"``.
    #[pyo3(get)]
    tag: String,
    /// 1-based, matching the position of this element's locator in
    /// ``annotate=``.
    #[pyo3(get)]
    group: usize,
    /// 1-based, and exactly the ``:nth(n)`` argument in `selector`.
    #[pyo3(get)]
    nth: usize,
    /// A selector usable as-is against the same scope the group had.
    #[pyo3(get)]
    selector: String,
    /// The element's role, snake_case as everywhere else.
    #[pyo3(get)]
    role: String,
    /// The element's accessible name, when it has one.
    #[pyo3(get)]
    name: Option<String>,
    /// The element's bounds in desktop coordinates (physical pixels on Windows).
    #[pyo3(get)]
    bounds: Rect,
    /// The box colour as an ``(r, g, b)`` tuple.
    #[pyo3(get)]
    color: (u8, u8, u8),
}

#[pymethods]
impl LegendEntry {
    fn __repr__(&self) -> String {
        format!(
            "LegendEntry(tag={:?}, group={}, nth={}, selector={:?}, role={:?}, name={:?})",
            self.tag, self.group, self.nth, self.selector, self.role, self.name,
        )
    }
}

impl LegendEntry {
    fn from_core(entry: xa11y::LegendEntry) -> Self {
        let [r, g, b] = entry.color;
        Self {
            tag: entry.tag,
            group: entry.group,
            nth: entry.nth,
            selector: entry.selector,
            role: entry.role,
            name: entry.name,
            bounds: Rect {
                x: entry.bounds.x,
                y: entry.bounds.y,
                width: entry.bounds.width,
                height: entry.bounds.height,
            },
            color: (r, g, b),
        }
    }
}

/// An element that matched an ``annotate=`` selector but is not in the image.
///
/// Reported rather than dropped: a legend that disagreed with the picture,
/// with no way to find out why, is what this exists to prevent.
#[pyclass(frozen, from_py_object)]
#[derive(Clone)]
struct Omission {
    /// The selector that would reach this element.
    #[pyo3(get)]
    selector: String,
    /// The element's role, snake_case.
    #[pyo3(get)]
    role: String,
    /// The element's accessible name, when it has one.
    #[pyo3(get)]
    name: Option<String>,
    /// Why it could not be drawn: ``"no_bounds"``, ``"zero_area"`` or
    /// ``"outside_capture"``.
    #[pyo3(get)]
    reason: String,
}

#[pymethods]
impl Omission {
    fn __repr__(&self) -> String {
        format!(
            "Omission(selector={:?}, role={:?}, name={:?}, reason={:?})",
            self.selector, self.role, self.name, self.reason
        )
    }
}

impl Omission {
    fn from_core(omission: xa11y::Omission) -> Self {
        Self {
            selector: omission.selector,
            role: omission.role,
            name: omission.name,
            // `as_str` is core's own exhaustive match, so a new reason cannot
            // reach Python as a name this binding invented.
            reason: omission.reason.as_str().to_string(),
        }
    }
}

/// A captured image: raw RGBA8 pixels plus dimensions and scale.
///
/// `width` and `height` are pixels in the returned image. `scale` is a
/// compatibility hint for simple single-display captures; use the explicit
/// coordinate conversion methods for mixed-DPI, cropped, or resized images.
/// `pixels` length is `width * height * 4` (RGBA).
///
/// `legend`, `omitted` and `truncated` describe what `annotate=` drew. They
/// are `[]`, `[]` and `0` on an unannotated capture, so consumers need no
/// version check.
#[pyclass(frozen)]
struct Screenshot {
    #[pyo3(get)]
    width: u32,
    #[pyo3(get)]
    height: u32,
    #[pyo3(get)]
    scale: f32,
    /// One entry per drawn box, in group order and then match order.
    #[pyo3(get)]
    legend: Vec<LegendEntry>,
    /// Elements that matched an ``annotate=`` selector but could not be drawn.
    #[pyo3(get)]
    omitted: Vec<Omission>,
    /// How many matched elements were not described at all because the
    /// annotation cap was reached. ``0`` when the cap did not bite.
    #[pyo3(get)]
    truncated: usize,
    inner: xa11y::Screenshot,
}

impl Screenshot {
    /// Wrap a plain capture — no annotations were requested.
    fn plain(shot: xa11y::Screenshot) -> Self {
        Self {
            width: shot.width,
            height: shot.height,
            scale: shot.scale,
            legend: Vec::new(),
            omitted: Vec::new(),
            truncated: 0,
            inner: shot,
        }
    }

    /// Wrap an annotated capture together with its legend.
    fn annotated(result: xa11y::Annotated) -> Self {
        let shot = result.screenshot;
        Self {
            width: shot.width,
            height: shot.height,
            scale: shot.scale,
            legend: result
                .legend
                .into_iter()
                .map(LegendEntry::from_core)
                .collect(),
            omitted: result
                .omitted
                .into_iter()
                .map(Omission::from_core)
                .collect(),
            truncated: result.truncated,
            inner: shot,
        }
    }
}

#[pymethods]
impl Screenshot {
    /// Pixel-aligned desktop bounds for a region capture, absent for full captures.
    #[getter]
    fn effective_region(&self) -> Option<(f64, f64, f64, f64)> {
        self.inner
            .effective_region()
            .map(|r| (r.x, r.y, r.width, r.height))
    }

    /// Whether desktop/image coordinate conversion metadata is available.
    #[getter]
    fn mapping_available(&self) -> bool {
        self.inner.mapping_available()
    }

    /// Convert a desktop point to an image pixel.
    fn desktop_to_image(&self, x: f64, y: f64) -> PyResult<(i32, i32)> {
        let point = self.inner.desktop_to_image((x, y)).map_err(to_py_err)?;
        Ok((point.x, point.y))
    }

    /// Convert an image pixel to a desktop point suitable for input.
    fn image_to_desktop(&self, x: f64, y: f64) -> PyResult<(i32, i32)> {
        let point = self.inner.image_to_desktop((x, y)).map_err(to_py_err)?;
        Ok((point.x, point.y))
    }

    /// Convert a desktop rectangle to one or more image rectangles.
    fn desktop_rect_to_image(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> PyResult<Vec<Rect>> {
        self.inner
            .desktop_rect_to_image(
                xa11y::CaptureRegion::new(x, y, width, height).map_err(to_py_err)?,
            )
            .map(|rects| {
                rects
                    .into_iter()
                    .map(|rect| Rect {
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                    })
                    .collect()
            })
            .map_err(to_py_err)
    }

    /// Crop by image pixels and preserve coordinate mapping metadata.
    fn crop(&self, x: f64, y: f64, width: f64, height: f64) -> PyResult<Self> {
        self.inner
            .crop(xa11y::CaptureRegion::new(x, y, width, height).map_err(to_py_err)?)
            .map(Self::plain)
            .map_err(to_py_err)
    }

    /// Resize image pixels and scale coordinate mapping metadata with them.
    fn resize(&self, width: u32, height: u32) -> PyResult<Self> {
        self.inner
            .resize(width, height)
            .map(Self::plain)
            .map_err(to_py_err)
    }

    /// Raw RGBA8 pixel bytes (`width * height * 4`).
    #[getter]
    fn pixels<'py>(&self, py: Python<'py>) -> Bound<'py, pyo3::types::PyBytes> {
        pyo3::types::PyBytes::new(py, &self.inner.pixels)
    }

    /// Encode as PNG and return the bytes.
    fn to_png<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyBytes>> {
        let bytes = self.inner.to_png().map_err(to_py_err)?;
        Ok(pyo3::types::PyBytes::new(py, &bytes))
    }

    /// Encode as PNG and write to `path`.
    fn save_png(&self, path: std::path::PathBuf) -> PyResult<()> {
        self.inner.save_png(&path).map_err(to_py_err)
    }

    fn __repr__(&self) -> String {
        format!(
            "Screenshot(width={}, height={}, scale={})",
            self.width, self.height, self.scale,
        )
    }
}

/// Parse one `annotate=` entry into a Locator.
///
/// A `Locator` brings its own scope, which is what every legend entry's
/// `<selector>:nth(n)` resolves against. A bare `str` builds a rootless
/// locator exactly as `xa11y.locator(s)` does, and `screenshot_annotated`
/// refuses those: a rootless search runs once per application and
/// concatenates, so its `:nth` counts within one application while the legend
/// counts across all of them, and an entry would name a different element than
/// the box beside it. The refusal happens in core, before any tree read or
/// capture, and its message names the fix (`app.locator(...)`).
///
/// Runs before any capture, so a bad argument costs no pixels (AGENTS.md,
/// "Parse arguments before the first OS call").
fn parse_annotate_group(item: &Bound<'_, PyAny>) -> PyResult<xa11y::Locator> {
    if let Ok(locator) = item.extract::<PyRef<'_, Locator>>() {
        return Ok(locator.inner.clone());
    }
    if let Ok(selector) = item.extract::<String>() {
        return Ok(xa11y::Locator::new(get_provider()?, None, &selector));
    }
    Err(PyTypeError::new_err(format!(
        "screenshot(annotate=...): each entry must be a Locator or a selector \
         string, got {}",
        item.get_type().name()?,
    )))
}

/// Capture pixels from the screen.
///
/// With no arguments, captures the full primary display. Pass `element=` to
/// capture the pixels under an element's current bounds, or `region=(x, y,
/// width, height)` to capture an explicit rectangle in desktop
/// coordinates.
///
/// `annotate=` draws a numbered box over every element each locator matches
/// and fills in `legend` / `omitted` / `truncated` on the result. Each entry
/// is one group, with its own colour and tag letter, and must be a `Locator`
/// scoped to an application — `app.locator("button")`. Cropping and
/// annotating are independent: annotations outside the captured area land in
/// `omitted` rather than being clamped to an edge.
///
/// Raises `ValueError` if both `element` and `region` are given, `TypeError`
/// for an `annotate=` entry that is neither a Locator nor a string, and
/// `InvalidSelectorError` for a rootless group (a bare selector string, or
/// `xa11y.locator(...)`) — its `:nth(n)` would count per application while
/// the legend counts across all of them.
#[pyfunction]
#[pyo3(signature = (*, element=None, region=None, annotate=None))]
fn screenshot(
    py: Python<'_>,
    element: Option<&Element>,
    region: Option<(f64, f64, f64, f64)>,
    annotate: Option<Vec<Bound<'_, PyAny>>>,
) -> PyResult<Screenshot> {
    if element.is_some() && region.is_some() {
        return Err(PyValueError::new_err(
            "screenshot: pass either `element` or `region`, not both",
        ));
    }

    let rect = region
        .map(|(x, y, width, height)| xa11y::CaptureRegion::new(x, y, width, height))
        .transpose()
        .map_err(to_py_err)?;

    let Some(annotate) = annotate else {
        // No annotations requested: the plain capture path, unchanged.
        let shot = if let Some(element) = element {
            let el = xa11y::Element::new(element.inner_data.clone(), element.provider.clone());
            py.detach(move || xa11y::screenshot_element(&el))
        } else if let Some(rect) = rect {
            py.detach(move || xa11y::screenshot_region(rect))
        } else {
            py.detach(xa11y::screenshot)
        }
        .map_err(to_py_err)?;
        return Ok(Screenshot::plain(shot));
    };

    // Everything that needs the GIL happens up here: the locators are parsed
    // and cloned out of their Python wrappers first. The capture, the tree
    // reads behind each locator, and the drawing all happen below, inside
    // `detach` (tenet 5).
    let groups = annotate
        .iter()
        .map(parse_annotate_group)
        .collect::<PyResult<Vec<_>>>()?;

    // `screenshot_annotated` crops by region, so an `element=` target becomes
    // that element's bounds — the same rectangle `screenshot_element` would
    // have captured, and the same `NoElementBounds` when it has none.
    let rect = match element {
        Some(element) => Some(
            element
                .bounds_data
                .map(|(x, y, width, height)| xa11y::Rect {
                    x,
                    y,
                    width,
                    height,
                })
                .ok_or_else(|| to_py_err(xa11y::Error::no_element_bounds()))?
                .into(),
        ),
        None => rect,
    };

    let result = py
        .detach(move || xa11y::screenshot_annotated_region(rect, &groups))
        .map_err(to_py_err)?;
    Ok(Screenshot::annotated(result))
}

// ── Module-level functions ──────────────────────────────────────────────────

/// Create a top-level Locator.
// The Rust fn is named locator_fn to avoid clashing with the Locator type;
// pyo3 registers it under the public name "locator".
#[pyfunction]
#[pyo3(name = "locator", signature = (selector))]
fn locator_fn(selector: &str) -> PyResult<Locator> {
    let provider = get_provider()?;
    Ok(Locator {
        inner: xa11y::Locator::new(provider, None, selector),
    })
}

/// Set the process-wide default timeout, in seconds.
///
/// Becomes the default for every auto-waiting action method, `wait_*` call,
/// and app lookup (`App.by_name` / `App.by_pid` / `App.find`) that doesn't
/// pass an explicit `timeout=`. An explicit per-call `timeout=` always wins.
/// Takes precedence over the `XA11Y_DEFAULT_TIMEOUT` environment variable.
///
/// Pass `0` for "single attempt, no polling" semantics. Raises `ValueError`
/// for negative or non-finite values.
#[pyfunction]
fn set_default_timeout(timeout: f64) -> PyResult<()> {
    xa11y::set_default_timeout(timeout_from(timeout)?);
    Ok(())
}

/// Get the effective process-wide default timeout, in seconds.
///
/// Resolution order: `set_default_timeout()` value, else the
/// `XA11Y_DEFAULT_TIMEOUT` environment variable (read once at import), else
/// the built-in 5.0.
#[pyfunction]
fn get_default_timeout() -> PyResult<f64> {
    Ok(xa11y::default_timeout().map_err(to_py_err)?.as_secs_f64())
}

/// Allow or stop reads of protected content (password fields), process-wide.
///
/// ``True`` removes the objection made by an earlier ``False``; it does not
/// override ``XA11Y_PROTECTED_CONTENT_READS=0``.
#[pyfunction]
fn set_protected_content_reads(enabled: bool) {
    xa11y::set_protected_content_reads(enabled);
}

/// Whether xa11y may read protected content: ``True`` unless
/// ``set_protected_content_reads(False)`` or
/// ``XA11Y_PROTECTED_CONTENT_READS=0`` turns the reads off.
#[pyfunction]
fn get_protected_content_reads() -> PyResult<bool> {
    xa11y::protected_content_reads().map_err(to_py_err)
}

// ── Module definition ───────────────────────────────────────────────────────

#[pyfunction]
fn _begin_read_metrics() {
    xa11y::read_metrics::begin();
}

#[pyfunction]
fn _end_read_metrics() -> String {
    xa11y::read_metrics::finish().to_string()
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // Read and validate XA11Y_DEFAULT_TIMEOUT now, so a malformed value
    // fails `import xa11y` with a clear ValueError instead of surfacing on
    // the first auto-wait (tenet 1: no silent fallback to the built-in
    // default).
    xa11y::default_timeout().map_err(to_py_err)?;
    // The same for XA11Y_PROTECTED_CONTENT_READS.
    xa11y::protected_content_reads().map_err(to_py_err)?;

    m.add_class::<App>()?;
    m.add_class::<Element>()?;
    m.add_class::<Event>()?;
    m.add_class::<EventType>()?;
    m.add_class::<InputSim>()?;
    m.add_class::<LegendEntry>()?;
    m.add_class::<Locator>()?;
    m.add_class::<Omission>()?;
    m.add_class::<Rect>()?;
    m.add_class::<Screenshot>()?;
    m.add_class::<ShellSurface>()?;
    m.add_class::<Subscription>()?;
    m.add_class::<capabilities::Capabilities>()?;
    m.add_class::<capabilities::Capability>()?;
    m.add_class::<semantics::LiveRegionInfo>()?;
    m.add_class::<semantics::AnnouncementInfo>()?;
    m.add_class::<semantics::Relation>()?;
    m.add_class::<capture::Capture>()?;
    m.add_class::<capture::CapturedNode>()?;
    m.add_class::<capture::CapturedRelation>()?;
    m.add_class::<capture::CapturedText>()?;
    m.add_class::<capture::CaptureError>()?;
    m.add_class::<capture::Truncation>()?;
    m.add_class::<capture::CaptureStats>()?;
    m.add_class::<capture::CancelToken>()?;
    m.add_class::<rich::TableInfo>()?;
    m.add_class::<rich::CellInfo>()?;
    m.add_class::<rich::RowInfo>()?;
    m.add_class::<rich::CollectionInfo>()?;
    m.add_class::<rich::Text>()?;
    m.add_class::<rich::TextRange>()?;
    m.add_class::<rich::TextAttributes>()?;
    m.add_class::<rich::TextRun>()?;
    m.add_class::<rich::TextLines>()?;
    m.add_class::<rich::TextRuns>()?;
    m.add_class::<rich::TextChange>()?;

    register_exception::<XA11yError>(m, "XA11yError")?;
    register_exception::<PermissionDeniedError>(m, "PermissionDeniedError")?;
    register_exception::<AccessibilityNotEnabledError>(m, "AccessibilityNotEnabledError")?;
    register_exception::<SelectorNotMatchedError>(m, "SelectorNotMatchedError")?;
    register_exception::<ElementStaleError>(m, "ElementStaleError")?;
    register_exception::<ActionNotSupportedError>(m, "ActionNotSupportedError")?;
    register_exception::<UnsupportedError>(m, "UnsupportedError")?;
    m.add("InvalidConfigError", invalid_config_error(m.py())?)?;
    m.add("NoElementBoundsError", no_element_bounds_error(m.py())?)?;
    register_exception::<TimeoutError>(m, "TimeoutError")?;
    register_exception::<InvalidSelectorError>(m, "InvalidSelectorError")?;
    register_exception::<InvalidActionDataError>(m, "InvalidActionDataError")?;
    register_exception::<InvalidTextRangeError>(m, "InvalidTextRangeError")?;
    register_exception::<PlatformError>(m, "PlatformError")?;

    // Module-level locator function (registered as "locator" via #[pyo3(name)])
    m.add_function(wrap_pyfunction!(locator_fn, m)?)?;

    // Process-wide default timeout knobs
    m.add_function(wrap_pyfunction!(capabilities::capabilities, m)?)?;
    m.add_function(wrap_pyfunction!(set_default_timeout, m)?)?;
    m.add_function(wrap_pyfunction!(get_default_timeout, m)?)?;
    m.add_function(wrap_pyfunction!(set_protected_content_reads, m)?)?;
    m.add_function(wrap_pyfunction!(get_protected_content_reads, m)?)?;

    // Input simulation factory
    m.add_function(wrap_pyfunction!(input_sim, m)?)?;

    // Screenshot entry point
    m.add_function(wrap_pyfunction!(screenshot, m)?)?;

    // CLI entry point
    m.add_function(wrap_pyfunction!(_cli_main, m)?)?;
    m.add_function(wrap_pyfunction!(_begin_read_metrics, m)?)?;
    m.add_function(wrap_pyfunction!(_end_read_metrics, m)?)?;

    // Test helpers
    m.add_function(wrap_pyfunction!(_make_test_locator, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_document_locator, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_stale_elements, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_table_locator, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_input, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_app, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_shell_surfaces, m)?)?;
    m.add_function(wrap_pyfunction!(_find_test_shell_surface, m)?)?;
    m.add_function(wrap_pyfunction!(_make_disconnected_subscription, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_text_event_subscription, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_open_subscription, m)?)?;
    m.add_function(wrap_pyfunction!(_make_test_action_probe, m)?)?;

    Ok(())
}

/// CLI entry point called from the Python `xa11y` console script.
///
/// Runs the Rust CLI implementation with the given args (excluding the
/// program name) and returns the process exit code: `0` success, `1`
/// operation failed, `2` usage error. The error message is written to stderr
/// by the shared entry point, so every launcher renders failures identically.
///
/// Returning a code rather than raising is deliberate. The exit-code contract
/// is documented in the CLI help and honoured by the `xa11y` binary; mapping
/// failures to exceptions here meant the console script collapsed all of them
/// to `1` and lost the `2` for usage errors.
///
/// The whole run happens inside `detach` (tenet 5). `cli::run` never
/// calls back into Python, and it blocks for as long as the operation takes —
/// the lifetime of the process for `xa11y events` and `xa11y mcp`. Holding the
/// GIL across that would freeze every other thread in the interpreter.
#[pyfunction]
fn _cli_main(py: Python<'_>, args: Vec<String>) -> i32 {
    py.detach(move || xa11y::cli::run_main(&args))
}

/// `select_text`'s polymorphic arguments: `(start, end)` ints, or one range.
fn select_range(
    start: &Bound<'_, PyAny>,
    end: Option<&Bound<'_, PyAny>>,
) -> PyResult<xa11y::TextRange> {
    match end {
        Some(end) => {
            let start = rich::u32_arg(start, "start")?;
            let end = rich::u32_arg(end, "end")?;
            // Order is checked by core's `select_text`, as before.
            Ok(xa11y::TextRange { start, end })
        }
        None => rich::extract_range(start),
    }
}

// ── Test helpers ────────────────────────────────────────────────────────────
//
// The mock Provider, tree, and action log used by these helpers live in
// `xa11y-core::mock` (gated by the `test-support` feature) so the JS
// bindings can share the exact same fixture without a parallel copy.

/// Create a test Locator over the mock's table / list / tree / text fixture
/// (`xa11y_core::mock::build_table_provider`).
#[pyfunction]
fn _make_test_table_locator(selector: &str) -> PyResult<Locator> {
    let provider = xa11y::mock::build_table_provider() as Arc<dyn xa11y::Provider>;
    let root = provider
        .list_apps()
        .map_err(to_py_err)?
        .into_iter()
        .next()
        .ok_or_else(|| PyRuntimeError::new_err("mock has no application"))?;
    Ok(Locator {
        inner: xa11y::Locator::new_for_app(provider, root, selector)
            .with_timeout(Duration::from_millis(0)),
    })
}

/// A test Locator over the mock document (`build_document_provider`):
/// landmarks, headings, a link, a live region and a labelled text field.
#[pyfunction]
fn _make_test_document_locator(selector: &str) -> PyResult<Locator> {
    let provider = xa11y::mock::build_document_provider();
    Ok(Locator {
        inner: xa11y::Locator::new(provider as Arc<dyn xa11y::Provider>, None, selector)
            .with_timeout(Duration::from_millis(0)),
    })
}

/// Create a test Locator backed by the shared mock provider.
#[pyfunction]
fn _make_test_locator() -> PyResult<Locator> {
    let provider = xa11y::mock::build_provider();
    Ok(Locator {
        inner: xa11y::Locator::new(provider as Arc<dyn xa11y::Provider>, None, "application"),
    })
}

/// An element from the mock tree, found by name, then made stale: the node
/// is removed (``change="removed"``) or its handle reused for a node with a
/// different role (``change="replaced"``). A second element of the same node
/// found before the change is returned too, for identity tests.
#[pyfunction]
fn _make_test_stale_elements(
    py: Python<'_>,
    name: &str,
    change: &str,
) -> PyResult<(Py<Element>, Py<Element>)> {
    let provider = xa11y::mock::build_provider();
    let dyn_provider: Arc<dyn xa11y::Provider> = provider.clone();
    let selector = format!("[name=\"{name}\"]");
    let found = xa11y::Locator::new(dyn_provider.clone(), None, &selector)
        .with_timeout(Duration::from_millis(0))
        .element()
        .map_err(to_py_err)?;
    let again = xa11y::Locator::new(dyn_provider.clone(), None, &selector)
        .with_timeout(Duration::from_millis(0))
        .element()
        .map_err(to_py_err)?;
    match change {
        "removed" => provider.remove_node(name),
        "replaced" => provider.replace_node_role(name, xa11y::Role::TextField),
        "none" => {}
        other => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "change must be removed, replaced or none, got {other:?}"
            )))
        }
    }
    Ok((
        make_py_element(py, found.data(), dyn_provider.clone())?,
        make_py_element(py, again.data(), dyn_provider)?,
    ))
}

#[pyfunction]
#[pyo3(signature = (delay_ms=0))]
fn _make_test_input(delay_ms: u32) -> InputSim {
    InputSim {
        inner: xa11y::InputSim::new(Arc::new(xa11y::mock::MockInputProvider::new(
            std::time::Duration::from_millis(u64::from(delay_ms)),
        ))),
    }
}

/// Create a test App backed by the shared mock provider (resolves "TestApp").
#[pyfunction]
#[pyo3(signature = (split=false, events=false))]
fn _make_test_app(split: bool, events: bool) -> PyResult<App> {
    let mock = if split {
        xa11y::mock::build_split_provider()
    } else {
        xa11y::mock::build_provider()
    };
    if events {
        mock.enable_events();
    }
    let provider = mock as Arc<dyn xa11y::Provider>;
    // Resolve via the predicate finder (not `by_name_with`) so the returned
    // app is foreground-tagged — the mock reports its root as the focused app,
    // letting `App.is_foreground` tests observe a `True` value.
    let app = xa11y::App::find_with(provider, std::time::Duration::ZERO, |d| {
        d.name.as_deref() == Some("TestApp")
    })
    .map_err(to_py_err)?;
    Ok(App::from_core(app))
}

/// List the mock provider's shell surfaces (taskbar + desktop fixtures).
///
/// `ShellSurface.list()` resolves the platform singleton provider, which no
/// CI runner without a desktop session has; this helper runs the identical
/// binding path against the shared mock instead.
#[pyfunction]
fn _make_test_shell_surfaces(py: Python<'_>) -> PyResult<Vec<ShellSurface>> {
    let provider = xa11y::mock::build_provider() as Arc<dyn xa11y::Provider>;
    ShellSurface::list_impl(py, provider)
}

/// Resolve one mock shell surface by kind — the mock-backed counterpart of
/// `ShellSurface.by_kind()`, with the same parse-then-poll path.
#[pyfunction]
#[pyo3(signature = (kind, *, timeout=None))]
fn _find_test_shell_surface(
    py: Python<'_>,
    kind: &str,
    timeout: Option<f64>,
) -> PyResult<ShellSurface> {
    let kind = parse_shell_kind(kind)?;
    let timeout = effective_timeout(timeout)?;
    let provider = xa11y::mock::build_provider() as Arc<dyn xa11y::Provider>;
    ShellSurface::by_kind_impl(py, provider, kind, timeout)
}

/// Create a Subscription whose backing channel has already been disconnected.
///
/// Lets Python tests exercise the iterator/recv disconnect paths without
/// needing a live platform event source.
#[pyfunction]
fn _make_disconnected_subscription() -> Subscription {
    Subscription::new(
        xa11y::mock::disconnected_subscription(),
        xa11y::mock::build_provider(),
    )
}

/// Create a Subscription that yields the mock's text events
/// (`xa11y::mock::text_edit_events`) and then disconnects.
#[pyfunction]
fn _make_test_text_event_subscription() -> Subscription {
    Subscription::new(
        xa11y::mock::scripted_subscription(xa11y::mock::text_edit_events()),
        xa11y::mock::build_provider(),
    )
}

/// Create a Subscription that stays open with nothing to deliver, so a
/// `recv` on it blocks for its whole timeout. The sender lives in the cancel
/// handle and goes away on `close`.
#[pyfunction]
fn _make_test_open_subscription() -> Subscription {
    let (tx, rx) = std::sync::mpsc::channel::<xa11y::Event>();
    Subscription::new(
        xa11y::Subscription::new(
            xa11y::EventReceiver::new(rx),
            xa11y::CancelHandle::new(move || drop(tx)),
        ),
        xa11y::mock::build_provider(),
    )
}

/// Probe wrapping a single shared mock provider so tests can drive actions
/// from a Python `Element` and then inspect the recorded action log.
#[pyclass]
struct TestActionProbe {
    provider: Arc<xa11y::mock::MockProvider>,
}

#[pymethods]
impl TestActionProbe {
    /// Locator rooted at the mock test app, sharing this probe's provider.
    fn locator(&self, selector: &str) -> Locator {
        Locator {
            inner: xa11y::Locator::new(
                self.provider.clone() as Arc<dyn xa11y::Provider>,
                None,
                selector,
            ),
        }
    }

    /// Recorded action log: list of `(handle, action_name, optional_data)`.
    fn actions(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let entries = self.provider.actions();
        let list = PyList::empty(py);
        for (handle, name, data) in entries {
            let tup = PyList::empty(py);
            tup.append(handle)?;
            tup.append(name)?;
            match data {
                Some(s) => tup.append(s)?,
                None => tup.append(py.None())?,
            }
            list.append(tup)?;
        }
        Ok(list.into_any().unbind())
    }

    /// Clear the action log.
    fn clear(&self) {
        self.provider.clear_actions();
    }
}

/// Create a probe over the shared mock provider.
///
/// The returned probe exposes a `locator()` helper plus `actions()` /
/// `clear()` for inspecting and resetting the action log recorded by the
/// mock provider.
#[pyfunction]
fn _make_test_action_probe() -> TestActionProbe {
    TestActionProbe {
        provider: xa11y::mock::build_provider(),
    }
}
