//! JS `Element` class: a live element handle with lazy navigation.

use std::sync::Arc;

use napi::bindgen_prelude::{AsyncTask, Env, Task};

use crate::map_err;
use crate::subscription::NativeSubscription;
use crate::text::{Blocking, Text};
use crate::types::{
    checked_offset, parse_select_range, toggled_to_str, CellInfo, CollectionInfo, Rect, RowInfo,
    TableInfo, TextRange, TreeNode,
};

/// A snapshot of a node in the accessibility tree.
///
/// Property getters (`role`, `name`, `value`, state flags, etc.) are
/// synchronous — they read the snapshot data captured when the element
/// was fetched. Navigation methods (`children()`, `parent()`) are async
/// and re-query the provider on every call, so you always see the latest
/// tree state.
///
/// Elements are cheap to pass around; they share the provider handle
/// internally.
#[napi]
pub struct Element {
    pub(crate) data: xa11y::ElementData,
    pub(crate) provider: Arc<dyn xa11y::Provider>,
}

impl Element {
    pub(crate) fn new(data: xa11y::ElementData, provider: Arc<dyn xa11y::Provider>) -> Self {
        Self { data, provider }
    }

    pub(crate) fn from_core(el: xa11y::Element) -> Self {
        Self::new(el.data().clone(), el.provider().clone())
    }

    /// The core element this snapshot wraps.
    fn core(&self) -> xa11y::Element {
        xa11y::Element::new(self.data.clone(), self.provider.clone())
    }

    /// Run a core call returning elements on the worker pool.
    fn elements_task(
        &self,
        call: impl FnOnce(&xa11y::Element) -> xa11y::Result<Vec<xa11y::Element>> + Send + 'static,
    ) -> AsyncTask<Blocking<Vec<Element>>> {
        let el = self.core();
        AsyncTask::new(Blocking::new(move || {
            Ok(call(&el)?.into_iter().map(Element::from_core).collect())
        }))
    }
}

#[napi]
impl Element {
    // ── Synchronous property getters ────────────────────────────────────

    /// The element's role, as a snake_case string (e.g. `"button"`, `"check_box"`).
    #[napi(getter)]
    pub fn role(&self) -> String {
        self.data.role.to_snake_case().to_string()
    }

    /// Human-readable name (title, label, or ARIA name).
    #[napi(getter)]
    pub fn name(&self) -> Option<String> {
        self.data.name.clone()
    }

    /// Current value — text content for editable fields, stringified slider
    /// position, etc. For numeric controls, prefer `numericValue`.
    #[napi(getter)]
    pub fn value(&self) -> Option<String> {
        self.data.value.clone()
    }

    /// Supplementary description (tooltip text, ARIA description).
    #[napi(getter)]
    pub fn description(&self) -> Option<String> {
        self.data.description.clone()
    }

    /// Numeric value for sliders, spin buttons, and progress indicators.
    #[napi(getter)]
    pub fn numeric_value(&self) -> Option<f64> {
        self.data.numeric_value
    }

    /// Minimum numeric value for bounded controls (slider, spin button).
    #[napi(getter)]
    pub fn min_value(&self) -> Option<f64> {
        self.data.min_value
    }

    /// Maximum numeric value for bounded controls (slider, spin button).
    #[napi(getter)]
    pub fn max_value(&self) -> Option<f64> {
        self.data.max_value
    }

    /// Platform-assigned identifier that is stable across queries for the
    /// same element while its app runs. On Linux, and on Windows for an
    /// element with a window of its own (identified by its window handle),
    /// it changes when the app restarts. Not available on every platform /
    /// every widget.
    #[napi(getter)]
    pub fn stable_id(&self) -> Option<String> {
        self.data.stable_id.clone()
    }

    /// Process ID of the owning application.
    #[napi(getter)]
    pub fn pid(&self) -> Option<u32> {
        self.data.pid
    }

    /// Names of actions the element advertises (e.g. `["press", "focus"]`).
    /// Use `Locator.performAction(name)` to invoke a custom action, or the
    /// named convenience methods (`press`, `toggle`, etc.) for the common
    /// ones.
    #[napi(getter)]
    pub fn actions(&self) -> Vec<String> {
        self.data.actions.clone()
    }

    /// Screen-coordinate bounding rectangle, or `null` for virtual /
    /// off-screen elements that do not have a physical position.
    #[napi(getter)]
    pub fn bounds(&self) -> Option<Rect> {
        self.data.bounds.map(Into::into)
    }

