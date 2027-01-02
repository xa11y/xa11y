//! JS `Locator` class: resilient element reference with auto-wait.

use napi::bindgen_prelude::{AsyncTask, Either, Env, Task};

use crate::element::Element;
use crate::map_err;
use crate::types::{parse_timeout_options, TimeoutOptions, TreeNode};

/// A resilient element reference that re-queries on each interaction.
///
/// A Locator stores where to start and a selector, and searches again on
/// each use, so a match that was replaced is found again. The starting point
/// is not searched for again: a locator from `Element.locator()` rejects with
/// `ElementStaleError` once that element is gone. Action methods (`press`, `typeText`, `toggle`, …) auto-wait
/// for the element to appear before acting, up to the process-wide default
/// timeout — 5 seconds unless overridden via `setDefaultTimeout()` or the
/// `XA11Y_DEFAULT_TIMEOUT` environment variable.
///
/// Locators are cheap to clone — the chaining methods (`child`, `descendant`,
/// `nth`, `first`) return new locators rather than mutating in place.
///
/// @example
/// ```ts
/// const app = await App.byName('MyApp');
/// const save = app.locator("button[name='Save']");
/// await save.press();                  // auto-waits, then presses
/// await save.waitEnabled({ timeout: 10000 }); // wait up to 10 seconds
/// ```
#[napi]
pub struct Locator {
    inner: xa11y::Locator,
}

impl Locator {
    pub(crate) fn from_inner(inner: xa11y::Locator) -> Self {
        Self { inner }
    }

    /// The core locator this wraps.
    ///
    /// Outside the `#[napi]` impl on purpose: a `pub fn` inside it would be
    /// exported to JS, and this is plumbing for the annotated-capture entry
    /// point, which needs the locators an `annotate` array carries.
    pub(crate) fn core(&self) -> xa11y::Locator {
        self.inner.clone()
    }
}

#[napi]
impl Locator {
    /// The CSS-like selector string for this locator.
    #[napi(getter)]
    pub fn selector(&self) -> String {
        self.inner.selector().to_string()
    }

    /// Return a new Locator that selects the *n*-th match (1-based).
    #[napi]
    pub fn nth(&self, n: f64) -> napi::Result<Self> {
        let n = crate::types::checked_offset(n, "n")?;
        // Reject n == 0 at the binding boundary instead of forwarding to
        // `Locator::nth`, which asserts and panics (crashes Node).
        if n == 0 {
            return Err(crate::errors::map_err(xa11y::Error::invalid_action_data(
                "Locator.nth is 1-based; got 0",
            )));
        }
        Ok(Self::from_inner(self.inner.clone().nth(n as usize)))
    }

    /// Return a new Locator that selects the first match.
    ///
    /// Actions, waits and `element()` already use the first match in document
    /// order when no index is set, so `locator.press()` is
    /// `locator.first().press()`. This also narrows `count()` and
    /// `elements()` to that one element.
    #[napi]
    pub fn first(&self) -> Self {
        Self::from_inner(self.inner.clone().first())
    }

    /// Return a new Locator scoped to direct children matching *selector*.
    ///
    /// An index set with `nth()` or `first()` is kept:
    /// `rows.nth(3).child('button')` searches the third row only.
    #[napi]
    pub fn child(&self, selector: String) -> Self {
        Self::from_inner(self.inner.clone().child(&selector))
    }

    /// Return a new Locator scoped to descendants matching *selector*.
    ///
    /// Keeps an index set earlier, as `child()` does.
    #[napi]
    pub fn descendant(&self, selector: String) -> Self {
        Self::from_inner(self.inner.clone().descendant(&selector))
    }

    // ── Queries ────────────────────────────────────────────────────────

    /// Check whether a matching element exists (does **not** throw on miss).
    #[napi(ts_return_type = "Promise<boolean>")]
    pub fn exists(&self) -> AsyncTask<ExistsTask> {
        AsyncTask::new(ExistsTask {
            inner: self.inner.clone(),
        })
    }