    /// Platform-specific raw data attached to this element, as a plain JS
    /// object. Keys are provider-defined (e.g. `ax_role`/`ax_subrole` on macOS,
    /// `uia_control_type` on Windows). Values are JSON-compatible — strings,
    /// numbers, booleans, arrays, nested objects. Intended for debugging and
    /// platform-specific queries.
    #[napi(getter, ts_return_type = "Record<string, unknown>")]
    pub fn raw(&self) -> serde_json::Value {
        // Build a JSON Object from the raw HashMap. napi's serde-json
        // integration converts this to a plain JS object when returned.
        let map: serde_json::Map<String, serde_json::Value> = self
            .data
            .raw
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        serde_json::Value::Object(map)
    }

    /// `true` if the element is interactive (not greyed out or disabled).
    #[napi(getter)]
    pub fn enabled(&self) -> bool {
        self.data.states.enabled
    }

    /// `true` if the element is currently rendered on screen (not hidden,
    /// not clipped off the viewport).
    #[napi(getter)]
    pub fn visible(&self) -> bool {
        self.data.states.visible
    }

    /// Why the element is not visible: `"scrolled_out"` (outside a scrolling
    /// ancestor's viewport, so `scrollIntoView()` can fix it),
    /// `"window_minimized"`, `"not_showing"` (the platform says it is not
    /// drawn without saying why) or `"unknown"`. `null` exactly when
    /// `visible` is `true`.
    #[napi(getter)]
    pub fn hidden_reason(&self) -> Option<String> {
        self.data
            .states
            .hidden_reason
            .map(|r| r.to_snake_case().to_string())
    }

    /// `true` if the element currently has keyboard focus.
    #[napi(getter)]
    pub fn focused(&self) -> bool {
        self.data.states.focused
    }

    /// `true` if the element is the active (foreground) window — the window
    /// that currently receives the user's input. Meaningful for window-like
    /// elements (windows, dialogs); `false` elsewhere. Distinct from
    /// `focused`, which is element-level keyboard focus.
    #[napi(getter)]
    pub fn active(&self) -> bool {
        self.data.states.active
    }

    /// Tri-state checked value for checkboxes, toggle buttons, and menu items:
    /// `"on"`, `"off"`, `"mixed"`, or `null` if the element is not toggleable.
    #[napi(getter)]
    pub fn checked(&self) -> Option<String> {
        self.data
            .states
            .checked
            .map(|t| toggled_to_str(t).to_string())
    }

    /// `true` if the element is selected (list item, tab, row).
    #[napi(getter)]
    pub fn selected(&self) -> bool {
        self.data.states.selected
    }

    /// `true` / `false` for expandable elements (disclosures, menus, tree
    /// items); `null` if the element is not expandable.
    #[napi(getter)]
    pub fn expanded(&self) -> Option<bool> {
        self.data.states.expanded
    }

    /// `true` if the element accepts text editing (text field, text area,
    /// rich-text region).
    #[napi(getter)]
    pub fn editable(&self) -> bool {
        self.data.states.editable
    }

    /// `true` if the element can receive keyboard focus (distinct from
    /// `focused`, which reports the current state).
    #[napi(getter)]
    pub fn focusable(&self) -> bool {
        self.data.states.focusable
    }

    /// `true` if the element is a modal dialog that blocks interaction with
    /// the rest of the app.
    #[napi(getter)]
    pub fn modal(&self) -> bool {
        self.data.states.modal
    }

    /// `true` for form fields that are marked required.
    #[napi(getter)]
    pub fn required(&self) -> bool {
        self.data.states.required
    }

    /// `true` if the element is loading or otherwise indicating a busy
    /// state (progress indicator, spinner region).
    #[napi(getter)]
    pub fn busy(&self) -> bool {
        self.data.states.busy
    }

    /// `true` for a password (secure text) field. The role stays
    /// `text_field`. Its contents are read like any other field's unless
    /// `setProtectedContentReads(false)` is in effect.
    #[napi(getter)]
    pub fn password(&self) -> bool {
        self.data.states.password
    }

    /// `true` if the contents were left unread because protected content
    /// reads are off. `value` is then `null` whether or not the field is
    /// empty. Set on password fields, and on elements whose kind could not
    /// be read.
    #[napi(getter)]
    pub fn content_withheld(&self) -> bool {
        self.data.states.content_withheld
    }

    /// Whether the window is minimized, or `null` if unknown / not a window.
    /// A platform that cannot report the state says `null` rather than
    /// guessing `false`.
    #[napi(getter)]
    pub fn minimized(&self) -> Option<bool> {
        self.data.states.minimized
    }

    /// Whether the window is maximized, or `null` if unknown / not a window.
    #[napi(getter)]
    pub fn maximized(&self) -> Option<bool> {
        self.data.states.maximized
    }

    /// Whether the window is fullscreen, or `null` if unknown / not a window.
    #[napi(getter)]
    pub fn fullscreen(&self) -> Option<bool> {
        self.data.states.fullscreen
    }

    /// Size of a table, grid or tree grid, on the container: `{ rowCount,
    /// columnCount }`, each a number, `'unknown'` (virtualized content), or
    /// `null` when not reported. `null` when the element has no table
    /// semantics.
    #[napi(getter)]
    pub fn table(&self) -> Option<TableInfo> {
        self.data.table.map(Into::into)
    }

    /// Position of a table cell, including header cells: 0-based `row` /
    /// `column`, `rowSpan` / `columnSpan`, and `header` (`'column'`, `'row'`
    /// or `null`). Each field is `null` when not reported. `null` when the
    /// element is not a cell.
    #[napi(getter)]
    pub fn cell(&self) -> Option<CellInfo> {
        self.data.cell.map(Into::into)
    }

    /// Position of a table or tree-grid row: `{ index }`, 0-based (header
    /// rows count). `null` when the element is not a row.
    #[napi(getter)]
    pub fn table_row(&self) -> Option<RowInfo> {
        self.data.table_row.map(Into::into)
    }

    /// Position of an item in a list, tree, tab list or radio group: 0-based
    /// `index`, `size` (a number, `'unknown'` or `null`) and 0-based tree
    /// `depth`. `null` when the element is not a collection item.
    #[napi(getter)]
    pub fn collection(&self) -> Option<CollectionInfo> {
        self.data.collection.map(Into::into)
    }

    /// A heading's level, `1` for a top-level heading (a level, not an
    /// index); `null` on a non-heading or when not reported.
    #[napi(getter)]
    pub fn heading_level(&self) -> Option<u32> {
        self.data.heading_level
    }

    /// Which landmark a `landmark` element is, as its ARIA role (`'main'`,
    /// `'navigation'`, `'contentinfo'`, ...); `null` on every other role.
    #[napi(getter)]
    pub fn landmark_type(&self) -> Option<String> {
        self.data
            .landmark_type
            .map(|l| crate::types::landmark_name(l).to_string())
    }

    /// The ARIA role web content declares, verbatim; `null` outside web
    /// content and on macOS.
    #[napi(getter)]
    pub fn web_role(&self) -> Option<String> {
        self.data.web_role.clone()
    }

    /// A link's target URL; `null` on a non-link or when not reported.
    #[napi(getter)]
    pub fn link_url(&self) -> Option<String> {
        self.data.link_url.clone()
    }

    /// A text input's hint text; `null` when not reported, and always on
    /// Windows UI Automation.
    #[napi(getter)]
    pub fn placeholder(&self) -> Option<String> {
        self.data.placeholder.clone()
    }

    /// Live-region settings; `null` when the element has none.
    #[napi(getter)]
    pub fn live_region(&self) -> Option<crate::types::LiveRegionInfo> {
        self.data.live_region.clone().map(Into::into)
    }

    /// The elements this one is related to, by kind, in the order asked for:
    /// `[{ kind, elements }]`. No `kinds` asks for every kind this platform
    /// reports. A kind it never reports rejects with
    /// `UnsupportedError` naming it; a reported kind with no targets
    /// has an empty `elements`.
    #[napi(ts_return_type = "Promise<Relation[]>")]
    pub fn relations(
        &self,
        kinds: Option<Vec<String>>,
    ) -> napi::Result<AsyncTask<Blocking<Vec<Relation>>>> {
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
            .map_err(map_err)?;
        let el = self.core();
        Ok(AsyncTask::new(Blocking::new(move || {
            Ok(el
                .relations(&kinds)?
                .into_iter()
                .map(|r| Relation {
                    kind: r.kind.to_snake_case().to_string(),
                    elements: r.elements.into_iter().map(Element::from_core).collect(),
                })
                .collect())
        })))
    }

    // ── Async navigation ────────────────────────────────────────────────

    /// Get direct children (lazy — each call re-queries the provider).
    #[napi(ts_return_type = "Promise<Element[]>")]
    pub fn children(&self) -> AsyncTask<ChildrenTask> {
        AsyncTask::new(ChildrenTask {
            data: self.data.clone(),
            provider: self.provider.clone(),
        })
    }

    /// Get the parent element, or `null` if this is the root.
    #[napi(ts_return_type = "Promise<Element | null>")]
    pub fn parent(&self) -> AsyncTask<ParentTask> {
        AsyncTask::new(ParentTask {
            data: self.data.clone(),
            provider: self.provider.clone(),
        })
    }