    /// Count matching elements. After `first()` or `nth()` this is 1, or 0
    /// when the index is out of range.
    #[napi(ts_return_type = "Promise<number>")]
    pub fn count(&self) -> AsyncTask<CountTask> {
        AsyncTask::new(CountTask {
            inner: self.inner.clone(),
        })
    }

    /// Resolve to a single [`Element`] snapshot: the first match in document
    /// order, or the one an index selects. Throws `SelectorNotMatchedError`
    /// if no element matches.
    #[napi(ts_return_type = "Promise<Element>")]
    pub fn element(&self) -> AsyncTask<ElementTask> {
        AsyncTask::new(ElementTask {
            inner: self.inner.clone(),
        })
    }

    /// Resolve to all matching [`Element`] snapshots, in document order.
    /// After `first()` or `nth()` this holds at most that one element.
    #[napi(ts_return_type = "Promise<Element[]>")]
    pub fn elements(&self) -> AsyncTask<ElementsTask> {
        AsyncTask::new(ElementsTask {
            inner: self.inner.clone(),
        })
    }

    /// Capture the subtree rooted at the matched element as a recursive
    /// snapshot.
    ///
    /// `maxDepth` limits traversal depth: `0` = only this node (no children),
    /// `1` = node + direct children, and so on. Omit for the full subtree.
    ///
    /// Resolves the selector once; rejects with `SelectorNotMatchedError`
    /// if no match — does not auto-wait.
    #[napi(
        ts_args_type = "maxDepth?: number | null",
        ts_return_type = "Promise<TreeNode>"
    )]
    pub fn tree(&self, max_depth: Option<f64>) -> napi::Result<AsyncTask<LocatorTreeTask>> {
        let max_depth = crate::types::checked_depth(max_depth)?;
        Ok(AsyncTask::new(LocatorTreeTask {
            inner: self.inner.clone(),
            max_depth,
        }))
    }

    /// Read the subtree into a bounded capture: every node read, pre-order,
    /// with which limits cut it. Read breadth-first, so when `maxNodes` cuts,
    /// the top of the tree is complete. `detail` adds `'text'`,
    /// `'formatting'` (text plus its attribute runs, at most `maxRuns` in
    /// total) and/or `'relations'`. `timeout` (ms) resolves with what was
    /// read when it runs out, with `truncated.byTime`; calling `cancel()` on
    /// the `cancel` token does the same, with `truncated.byCancel`.
    ///
    /// Resolves the selector once, like `tree()`; does not auto-wait.
    #[napi(
        ts_args_type = "options?: CaptureOptions | null",
        ts_return_type = "Promise<Capture>"
    )]
    pub fn capture(
        &self,
        options: Option<crate::capture::CaptureOptions>,
    ) -> napi::Result<AsyncTask<crate::text::Blocking<crate::capture::Capture>>> {
        let options = crate::capture::parse_options(options)?;
        let locator = self.inner.clone();
        Ok(AsyncTask::new(crate::text::Blocking::new(move || {
            locator.capture(&options).map(Into::into)
        })))
    }

    /// Render the subtree rooted at the matched element as an indented string.
    ///
    /// Returns the string without printing it. Same depth and resolution
    /// semantics as `tree()`.
    #[napi(
        ts_args_type = "maxDepth?: number | null",
        ts_return_type = "Promise<string>"
    )]
    pub fn dump(&self, max_depth: Option<f64>) -> napi::Result<AsyncTask<LocatorDumpTask>> {
        let max_depth = crate::types::checked_depth(max_depth)?;
        Ok(AsyncTask::new(LocatorDumpTask {
            inner: self.inner.clone(),
            max_depth,
        }))
    }

    // ── Actions (each auto-waits, then performs the action) ────────────

    /// Click / invoke the matched element.
    ///
    /// Auto-waits for the element to exist before acting. For elements whose
    /// primary activation is `toggle` or `select` (checkbox, tab, radio),
    /// `press` dispatches to that semantic — there is no need to distinguish.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn press(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Press))
    }

    /// Move keyboard focus to the matched element.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn focus(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Focus))
    }

    /// Remove keyboard focus from the matched element.
    ///
    /// Not supported on Linux or Windows — on those platforms this rejects
    /// with `ActionNotSupportedError`.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn blur(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Blur))
    }

    /// Toggle a two- or three-state control (checkbox, switch, toggle button).
    #[napi(ts_return_type = "Promise<void>")]
    pub fn toggle(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Toggle))
    }

    /// Expand a disclosure, menu, or tree item.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn expand(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Expand))
    }

    /// Collapse a disclosure, menu, or tree item.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn collapse(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::Collapse,
        ))
    }

    /// Select the matched element (list item, tab, row).
    #[napi(js_name = "select", ts_return_type = "Promise<void>")]
    pub fn select_(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Select))
    }

    /// Open the element's context menu.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn show_menu(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::ShowMenu,
        ))
    }

    /// Scroll the element into the visible area.
    ///
    /// Uses `AXScrollToVisible` on macOS when the element advertises it and
    /// rejects with `ActionNotSupported` otherwise; `Component.ScrollTo` on
    /// Linux; `ScrollItemPattern` on Windows.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn scroll_into_view(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::ScrollIntoView,
        ))
    }

    /// Increment a numeric value (slider, spin button) by its platform step.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn increment(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::Increment,
        ))
    }

    /// Decrement a numeric value (slider, spin button) by its platform step.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn decrement(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::Decrement,
        ))
    }

    /// Set the text value of the matched element. Replaces the entire value
    /// rather than inserting at the caret — use `typeText` for insertion.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_value(&self, value: String) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::with_text(
            self.inner.clone(),
            ActionKind::SetValue,
            value,
        ))
    }

    /// Set the numeric value of the matched element (slider, spin button).
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_numeric_value(&self, value: f64) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::with_num(
            self.inner.clone(),
            ActionKind::SetNumericValue,
            value,
        ))
    }

    /// Type `text` at the current caret position.
    ///
    /// Uses the platform accessibility API — never simulates keyboard events.
    /// For synthesised keystrokes (global shortcuts, drag gestures), use the
    /// `InputSim` surface instead.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn type_text(&self, text: String) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::with_text(
            self.inner.clone(),
            ActionKind::TypeText,
            text,
        ))
    }

    /// Select a text range: `selectText(start, end)` or `selectText({ start,
    /// end })`. Offsets are 0-based UTF-16 code units, the unit JS string
    /// indices use. Rejects with `InvalidActionDataError` if `start > end`
    /// and `InvalidTextRangeError` for a range past the end of the text or
    /// splitting a surrogate pair (on backends that check; Linux does).
    #[napi(
        ts_args_type = "startOrRange: number | TextRange, end?: number | null",
        ts_return_type = "Promise<void>"
    )]
    pub fn select_text(
        &self,
        start_or_range: napi::Either<f64, crate::types::TextRange>,
        end: Option<f64>,
    ) -> napi::Result<AsyncTask<ActionTask>> {
        let (start, end) = crate::types::parse_select_range(start_or_range, end)?;
        Ok(AsyncTask::new(ActionTask::with_range(
            self.inner.clone(),
            ActionKind::SelectText,
            start,
            end,
        )))
    }

    /// The matched element's text, read by range. See `Text`.
    ///
    /// Synchronous: it resolves nothing yet. The returned `Text` re-resolves
    /// this locator on every read, waiting (up to the locator's timeout)
    /// until the selector matches; reads do not wait for the element to be
    /// visible or enabled.
    #[napi]
    pub fn text(&self) -> crate::text::Text {
        crate::text::Text::from_core(self.inner.text())
    }

    /// Perform a custom action by its snake_case name.
    ///
    /// Use this for actions the element advertises in its `actions` list
    /// that don't have a dedicated method. Rejects with
    /// `ActionNotSupportedError` if the element does not advertise `action`.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn perform_action(&self, action: String) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::with_text(
            self.inner.clone(),
            ActionKind::PerformAction,
            action,
        ))
    }

    // ── Window management ──────────────────────────────────────────────
    //
    // Window verbs wait only for the matched window to be `enabled`: a
    // minimized window is legitimately not visible, and these actions are
    // exactly what must reach it.

    /// Activate the matched window: bring it to the foreground and give it
    /// focus.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn activate(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::Activate,
        ))
    }

    /// Minimize the matched window.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn minimize(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::Minimize,
        ))
    }

    /// Maximize the matched window.
    ///
    /// Distinct from `enterFullscreen`: this drives the platform's maximized
    /// state, not native fullscreen.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn maximize(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::Maximize,
        ))
    }

    /// Put the matched window in native fullscreen.
    ///
    /// Distinct from `maximize`; `restore` leaves fullscreen.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn enter_fullscreen(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(
            self.inner.clone(),
            ActionKind::EnterFullscreen,
        ))
    }

    /// Restore the matched window to its normal state (from minimized,
    /// maximized, or fullscreen).
    ///
    /// This is the inverse of `minimize`, `maximize`, and `enterFullscreen`:
    /// it clears every special state the platform can clear. There is
    /// deliberately no separate `exitFullscreen` method — leaving fullscreen
    /// is the same absolute state write this performs.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn restore(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Restore))
    }

    /// Close the matched window.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn close(&self) -> AsyncTask<ActionTask> {
        AsyncTask::new(ActionTask::nullary(self.inner.clone(), ActionKind::Close))
    }

    /// Move the matched window to the given desktop coordinates.
    /// Rejects with `InvalidActionDataError` unless both coordinates are
    /// finite whole numbers in the 32-bit signed range.
    #[napi(
        ts_args_type = "x: number, y: number",
        ts_return_type = "Promise<void>"
    )]
    pub fn move_to(&self, x: f64, y: f64) -> napi::Result<AsyncTask<ActionTask>> {
        let x = crate::checked_window_coord(x, "x")?;
        let y = crate::checked_window_coord(y, "y")?;
        Ok(AsyncTask::new(ActionTask::with_point(
            self.inner.clone(),
            ActionKind::MoveTo,
            x,
            y,
        )))
    }

    /// Resize the matched window to the given desktop dimensions. Rejects
    /// with `InvalidActionDataError` unless both dimensions are positive
    /// whole numbers (and no larger than the 32-bit unsigned range), before
    /// any auto-wait polling begins.
    #[napi(
        ts_args_type = "width: number, height: number",
        ts_return_type = "Promise<void>"
    )]
    pub fn resize_to(&self, width: f64, height: f64) -> napi::Result<AsyncTask<ActionTask>> {
        let width = crate::checked_window_dimension(width, "width")?;
        let height = crate::checked_window_dimension(height, "height")?;
        Ok(AsyncTask::new(ActionTask::with_size(
            self.inner.clone(),
            ActionKind::ResizeTo,
            width,
            height,
        )))
    }

    // ── Waits ──────────────────────────────────────────────────────────
    //
    // Each wait polls the provider until its condition is satisfied or
    // `options.timeout` (milliseconds) elapses. When it is omitted, the
    // process-wide default applies — 5000 ms unless overridden via
    // `setDefaultTimeout()` or the `XA11Y_DEFAULT_TIMEOUT` environment
    // variable. Waits that expect the element to be present resolve with the
    // matched `Element`; waits that expect it to be gone resolve with
    // `undefined`. A bare number (the old seconds argument) or an invalid
    // `timeout` rejects with `InvalidActionDataError` before any polling.

    /// Wait for a matching element to become visible.
    /// Rejects with `TimeoutError` if still hidden after `options.timeout` ms.
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<Element>"
    )]
    pub fn wait_visible(
        &self,
        options: Option<Either<f64, TimeoutOptions>>,
    ) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::returning(
            self.inner.clone(),
            WaitKind::Visible,
            parse_timeout_options(options, "waitVisible"),
        ))
    }

    /// Wait for a matching element to exist in the tree (may not be visible).
    /// Rejects with `TimeoutError` if no match appears within `options.timeout` ms.
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<Element>"
    )]
    pub fn wait_attached(
        &self,
        options: Option<Either<f64, TimeoutOptions>>,
    ) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::returning(
            self.inner.clone(),
            WaitKind::Attached,
            parse_timeout_options(options, "waitAttached"),
        ))
    }

    /// Wait for the matching element to be removed from the tree.
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<void>"
    )]
    pub fn wait_detached(
        &self,
        options: Option<Either<f64, TimeoutOptions>>,
    ) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::absent(
            self.inner.clone(),
            WaitKind::Detached,
            parse_timeout_options(options, "waitDetached"),
        ))
    }

    /// Wait for the matching element to become enabled (interactive).
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<Element>"
    )]
    pub fn wait_enabled(
        &self,
        options: Option<Either<f64, TimeoutOptions>>,
    ) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::returning(
            self.inner.clone(),
            WaitKind::Enabled,
            parse_timeout_options(options, "waitEnabled"),
        ))
    }

    /// Wait for the matching element to be hidden or removed.
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<void>"
    )]
    pub fn wait_hidden(&self, options: Option<Either<f64, TimeoutOptions>>) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::absent(
            self.inner.clone(),
            WaitKind::Hidden,
            parse_timeout_options(options, "waitHidden"),
        ))
    }

    /// Wait for the matching element to become disabled (non-interactive).
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<Element>"
    )]
    pub fn wait_disabled(
        &self,
        options: Option<Either<f64, TimeoutOptions>>,
    ) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::returning(
            self.inner.clone(),
            WaitKind::Disabled,
            parse_timeout_options(options, "waitDisabled"),
        ))
    }

    /// Wait for the matching element to receive keyboard focus.
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<Element>"
    )]
    pub fn wait_focused(
        &self,
        options: Option<Either<f64, TimeoutOptions>>,
    ) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::returning(
            self.inner.clone(),
            WaitKind::Focused,
            parse_timeout_options(options, "waitFocused"),
        ))
    }

    /// Wait for the matching element to lose keyboard focus.
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<Element>"
    )]
    pub fn wait_unfocused(
        &self,
        options: Option<Either<f64, TimeoutOptions>>,
    ) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::returning(
            self.inner.clone(),
            WaitKind::Unfocused,
            parse_timeout_options(options, "waitUnfocused"),
        ))
    }

    /// Wait until visible bounds are observed unchanged for at least 750 ms
    /// across repeated fresh polls, then resolve with the element.
    /// Changes, missing matches, hidden elements, or absent bounds reset the
    /// window. This measures observed geometry; native snapshots can lag motion.
    ///
    /// Use before an `InputSim` pointer action on an element that may still
    /// be animating, so the click lands where it settles:
    /// `sim.click(await locator.waitStable())`. Unrelated to `stableId`.
    /// Rejects with `TimeoutError` whose diagnosis names the last two
    /// differing bounds, a match that is not visible, or a selector that
    /// never matched.
    #[napi(
        ts_args_type = "options?: TimeoutOptions | null",
        ts_return_type = "Promise<Element>"
    )]
    pub fn wait_stable(&self, options: Option<Either<f64, TimeoutOptions>>) -> AsyncTask<WaitTask> {
        AsyncTask::new(WaitTask::returning(
            self.inner.clone(),
            WaitKind::Stable,
            parse_timeout_options(options, "waitStable"),
        ))
    }
}