    /// Subscribe to accessibility events for this element (typically an app),
    /// with the same options and result as `App.subscribe`: resolves to an
    /// EventEmitter `Subscription`. `options.kinds` keeps only those event
    /// types (`'announcement'`, `'focusChanged'`); a type this platform never
    /// sends rejects with `UnsupportedError` at once. `options.buffer`
    /// bounds the queue (default 4096 events, oldest dropped first).
    /// `options.signal` closes the subscription when aborted.
    ///
    /// `index.js` replaces this method on the prototype; the native function
    /// it wraps takes `(kinds, buffer)` positionally and resolves to the
    /// internal `_NativeSubscription`.
    #[napi(
        ts_args_type = "options?: SubscribeOptions | null",
        ts_return_type = "Promise<Subscription>"
    )]
    pub fn subscribe(
        &self,
        kinds: Option<Vec<String>>,
        buffer: Option<f64>,
    ) -> AsyncTask<SubscribeTask> {
        AsyncTask::new(SubscribeTask {
            data: self.data.clone(),
            provider: self.provider.clone(),
            options: crate::subscription::subscribe_options(kinds, buffer),
        })
    }

    /// Read the subtree into a bounded capture: every node read, pre-order,
    /// with which limits cut it. Read breadth-first, so when `maxNodes` cuts,
    /// the top of the tree is complete. `detail` adds `'text'`,
    /// `'formatting'` (text plus its attribute runs, at most `maxRuns` in
    /// total) and/or `'relations'`. `timeout` (ms) resolves with what was
    /// read when it runs out, with `truncated.byTime`; calling `cancel()` on
    /// the `cancel` token does the same, with `truncated.byCancel`.
    #[napi(
        ts_args_type = "options?: CaptureOptions | null",
        ts_return_type = "Promise<Capture>"
    )]
    pub fn capture(
        &self,
        options: Option<crate::capture::CaptureOptions>,
    ) -> napi::Result<AsyncTask<crate::text::Blocking<crate::capture::Capture>>> {
        let options = crate::capture::parse_options(options)?;
        let el = self.core();
        Ok(AsyncTask::new(crate::text::Blocking::new(move || {
            el.capture(&options).map(Into::into)
        })))
    }

    /// Create a `Locator` that searches inside this element. Synchronous:
    /// nothing is searched until the locator is used.
    ///
    /// Matches descendants, never this element itself. The selector is
    /// searched again on every use, but this element is not: once it is
    /// removed or replaced, using the locator rejects with
    /// `ElementStaleError` at once, `exists()` included. `waitDetached` and
    /// `waitHidden` instead resolve when this element was removed or its
    /// process is gone.
    ///
    /// A virtualized list can reuse one node for another record. The node is
    /// then still live, so read the element again before acting on it if its
    /// list may have scrolled or refreshed.
    #[napi]
    pub fn locator(&self, selector: String) -> crate::locator::Locator {
        crate::locator::Locator::from_inner(xa11y::Locator::new_for_element(
            self.provider.clone(),
            self.data.clone(),
            &selector,
        ))
    }

    /// Capture the subtree rooted at this element as a recursive snapshot.
    ///
    /// `maxDepth` limits traversal depth: `0` = only this node (no children),
    /// `1` = node + direct children, and so on. Omit for the full subtree.
    #[napi(
        ts_args_type = "maxDepth?: number | null",
        ts_return_type = "Promise<TreeNode>"
    )]
    pub fn tree(&self, max_depth: Option<f64>) -> napi::Result<AsyncTask<TreeTask>> {
        let max_depth = crate::types::checked_depth(max_depth)?;
        Ok(AsyncTask::new(TreeTask {
            data: self.data.clone(),
            provider: self.provider.clone(),
            max_depth,
            process_scope: false,
        }))
    }

    /// Render the subtree rooted at this element as an indented string.
    ///
    /// Returns the string without printing it. Same depth semantics as `tree()`.
    #[napi(
        ts_args_type = "maxDepth?: number | null",
        ts_return_type = "Promise<string>"
    )]
    pub fn dump(&self, max_depth: Option<f64>) -> napi::Result<AsyncTask<DumpTask>> {
        let max_depth = crate::types::checked_depth(max_depth)?;
        Ok(AsyncTask::new(DumpTask {
            data: self.data.clone(),
            provider: self.provider.clone(),
            max_depth,
            process_scope: false,
        }))
    }

    // ── Text, tables and selection (live reads) ─────────────────────────

    /// This element's text, read by range: caret, selection, ranges,
    /// rendered lines, geometry and formatting. Offsets are UTF-16 code
    /// units.
    ///
    /// Reads nothing yet, like `Locator.text()`. The returned `Text` stays
    /// bound to this element: every read first checks the element is still
    /// live (rejecting with `ElementStaleError` if not), and rejects with
    /// `ActionNotSupportedError` when the element has no text interface.
    /// Use `Locator.text()` to re-resolve on every read.
    #[napi]
    pub fn text(&self) -> Text {
        Text::from_core(self.core().text())
    }

    /// On a table: the cell at 0-based `row` / `column`. A slot covered by a
    /// merged cell resolves to the merged cell. `null` when the slot is out
    /// of range or not realized; content is never realized implicitly.
    #[napi(
        ts_args_type = "row: number, column: number",
        ts_return_type = "Promise<Element | null>"
    )]
    pub fn cell_at(
        &self,
        row: f64,
        column: f64,
    ) -> napi::Result<AsyncTask<Blocking<Option<Element>>>> {
        let row = checked_offset(row, "row")?;
        let column = checked_offset(column, "column")?;
        let el = self.core();
        Ok(AsyncTask::new(Blocking::new(move || {
            Ok(el.cell_at(row, column)?.map(Element::from_core))
        })))
    }

    /// On a table: its column header cells.
    #[napi(ts_return_type = "Promise<Element[]>")]
    pub fn column_headers(&self) -> AsyncTask<Blocking<Vec<Element>>> {
        self.elements_task(|el| el.column_headers())
    }

    /// On a table: its row header cells.
    #[napi(ts_return_type = "Promise<Element[]>")]
    pub fn row_headers(&self) -> AsyncTask<Blocking<Vec<Element>>> {
        self.elements_task(|el| el.row_headers())
    }

    /// On a cell: the column header cells that head it.
    #[napi(ts_return_type = "Promise<Element[]>")]
    pub fn column_header_cells(&self) -> AsyncTask<Blocking<Vec<Element>>> {
        self.elements_task(|el| el.column_header_cells())
    }

    /// On a cell: the row header cells that head it.
    #[napi(ts_return_type = "Promise<Element[]>")]
    pub fn row_header_cells(&self) -> AsyncTask<Blocking<Vec<Element>>> {
        self.elements_task(|el| el.row_header_cells())
    }

    /// On a list, tree, table or tab list: the selected items (rows or
    /// cells, whichever the platform reports).
    #[napi(ts_return_type = "Promise<Element[]>")]
    pub fn selected_items(&self) -> AsyncTask<Blocking<Vec<Element>>> {
        self.elements_task(|el| el.selected_items())
    }

    // ── Identity and liveness ───────────────────────────────────────────

    /// Whether `other` names the same platform node. Two elements found
    /// separately compare equal when they are one node; two that merely share
    /// a role and name do not. Rejects with `ElementStaleError` (reason
    /// `evicted`) when either handle is no longer held by the provider.
    #[napi(ts_return_type = "Promise<boolean>")]
    pub fn same_as(&self, other: &Element) -> AsyncTask<Blocking<bool>> {
        let a = self.core();
        let b = other.core();
        AsyncTask::new(Blocking::new(move || a.same_as(&b)))
    }

    /// Prove this element still names the node it was found as: the node
    /// exists, its process is the same instance, and it reports the role it
    /// had. Rejects with `ElementStaleError` and the `reason` otherwise. Every
    /// action runs this check first.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn check_alive(&self) -> AsyncTask<Blocking<()>> {
        let el = self.core();
        AsyncTask::new(Blocking::new(move || el.check_alive()))
    }

    // ── Actions (act on the captured snapshot — do not re-resolve) ──────

    /// Click / invoke this element. Acts on the captured snapshot — does
    /// not re-resolve.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn press(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Press,
        ))
    }

    /// Move keyboard focus to this element. Acts on the captured snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn focus(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Focus,
        ))
    }

    /// Remove keyboard focus from this element. Acts on the captured
    /// snapshot.
    ///
    /// Not supported on Linux or Windows — on those platforms this rejects
    /// with `ActionNotSupportedError`.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn blur(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Blur,
        ))
    }

    /// Toggle a two- or three-state control (checkbox, switch, toggle
    /// button). Acts on the captured snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn toggle(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Toggle,
        ))
    }

    /// Expand a disclosure, menu, or tree item. Acts on the captured
    /// snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn expand(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Expand,
        ))
    }

    /// Collapse a disclosure, menu, or tree item. Acts on the captured
    /// snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn collapse(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Collapse,
        ))
    }

    /// Select this element (list item, tab, row). Acts on the captured
    /// snapshot.
    #[napi(js_name = "select", ts_return_type = "Promise<void>")]
    pub fn select_(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Select,
        ))
    }

    /// Open this element's context menu. Acts on the captured snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn show_menu(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::ShowMenu,
        ))
    }

    /// Scroll this element into the visible area. Acts on the captured
    /// snapshot.
    ///
    /// Uses `AXScrollToVisible` on macOS when the element advertises it and
    /// rejects with `ActionNotSupported` otherwise; `Component.ScrollTo` on
    /// Linux; `ScrollItemPattern` on Windows.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn scroll_into_view(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::ScrollIntoView,
        ))
    }

    /// Increment a numeric value (slider, spin button) by its platform step.
    /// Acts on the captured snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn increment(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Increment,
        ))
    }

    /// Decrement a numeric value (slider, spin button) by its platform step.
    /// Acts on the captured snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn decrement(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Decrement,
        ))
    }

    /// Set the text value of this element. Replaces the entire value rather
    /// than inserting at the caret — use `typeText` for insertion. Acts on
    /// the captured snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_value(&self, value: String) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::with_text(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::SetValue,
            value,
        ))
    }

    /// Set the numeric value of this element (slider, spin button). Acts on
    /// the captured snapshot.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_numeric_value(&self, value: f64) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::with_num(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::SetNumericValue,
            value,
        ))
    }

    /// Type `text` at the current caret position. Acts on the captured
    /// snapshot.
    ///
    /// Uses the platform accessibility API — never simulates keyboard events.
    /// For synthesised keystrokes (global shortcuts, drag gestures), use the
    /// `InputSim` surface instead.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn type_text(&self, text: String) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::with_text(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::TypeText,
            text,
        ))
    }

    /// Select a text range: `selectText(start, end)` or `selectText({ start,
    /// end })`. Offsets are 0-based UTF-16 code units, the unit JS string
    /// indices use. Rejects with `InvalidActionDataError` if `start > end`
    /// and `InvalidTextRangeError` for a range past the end of the text or
    /// splitting a surrogate pair (on backends that check; Linux does). Acts
    /// on the captured snapshot.
    #[napi(
        ts_args_type = "startOrRange: number | TextRange, end?: number | null",
        ts_return_type = "Promise<void>"
    )]
    pub fn select_text(
        &self,
        start_or_range: napi::Either<f64, TextRange>,
        end: Option<f64>,
    ) -> napi::Result<AsyncTask<ElementActionTask>> {
        let (start, end) = parse_select_range(start_or_range, end)?;
        Ok(AsyncTask::new(ElementActionTask::with_range(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::SelectText,
            start,
            end,
        )))
    }

    /// Perform a custom action by its snake_case name. Acts on the captured
    /// snapshot.
    ///
    /// Use this for actions the element advertises in its `actions` list
    /// that don't have a dedicated method. Rejects with
    /// `ActionNotSupportedError` if the element does not advertise `action`.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn perform_action(&self, action: String) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::with_text(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::PerformAction,
            action,
        ))
    }

    // ── Window management (act on the captured snapshot) ──────────────

    /// Activate this window: bring it to the foreground and give it focus.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn activate(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Activate,
        ))
    }

    /// Minimize this window.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn minimize(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Minimize,
        ))
    }

    /// Maximize this window.
    ///
    /// Distinct from `enterFullscreen`: this drives the platform's maximized
    /// state, not native fullscreen. Rejects with `UnsupportedError`
    /// where no accessible maximize exists (macOS).
    #[napi(ts_return_type = "Promise<void>")]
    pub fn maximize(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Maximize,
        ))
    }

    /// Put this window in native fullscreen (macOS `AXFullScreen`).
    ///
    /// Distinct from `maximize`; `restore` leaves fullscreen. Rejects with
    /// `UnsupportedError` where the platform has no fullscreen
    /// accessibility API (Windows/Linux).
    #[napi(ts_return_type = "Promise<void>")]
    pub fn enter_fullscreen(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::EnterFullscreen,
        ))
    }

    /// Restore this window to its normal state (from
    /// minimized/maximized/fullscreen).
    #[napi(ts_return_type = "Promise<void>")]
    pub fn restore(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Restore,
        ))
    }

    /// Close this window.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn close(&self) -> AsyncTask<ElementActionTask> {
        AsyncTask::new(ElementActionTask::nullary(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::Close,
        ))
    }

    /// Move this window to the given desktop coordinates (top-left
    /// origin, the same space as `bounds`). Rejects with
    /// `InvalidActionDataError` unless both coordinates are finite whole
    /// numbers in the 32-bit signed range.
    #[napi(
        ts_args_type = "x: number, y: number",
        ts_return_type = "Promise<void>"
    )]
    pub fn move_to(&self, x: f64, y: f64) -> napi::Result<AsyncTask<ElementActionTask>> {
        let x = crate::checked_window_coord(x, "x")?;
        let y = crate::checked_window_coord(y, "y")?;
        Ok(AsyncTask::new(ElementActionTask::with_point(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::MoveTo,
            x,
            y,
        )))
    }

    /// Resize this window to the given desktop width and height. Rejects
    /// with `InvalidActionDataError` unless both dimensions are positive
    /// whole numbers (and no larger than the 32-bit unsigned range).
    #[napi(
        ts_args_type = "width: number, height: number",
        ts_return_type = "Promise<void>"
    )]
    pub fn resize_to(&self, width: f64, height: f64) -> napi::Result<AsyncTask<ElementActionTask>> {
        let width = crate::checked_window_dimension(width, "width")?;
        let height = crate::checked_window_dimension(height, "height")?;
        Ok(AsyncTask::new(ElementActionTask::with_size(
            self.data.clone(),
            self.provider.clone(),
            ElementActionKind::ResizeTo,
            width,
            height,
        )))
    }
}

// ── Task implementations ────────────────────────────────────────────────

pub struct ChildrenTask {
    data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
}

impl ChildrenTask {
    pub(crate) fn new(data: xa11y::ElementData, provider: Arc<dyn xa11y::Provider>) -> Self {
        Self { data, provider }
    }
}

impl Task for ChildrenTask {
    type Output = Vec<xa11y::ElementData>;
    type JsValue = Vec<Element>;

    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.provider
            .get_children(Some(&self.data))
            .map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output
            .into_iter()
            .map(|d| Element::new(d, self.provider.clone()))
            .collect())
    }
}

pub struct ParentTask {
    data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
}

impl Task for ParentTask {
    type Output = Option<xa11y::ElementData>;
    type JsValue = Option<Element>;

    fn compute(&mut self) -> napi::Result<Self::Output> {
        self.provider.get_parent(&self.data).map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output.map(|d| Element::new(d, self.provider.clone())))
    }
}

pub struct SubscribeTask {
    data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
    /// The parsed options, or why they were refused: `compute` rejects with
    /// that before subscribing.
    options: xa11y::Result<xa11y::SubscribeOptions>,
}

impl Task for SubscribeTask {
    type Output = xa11y::Subscription;
    type JsValue = NativeSubscription;

    fn compute(&mut self) -> napi::Result<Self::Output> {
        let options = self.options.clone().map_err(map_err)?;
        xa11y::subscribe_with(&*self.provider, &self.data, &options).map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        // `compute` only ran past `?` on `Ok` options.
        let options = self.options.clone().unwrap_or_default();
        Ok(NativeSubscription::with_options(
            output,
            self.provider.clone(),
            &options,
        ))
    }
}