// ── Query tasks ────────────────────────────────────────────────────────

pub struct ExistsTask {
    inner: xa11y::Locator,
}
impl Task for ExistsTask {
    type Output = bool;
    type JsValue = bool;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.inner.exists().map_err(map_err)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct CountTask {
    inner: xa11y::Locator,
}
impl Task for CountTask {
    type Output = u32;
    type JsValue = u32;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.inner.count().map_err(map_err).map(|n| n as u32)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output)
    }
}

pub struct ElementTask {
    inner: xa11y::Locator,
}
impl Task for ElementTask {
    type Output = xa11y::Element;
    type JsValue = Element;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.inner.element().map_err(map_err)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        let data = output.data().clone();
        let provider = output.provider().clone();
        Ok(Element::new(data, provider))
    }
}

pub struct ElementsTask {
    inner: xa11y::Locator,
}
impl Task for ElementsTask {
    type Output = Vec<xa11y::Element>;
    type JsValue = Vec<Element>;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.inner.elements().map_err(map_err)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output
            .into_iter()
            .map(|el| {
                let data = el.data().clone();
                let provider = el.provider().clone();
                Element::new(data, provider)
            })
            .collect())
    }
}

pub struct LocatorTreeTask {
    inner: xa11y::Locator,
    max_depth: Option<usize>,
}
impl Task for LocatorTreeTask {
    type Output = xa11y::TreeNode;
    type JsValue = TreeNode;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.inner.tree(self.max_depth).map_err(map_err)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output.into())
    }
}

pub struct LocatorDumpTask {
    inner: xa11y::Locator,
    max_depth: Option<usize>,
}
impl Task for LocatorDumpTask {
    type Output = String;
    type JsValue = String;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.inner.dump(self.max_depth).map_err(map_err)
    }
    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output)
    }
}

// ── Action task ────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
pub enum ActionKind {
    Press,
    Focus,
    Blur,
    Toggle,
    Expand,
    Collapse,
    Select,
    ShowMenu,
    ScrollIntoView,
    Increment,
    Decrement,
    SetValue,
    SetNumericValue,
    TypeText,
    SelectText,
    PerformAction,
    Activate,
    Minimize,
    Maximize,
    EnterFullscreen,
    Restore,
    Close,
    MoveTo,
    ResizeTo,
}

pub struct ActionTask {
    inner: xa11y::Locator,
    kind: ActionKind,
    text: Option<String>,
    num: Option<f64>,
    range: Option<(u32, u32)>,
    point: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
}

impl ActionTask {
    fn nullary(inner: xa11y::Locator, kind: ActionKind) -> Self {
        Self {
            inner,
            kind,
            text: None,
            num: None,
            range: None,
            point: None,
            size: None,
        }
    }
    fn with_text(inner: xa11y::Locator, kind: ActionKind, text: String) -> Self {
        Self {
            inner,
            kind,
            text: Some(text),
            num: None,
            range: None,
            point: None,
            size: None,
        }
    }
    fn with_num(inner: xa11y::Locator, kind: ActionKind, num: f64) -> Self {
        Self {
            inner,
            kind,
            text: None,
            num: Some(num),
            range: None,
            point: None,
            size: None,
        }
    }
    fn with_range(inner: xa11y::Locator, kind: ActionKind, start: u32, end: u32) -> Self {
        Self {
            inner,
            kind,
            text: None,
            num: None,
            range: Some((start, end)),
            point: None,
            size: None,
        }
    }
    fn with_point(inner: xa11y::Locator, kind: ActionKind, x: i32, y: i32) -> Self {
        Self {
            inner,
            kind,
            text: None,
            num: None,
            range: None,
            point: Some((x, y)),
            size: None,
        }
    }
    fn with_size(inner: xa11y::Locator, kind: ActionKind, width: u32, height: u32) -> Self {
        Self {
            inner,
            kind,
            text: None,
            num: None,
            range: None,
            point: None,
            size: Some((width, height)),
        }
    }
}