pub struct TreeTask {
    data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
    max_depth: Option<usize>,
    process_scope: bool,
}

impl TreeTask {
    pub fn new_for_app(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        max_depth: Option<usize>,
    ) -> Self {
        let mut task = Self::new(data, provider, max_depth);
        task.process_scope = true;
        task
    }

    pub fn new(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        max_depth: Option<usize>,
    ) -> Self {
        Self {
            data,
            provider,
            max_depth,
            process_scope: false,
        }
    }
}

impl Task for TreeTask {
    type Output = xa11y::TreeNode;
    type JsValue = TreeNode;

    fn compute(&mut self) -> napi::Result<Self::Output> {
        if self.process_scope {
            return xa11y::App::from_data(self.provider.clone(), self.data.clone())
                .tree(self.max_depth)
                .map_err(map_err);
        }
        let element = xa11y::Element::new(self.data.clone(), self.provider.clone());
        element.tree(self.max_depth).map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output.into())
    }
}

pub struct DumpTask {
    data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
    max_depth: Option<usize>,
    process_scope: bool,
}

impl DumpTask {
    pub fn new_for_app(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        max_depth: Option<usize>,
    ) -> Self {
        let mut task = Self::new(data, provider, max_depth);
        task.process_scope = true;
        task
    }

    pub fn new(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        max_depth: Option<usize>,
    ) -> Self {
        Self {
            data,
            provider,
            max_depth,
            process_scope: false,
        }
    }
}