impl Task for ActionTask {
    type Output = ();
    type JsValue = ();

    fn compute(&mut self) -> napi::Result<Self::Output> {
        let r = match self.kind {
            ActionKind::Press => self.inner.press(),
            ActionKind::Focus => self.inner.focus(),
            ActionKind::Blur => self.inner.blur(),
            ActionKind::Toggle => self.inner.toggle(),
            ActionKind::Expand => self.inner.expand(),
            ActionKind::Collapse => self.inner.collapse(),
            ActionKind::Select => self.inner.select(),
            ActionKind::ShowMenu => self.inner.show_menu(),
            ActionKind::ScrollIntoView => self.inner.scroll_into_view(),
            ActionKind::Increment => self.inner.increment(),
            ActionKind::Decrement => self.inner.decrement(),
            ActionKind::SetValue => self.inner.set_value(self.text.as_deref().unwrap_or("")),
            ActionKind::SetNumericValue => self.inner.set_numeric_value(self.num.unwrap_or(0.0)),
            ActionKind::TypeText => self.inner.type_text(self.text.as_deref().unwrap_or("")),
            ActionKind::SelectText => {
                let (s, e) = self.range.unwrap_or((0, 0));
                self.inner.select_text(s, e)
            }
            ActionKind::PerformAction => self
                .inner
                .perform_action(self.text.as_deref().unwrap_or("")),
            ActionKind::Activate => self.inner.activate(),
            ActionKind::Minimize => self.inner.minimize(),
            ActionKind::Maximize => self.inner.maximize(),
            ActionKind::EnterFullscreen => self.inner.enter_fullscreen(),
            ActionKind::Restore => self.inner.restore(),
            ActionKind::Close => self.inner.close(),
            ActionKind::MoveTo => {
                // `(0, 0)` is a valid coordinate, so a missing payload must
                // fail loudly rather than silently relocate the window
                // (tenet 1). The public `move_to` always supplies a point;
                // reaching here is a task-construction bug.
                let (x, y) = self.point.ok_or_else(|| {
                    napi::Error::from_reason("MoveTo task requires a point payload")
                })?;
                self.inner.move_to(x, y)
            }
            ActionKind::ResizeTo => {
                let (w, h) = self.size.ok_or_else(|| {
                    napi::Error::from_reason("ResizeTo task requires a size payload")
                })?;
                self.inner.resize_to(w, h)
            }
        };
        r.map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, _output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(())
    }
}

// ── Wait task ──────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
pub enum WaitKind {
    Visible,
    Attached,
    Detached,
    Enabled,
    Hidden,
    Disabled,
    Focused,
    Unfocused,
    Stable,
}

pub struct WaitTask {
    inner: xa11y::Locator,
    kind: WaitKind,
    /// The parsed `{ timeout }` option: `Ok(None)` resolves to the
    /// process-wide default in `compute`, and a parse error is carried here
    /// so it rejects the promise rather than throwing synchronously.
    timeout: xa11y::Result<Option<std::time::Duration>>,
    /// Whether the JS caller expects the resolved value to be an Element or
    /// undefined. Absent-state waits (Detached/Hidden) always resolve to
    /// undefined.
    returns_element: bool,
}

impl WaitTask {
    fn returning(
        inner: xa11y::Locator,
        kind: WaitKind,
        timeout: xa11y::Result<Option<std::time::Duration>>,
    ) -> Self {
        Self {
            inner,
            kind,
            timeout,
            returns_element: true,
        }
    }
    fn absent(
        inner: xa11y::Locator,
        kind: WaitKind,
        timeout: xa11y::Result<Option<std::time::Duration>>,
    ) -> Self {
        Self {
            inner,
            kind,
            timeout,
            returns_element: false,
        }
    }
}