impl Task for DumpTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> napi::Result<Self::Output> {
        if self.process_scope {
            return xa11y::App::from_data(self.provider.clone(), self.data.clone())
                .dump(self.max_depth)
                .map_err(map_err);
        }
        let element = xa11y::Element::new(self.data.clone(), self.provider.clone());
        element.dump(self.max_depth).map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(output)
    }
}

// ── Element action task ────────────────────────────────────────────────

#[derive(Clone, Copy)]
pub enum ElementActionKind {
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

/// One relation kind and its targets (`Element.relations`). Output only:
/// it holds `Element` instances, which JS cannot construct.
#[napi(object, object_from_js = false)]
pub struct Relation {
    /// The kind: `'labelled_by'`, `'controls'`, `'flows_to'`, ...
    pub kind: String,
    /// The related elements, possibly none.
    pub elements: Vec<Element>,
}

pub struct ElementActionTask {
    data: xa11y::ElementData,
    provider: Arc<dyn xa11y::Provider>,
    kind: ElementActionKind,
    text: Option<String>,
    num: Option<f64>,
    range: Option<(u32, u32)>,
    point: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
}

impl ElementActionTask {
    fn nullary(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        kind: ElementActionKind,
    ) -> Self {
        Self {
            data,
            provider,
            kind,
            text: None,
            num: None,
            range: None,
            point: None,
            size: None,
        }
    }
    fn with_text(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        kind: ElementActionKind,
        text: String,
    ) -> Self {
        Self {
            data,
            provider,
            kind,
            text: Some(text),
            num: None,
            range: None,
            point: None,
            size: None,
        }
    }
    fn with_num(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        kind: ElementActionKind,
        num: f64,
    ) -> Self {
        Self {
            data,
            provider,
            kind,
            text: None,
            num: Some(num),
            range: None,
            point: None,
            size: None,
        }
    }
    fn with_range(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        kind: ElementActionKind,
        start: u32,
        end: u32,
    ) -> Self {
        Self {
            data,
            provider,
            kind,
            text: None,
            num: None,
            range: Some((start, end)),
            point: None,
            size: None,
        }
    }
    fn with_point(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        kind: ElementActionKind,
        x: i32,
        y: i32,
    ) -> Self {
        Self {
            data,
            provider,
            kind,
            text: None,
            num: None,
            range: None,
            point: Some((x, y)),
            size: None,
        }
    }
    fn with_size(
        data: xa11y::ElementData,
        provider: Arc<dyn xa11y::Provider>,
        kind: ElementActionKind,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            data,
            provider,
            kind,
            text: None,
            num: None,
            range: None,
            point: None,
            size: Some((width, height)),
        }
    }
}