impl Task for WaitTask {
    type Output = Option<xa11y::Element>;
    type JsValue = Option<Element>;

    fn compute(&mut self) -> napi::Result<Self::Output> {
        let timeout = match std::mem::replace(&mut self.timeout, Ok(None)).map_err(map_err)? {
            Some(timeout) => timeout,
            None => xa11y::default_timeout().map_err(map_err)?,
        };
        let r = match self.kind {
            WaitKind::Visible => self.inner.wait_visible(timeout).map(Some),
            WaitKind::Attached => self.inner.wait_attached(timeout).map(Some),
            WaitKind::Detached => self.inner.wait_detached(timeout).map(|_| None),
            WaitKind::Enabled => self.inner.wait_enabled(timeout).map(Some),
            WaitKind::Hidden => self.inner.wait_hidden(timeout).map(|_| None),
            WaitKind::Disabled => self.inner.wait_disabled(timeout).map(Some),
            WaitKind::Focused => self.inner.wait_focused(timeout).map(Some),
            WaitKind::Unfocused => self.inner.wait_unfocused(timeout).map(Some),
            WaitKind::Stable => self.inner.wait_stable(timeout).map(Some),
        };
        r.map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        if !self.returns_element {
            return Ok(None);
        }
        Ok(output.map(|el| {
            let data = el.data().clone();
            let provider = el.provider().clone();
            Element::new(data, provider)
        }))
    }
}