impl Task for ElementActionTask {
    type Output = ();
    type JsValue = ();

    fn compute(&mut self) -> napi::Result<Self::Output> {
        let element = xa11y::Element::new(self.data.clone(), self.provider.clone());
        let r = match self.kind {
            ElementActionKind::Press => element.press(),
            ElementActionKind::Focus => element.focus(),
            ElementActionKind::Blur => element.blur(),
            ElementActionKind::Toggle => element.toggle(),
            ElementActionKind::Expand => element.expand(),
            ElementActionKind::Collapse => element.collapse(),
            ElementActionKind::Select => element.select(),
            ElementActionKind::ShowMenu => element.show_menu(),
            ElementActionKind::ScrollIntoView => element.scroll_into_view(),
            ElementActionKind::Increment => element.increment(),
            ElementActionKind::Decrement => element.decrement(),
            ElementActionKind::SetValue => element.set_value(self.text.as_deref().unwrap_or("")),
            ElementActionKind::SetNumericValue => {
                element.set_numeric_value(self.num.unwrap_or(0.0))
            }
            ElementActionKind::TypeText => element.type_text(self.text.as_deref().unwrap_or("")),
            ElementActionKind::SelectText => {
                let (s, e) = self.range.unwrap_or((0, 0));
                element.select_text(s, e)
            }
            ElementActionKind::PerformAction => {
                element.perform_action(self.text.as_deref().unwrap_or(""))
            }
            ElementActionKind::Activate => element.activate(),
            ElementActionKind::Minimize => element.minimize(),
            ElementActionKind::Maximize => element.maximize(),
            ElementActionKind::EnterFullscreen => element.enter_fullscreen(),
            ElementActionKind::Restore => element.restore(),
            ElementActionKind::Close => element.close(),
            ElementActionKind::MoveTo => {
                // `(0, 0)` is a valid coordinate, so a missing payload must
                // fail loudly rather than silently relocate the window
                // (tenet 1). The public `move_to` always supplies a point;
                // reaching here is a task-construction bug.
                let (x, y) = self.point.ok_or_else(|| {
                    napi::Error::from_reason("MoveTo task requires a point payload")
                })?;
                element.move_to(x, y)
            }
            ElementActionKind::ResizeTo => {
                let (w, h) = self.size.ok_or_else(|| {
                    napi::Error::from_reason("ResizeTo task requires a size payload")
                })?;
                element.resize_to(w, h)
            }
        };
        r.map_err(map_err)
    }

    fn resolve(&mut self, _env: Env, _output: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(())
    }
}
