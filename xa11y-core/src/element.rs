use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::provider::Provider;
use crate::role::Role;

/// Declare a reader/writer struct pair from one field list.
///
/// `#[non_exhaustive]` gives *readers* a stability guarantee: adding a field
/// does not break a consumer that only reads one. *Writers* need the opposite
/// — a new field should stop their build until they have decided what it
/// means. Two types satisfy both, but only if their field sets cannot drift,
/// which is what this macro enforces: there is one list, so a field cannot be
/// added to one type and defaulted in the other.
///
/// The reader gets the doc comments, serde attributes, and `#[non_exhaustive]`.
/// The writer gets the bare fields and stays exhaustive, so a struct literal
/// in another crate fails to compile the moment the list grows.
macro_rules! reader_writer_pair {
    (
        $(#[$reader_meta:meta])*
        pub struct $reader:ident;

        $(#[$writer_meta:meta])*
        pub struct $writer:ident;

        fields {
            $(
                $(#[$field_meta:meta])*
                pub $field:ident : $ty:ty,
            )*
        }
    ) => {
        $(#[$reader_meta])*
        #[non_exhaustive]
        pub struct $reader {
            $(
                $(#[$field_meta])*
                pub $field: $ty,
            )*
        }

        $(#[$writer_meta])*
        #[doc(hidden)]
        pub struct $writer {
            $(pub $field: $ty,)*
        }

        impl From<$writer> for $reader {
            fn from(parts: $writer) -> Self {
                // Destructured, not field-by-field: both halves come from the
                // macro's single field list, so neither can gain a field the
                // other silently defaults.
                let $writer { $($field,)* } = parts;
                Self { $($field,)* }
            }
        }
    };
}

// The same pair, for a reader whose fields carry an invariant the type
// cannot express. `normalize` runs on every value a writer converts into and
// on every value serde reads (the reader deserializes through the writer), so
// neither a provider nor older JSON can hand a consumer a contradictory one.
macro_rules! reader_writer_pair_normalized {
    (
        normalize = $normalize:path;
        deserialize_from = $from:literal;

        $(#[$reader_meta:meta])*
        pub struct $reader:ident;

        $(#[$writer_meta:meta])*
        pub struct $writer:ident;

        fields {
            $(
                $(#[$field_meta:meta])*
                pub $field:ident : $ty:ty,
            )*
        }
    ) => {
        $(#[$reader_meta])*
        #[serde(from = $from)]
        #[non_exhaustive]
        pub struct $reader {
            $(
                $(#[$field_meta])*
                pub $field: $ty,
            )*
        }

        $(#[$writer_meta])*
        #[doc(hidden)]
        #[derive(Deserialize)]
        pub struct $writer {
            $(
                $(#[$field_meta])*
                pub $field: $ty,
            )*
        }

        impl From<$writer> for $reader {
            fn from(parts: $writer) -> Self {
                let $writer { $($field,)* } = parts;
                let mut out = Self { $($field,)* };
                $normalize(&mut out);
                out
            }
        }
    };
}

// Importable by path from sibling modules (`Event` uses it too).
pub(crate) use reader_writer_pair;

reader_writer_pair! {
    /// The raw data for a single element in an accessibility tree.
    ///
    /// This is the underlying data struct. Most consumers should use
    /// [`Element`], which wraps `ElementData` with a provider reference for
    /// lazy navigation. `ElementData` is used directly by provider
    /// implementors.
    ///
    /// `#[non_exhaustive]`: this is the type that grows every time the
    /// normalized element model learns a new property, so adding a field must
    /// not break the consumers that only ever *read* one. Providers, which
    /// *write* one, get the opposite guarantee from [`ElementParts`].
    ///
    /// Build a partial element (an event target, a test fixture) with
    /// [`ElementData::for_role`] and assign what you have:
    ///
    /// ```
    /// # use xa11y_core::{ElementData, Role};
    /// let mut data = ElementData::for_role(Role::Button);
    /// data.name = Some("Submit".to_string());
    /// ```
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ElementData;

    /// Every field a provider must decide on when it builds a *complete*
    /// element from a platform node.
    ///
    /// Deliberately exhaustive: a struct literal in `xa11y-linux`,
    /// `xa11y-macos`, or `xa11y-windows` stops compiling the moment a field
    /// is added, which is the only thing that forces a per-platform decision
    /// instead of a silent `None` on every backend.
    ///
    /// Paths that are partial by nature — an event target with no bounds, a
    /// test fixture — should use [`ElementData::for_role`] instead and accept
    /// that a new field arrives there as its default.
    ///
    /// Not public API (`#[doc(hidden)]`). Because a new field here is a
    /// compile error in the sibling provider crates, they pin `xa11y-core`
    /// with `=` rather than a caret requirement — see the workspace
    /// `Cargo.toml`.
    #[allow(
        clippy::exhaustive_structs,
        reason = "This type IS the completeness guard. Literal construction \
                  from the provider crates is exactly what makes a new \
                  ElementData field fail their build until each platform maps \
                  it; #[non_exhaustive] here would delete the property it \
                  exists for."
    )]
    #[derive(Debug, Clone)]
    pub struct ElementParts;

    fields {
        /// Element role
        pub role: Role,

        /// Human-readable name (title, label).
        ///
        /// Stripped of Unicode bidi format controls (LRM, RLM, embeddings,
        /// overrides, isolates) so equality assertions match the logical text.
        /// The unstripped platform string is preserved in [`Self::raw`] under the
        /// platform-native key (e.g. `AXTitle` on macOS, `atspi_name` on Linux,
        /// `uia_name` on Windows). See [`crate::text::strip_bidi`].
        pub name: Option<String>,

        /// Current value (text content, slider position, etc.).
        ///
        /// Stripped of Unicode bidi format controls. The unstripped platform
        /// string is preserved in [`Self::raw`] (`AXValue` on macOS, `atspi_value`
        /// on Linux, `uia_value` on Windows). See [`crate::text::strip_bidi`].
        pub value: Option<String>,

        /// Supplementary description (tooltip, help text).
        ///
        /// Stripped of Unicode bidi format controls. The unstripped platform
        /// string is preserved in [`Self::raw`] (`AXDescription`/`AXHelp` on
        /// macOS, `atspi_description` on Linux, `uia_help_text` on Windows).
        /// See [`crate::text::strip_bidi`].
        pub description: Option<String>,

        /// Hint text a text input shows while it is empty, such as "Search".
        /// It is not the value: an empty field with a placeholder has no
        /// `value`.
        ///
        /// Stripped of Unicode bidi format controls. The unstripped platform
        /// string is preserved in [`Self::raw`] (`AXPlaceholderValue` on
        /// macOS, `atspi_placeholder` on Linux, the `placeholder` key of
        /// `ia2_attributes` on the Windows IA2 backend). Always `None` on Windows UI Automation, which
        /// has no placeholder property: Chromium and AccessKit report a
        /// placeholder there as `HelpText`, which is [`Self::description`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub placeholder: Option<String>,

        /// Bounding rectangle in desktop coordinates: physical pixels on
        /// Windows and logical points on macOS and Linux. The origin is the
        /// top-left of the primary display. This is the space accepted by
        /// [`crate::ScreenshotProvider::capture_region`] and by the input layer's
        /// [`crate::input::Point`], so bounds can be fed directly to
        /// `screenshot_element` / `click` without conversion.
        ///
        /// To map into an actual captured image, use
        /// [`crate::Screenshot::desktop_rect_to_image`]. One scalar scale is
        /// insufficient when bounds cross displays or the image was resized.
        pub bounds: Option<Rect>,

        /// Available actions reported by the platform.
        ///
        /// Names are `snake_case` strings — well-known actions use their standard
        /// names (`"press"`, `"toggle"`, `"expand"`, etc.) and platform-specific
        /// actions use their converted names (e.g. macOS `AXCustomThing` →
        /// `"custom_thing"`).
        pub actions: Vec<String>,

        /// Current state flags
        pub states: StateSet,

        /// Numeric value for range controls (sliders, progress bars, spinners).
        pub numeric_value: Option<f64>,

        /// Minimum value for range controls.
        pub min_value: Option<f64>,

        /// Maximum value for range controls.
        pub max_value: Option<f64>,

        /// Size of a table, grid or tree grid. Set on the container.
        /// `None` when the element has no table semantics or the platform
        /// does not expose them. See [`crate::table`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub table: Option<crate::table::TableInfo>,

        /// Row, column and spans of a table cell, including header cells.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cell: Option<crate::table::CellInfo>,

        /// Row index of a table or tree-grid row.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub table_row: Option<crate::table::RowInfo>,

        /// Position in a list, tree, tab list or radio group, and tree depth.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub collection: Option<crate::table::CollectionInfo>,

        /// Heading level, `1` for a top-level heading (a level, not an index:
        /// `1` is h1). `None` on a non-heading, or when the platform does not
        /// report it. See [`crate::semantics`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub heading_level: Option<u32>,

        /// Which landmark a [`Role::Landmark`] element is (`main`,
        /// `navigation`, ...). `None` on every other role.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub landmark_type: Option<crate::semantics::Landmark>,

        /// The web (ARIA) role the platform reports, verbatim (`"tab"`,
        /// `"main"`): UIA `AriaRole`, AT-SPI `xml-roles`. `None` outside web
        /// content and on macOS, which reports no ARIA role.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub web_role: Option<String>,

        /// A link's target URL. `None` on a non-link, or when the platform
        /// does not report it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub link_url: Option<String>,

        /// Live-region settings (politeness, atomic, relevant). `None` when
        /// the element has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub live_region: Option<crate::semantics::LiveRegionInfo>,

        /// Platform-assigned stable identifier for cross-snapshot correlation.
        /// - macOS: `AXIdentifier`, which the app sets and which survives an
        ///   app restart.
        /// - Windows: the element's own native window handle (`hwnd:0x…`)
        ///   when it has one, otherwise its `AutomationId`. The handle is
        ///   valid only while the window exists, and Windows reuses it after
        ///   the window closes. The handle wins because an `AutomationId` is
        ///   unique only when the app makes it so; it is always in
        ///   `raw["automation_id"]`, where it survives a restart.
        /// - Linux: the D-Bus object path, valid only while the app runs. A
        ///   restarted app gives its elements new paths.
        ///
        /// It identifies the same element across snapshots of one running
        /// app. It does not identify an element across app restarts, except
        /// where noted above. Not all elements have one.
        pub stable_id: Option<String>,

        /// Process ID of the application that owns this element.
        pub pid: Option<u32>,

        /// Platform-specific raw data
        pub raw: RawPlatformData,

        /// Opaque handle for the provider to look up the platform object.
        /// Not serialized — only valid within the provider that created it.
        #[serde(skip, default)]
        pub handle: u64,
    }
}

impl ElementData {
    /// An element with the given role and every other field empty.
    ///
    /// `states` starts at [`StateSet::default`] (enabled and visible, nothing
    /// else), and `handle` at `0` — providers assign their own.
    ///
    /// This is the *partial* construction path. A provider translating a real
    /// platform node should use [`ElementParts`] instead, so that a new field
    /// fails its build rather than arriving as a default.
    ///
    /// Named `for_role` rather than `new` because `ElementData` is flattened
    /// onto `Element` for the bindings-parity check, where a member called
    /// `new` would collide with the existing [`Element::new`].
    pub fn for_role(role: Role) -> Self {
        // Struct literal, not a builder: this lives in the defining crate, so
        // the compiler still checks it for completeness when a field is added.
        Self {
            role,
            name: None,
            value: None,
            description: None,
            placeholder: None,
            bounds: None,
            actions: Vec::new(),
            states: StateSet::default(),
            numeric_value: None,
            min_value: None,
            max_value: None,
            table: None,
            cell: None,
            table_row: None,
            collection: None,
            heading_level: None,
            landmark_type: None,
            web_role: None,
            link_url: None,
            live_region: None,
            stable_id: None,
            pid: None,
            raw: RawPlatformData::new(),
            handle: 0,
        }
    }
}

impl Default for ElementData {
    /// A [`Role::Unknown`] element with no properties.
    fn default() -> Self {
        Self::for_role(Role::Unknown)
    }
}

/// A live element with lazy navigation via a provider reference.
///
/// `Element` dereferences to [`ElementData`], so all properties (`role`, `name`,
/// `value`, `states`, etc.) are accessible via field access. Navigation
/// methods (`parent()`, `children()`) call the provider on demand.
///
/// Elements are cheap to clone (they share the provider via `Arc`).
#[derive(Clone)]
pub struct Element {
    data: ElementData,
    provider: Arc<dyn Provider>,
}

impl Deref for Element {
    type Target = ElementData;

    fn deref(&self) -> &ElementData {
        &self.data
    }
}

impl fmt::Debug for Element {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.data, f)
    }
}

impl fmt::Display for Element {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name_part = self
            .data
            .name
            .as_ref()
            .map(|n| format!(" \"{}\"", n))
            .unwrap_or_default();
        let value_part = self
            .data
            .value
            .as_ref()
            .map(|v| format!(" value=\"{}\"", v))
            .unwrap_or_default();
        write!(
            f,
            "{}{}{}",
            self.data.role.to_snake_case(),
            name_part,
            value_part,
        )
    }
}

impl Serialize for Element {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.data.serialize(serializer)
    }
}

impl Element {
    /// Create an Element from raw data and a provider reference.
    pub fn new(data: ElementData, provider: Arc<dyn Provider>) -> Self {
        Self { data, provider }
    }

    /// Get the underlying ElementData.
    pub fn data(&self) -> &ElementData {
        &self.data
    }

    /// Get the provider reference.
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    /// Get direct children of this element.
    ///
    /// Each call queries the provider — results are not cached. A removed
    /// element fails with [`Error::ElementStale`] where the platform tells a
    /// removed node from a childless one.
    pub fn children(&self) -> crate::error::Result<Vec<Element>> {
        let children = self.provider.get_children(Some(&self.data))?;

        Ok(children
            .into_iter()
            .map(|d| Element::new(d, Arc::clone(&self.provider)))
            .collect())
    }

    pub(crate) fn capture_children<'p>(
        parent: &ElementData,
        provider: &'p Arc<dyn Provider>,
        budget: usize,
    ) -> crate::error::Result<(usize, Box<dyn Iterator<Item = Element> + 'p>)> {
        let (total, children) = provider.capture_children(parent, budget)?;
        Ok((
            total,
            Box::new(children.map(|data| Element::new(data, Arc::clone(provider)))),
        ))
    }

    /// Get the parent element, if any (root-level elements have no parent).
    ///
    /// Each call queries the provider — results are not cached.
    pub fn parent(&self) -> crate::error::Result<Option<Element>> {
        let parent = self.provider.get_parent(&self.data)?;
        Ok(parent.map(|d| Element::new(d, Arc::clone(&self.provider))))
    }

    /// Create a [`Locator`](crate::Locator) that searches inside this element.
    ///
    /// Like [`App::locator`](crate::App::locator) it matches descendants,
    /// never this element itself, and searches again on every use. The
    /// element is not searched for again: the locator stays on this platform
    /// node wherever the node moves. Once it is removed or replaced, using the
    /// locator fails with [`Error::ElementStale`] at once, without waiting
    /// out the timeout. That includes `exists()`. The exceptions are
    /// `wait_detached` and `wait_hidden`, which succeed when this element was
    /// removed or its process is gone.
    ///
    /// A virtualized list can reuse one node for another record. The node is
    /// then still live, so read the element again before acting on it if its
    /// list may have scrolled or refreshed.
    ///
    /// ```ignore
    /// let row = table.children()?.into_iter().find(is_overdue)?;
    /// row.locator(r#"button[name="Delete"]"#).press()?;
    /// ```
    ///
    /// [`Error::ElementStale`]: crate::Error::ElementStale
    pub fn locator(&self, selector: &str) -> crate::locator::Locator {
        crate::locator::Locator::new_for_element(
            Arc::clone(&self.provider),
            self.data.clone(),
            selector,
        )
    }

    /// Get the process ID from the element data.
    pub fn pid(&self) -> Option<u32> {
        self.data.pid
    }

    /// Capture the subtree rooted at this element as a recursive snapshot.
    ///
    /// `max_depth` limits traversal depth: `0` = only this node (no children),
    /// `1` = node + direct children, and so on. `None` requests the full subtree.
    /// Edges back to an ancestor are omitted when identities are available.
    /// A result deeper than 128 (root at 0) returns an error. Use `capture`
    /// for a flat snapshot of deeper trees.
    pub fn tree(&self, max_depth: Option<usize>) -> crate::error::Result<TreeNode> {
        build_tree_node(self, max_depth, || self.children())
    }

    /// Render the subtree rooted at this element as an indented string.
    ///
    /// Each line is `{indent}{role} "{name}" [value="{value}"]`. Returns the
    /// string without printing it. Same depth semantics as [`Element::tree`].
    pub fn dump(&self, max_depth: Option<usize>) -> crate::error::Result<String> {
        let node = self.tree(max_depth)?;
        let mut out = String::new();
        write_tree_node(&node, 0, &mut out);
        Ok(out)
    }

    /// Read the subtree rooted at this element into a bounded, flat
    /// [`Capture`](crate::capture::Capture). See [`crate::capture`] for the
    /// budgets, the order and what a capture does and does not promise.
    pub fn capture(
        &self,
        options: &crate::capture::CaptureOptions,
    ) -> crate::error::Result<crate::capture::Capture> {
        crate::capture::capture_from(
            self.clone(),
            |budget| Self::capture_children(self, &self.provider, budget),
            options,
        )
    }

    /// The elements this one is related to, by kind: who labels it, what it
    /// controls, where reading flows next. See [`crate::semantics`].
    ///
    /// Each requested kind appears once in the result, in request order,
    /// with an empty list when there are none. An empty `kinds` asks for every
    /// kind this platform reports (per [`crate::Capabilities`]). A kind the
    /// platform never reports fails with [`Error::Unsupported`] naming it.
    pub fn relations(
        &self,
        kinds: &[crate::semantics::RelationKind],
    ) -> crate::error::Result<Vec<crate::semantics::Relation>> {
        let kinds: Vec<crate::semantics::RelationKind> = if kinds.is_empty() {
            supported_relation_kinds(self.provider.as_ref())?
        } else {
            kinds.to_vec()
        };
        Ok(self
            .provider
            .relations(&self.data, &kinds)?
            .into_iter()
            .map(|(kind, targets)| {
                crate::semantics::Relation::new(
                    kind,
                    targets.into_iter().map(|d| self.wrap(d)).collect(),
                )
            })
            .collect())
    }

    // ── Identity and liveness ───────────────────────────────────────

    /// The platform identity of this element's node. Two elements with equal
    /// identities name the same node. See [`crate::identity`].
    ///
    /// Read from the provider's handle table; fails with
    /// [`Error::ElementStale`] (reason `evicted`) when the handle is gone.
    pub fn identity(&self) -> crate::error::Result<crate::identity::NodeIdentity> {
        self.provider.identity(&self.data)
    }

    /// Whether `other` names the same platform node as this element.
    ///
    /// Elements from different captures of one node compare equal; two
    /// elements that merely share a role and name do not.
    pub fn same_as(&self, other: &Element) -> crate::error::Result<bool> {
        Ok(self.identity()? == other.identity()?)
    }

    /// Prove this element still names the node it was captured from: the node
    /// exists, its process is the same instance, and re-reading it gives the
    /// captured role. Fails with [`Error::ElementStale`] and the reason.
    ///
    /// Every action runs this check first, so calling it is only needed to
    /// test liveness without acting.
    pub fn check_alive(&self) -> crate::error::Result<()> {
        self.provider.revalidate(&self.data)
    }

    /// Fail an operation that reads the text of an element whose contents
    /// must stay unread. Call it after the element was revalidated, which
    /// catches a field that became a password field since it was captured.
    pub(crate) fn refuse_if_withheld(&self, doing: &str) -> crate::error::Result<()> {
        if !self.states.is_withheld_now() {
            return Ok(());
        }
        Err(Error::unsupported(format!(
            "{doing} of this {}: it is (or may be) a password field, and protected \
             content reads are off (set_protected_content_reads or {})",
            self.role.to_snake_case(),
            crate::config::PROTECTED_CONTENT_READS_ENV_VAR,
        )))
    }

    /// [`Self::check_alive`] as the first step of an action. Nothing has
    /// been dispatched when it fails, so the error says so: a deadline that
    /// expires during the check is a [`Error::Timeout`] whose
    /// [`delivery`](Error::delivery) is
    /// [`NotDelivered`](crate::Delivery::NotDelivered), not the `Unknown` a
    /// timeout in the action call itself reports. A [`Error::Platform`] from
    /// the check is `NotDelivered` the same way; every other variant the
    /// check can fail with is `NotDelivered` already.
    fn revalidate_for_action(&self) -> crate::error::Result<()> {
        self.provider.revalidate(&self.data).map_err(|e| {
            // A cut the backend worded as its own failure becomes the
            // deadline's timeout here, where the override can be attached.
            let e = crate::deadline::action_error(e);
            let d = e
                .diagnosis()
                .cloned()
                .unwrap_or_default()
                .delivery(crate::error::Delivery::NotDelivered);
            e.diagnose(d)
        })
    }

    // ── Actions ─────────────────────────────────────────────────────
    //
    // Element actions invoke the platform via the captured provider handle —
    // they do **not** re-resolve the selector. Each one first asks the
    // provider to prove the handle still names the captured node
    // (`Provider::revalidate`), so a destroyed, replaced or evicted node
    // fails with `Error::ElementStale` and a reason instead of acting on
    // whatever the platform id names now. For retry-on-change semantics use
    // the equivalent method on [`crate::Locator`], which re-resolves.

    /// Click / invoke this element via the accessibility action layer.
    pub fn press(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.press(&self.data)
    }

    /// Set keyboard focus to this element.
    pub fn focus(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.focus(&self.data)
    }

    /// Remove keyboard focus from this element.
    pub fn blur(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.blur(&self.data)
    }

    /// Toggle a two- or three-state control (checkbox, switch).
    pub fn toggle(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.toggle(&self.data)
    }

    /// Select this element (list item, tab, row).
    pub fn select(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.select(&self.data)
    }

    /// Expand a disclosure, menu, combo box, or tree item.
    pub fn expand(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.expand(&self.data)
    }

    /// Collapse an expanded element.
    pub fn collapse(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.collapse(&self.data)
    }

    /// Open this element's context menu or dropdown.
    pub fn show_menu(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.show_menu(&self.data)
    }

    /// Increment a numeric control (slider, spinner) by its platform step.
    pub fn increment(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.increment(&self.data)
    }

    /// Decrement a numeric control (slider, spinner) by its platform step.
    pub fn decrement(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.decrement(&self.data)
    }

    /// Scroll this element into the visible area.
    ///
    /// Uses `AXScrollToVisible` on macOS when the element advertises it, and
    /// returns [`Error::ActionNotSupported`](crate::error::Error::ActionNotSupported)
    /// otherwise; `Component.ScrollTo` on Linux; `ScrollItemPattern` on Windows.
    pub fn scroll_into_view(&self) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.scroll_into_view(&self.data)
    }

    /// Set the text value of this element. Replaces the entire value rather
    /// than inserting at the caret — use [`Element::type_text`] for insertion.
    pub fn set_value(&self, value: &str) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.set_value(&self.data, value)
    }

    /// Set the numeric value of this element (slider, spinner).
    ///
    /// Returns [`Error::InvalidActionData`] if `value` is NaN or infinite.
    pub fn set_numeric_value(&self, value: f64) -> crate::error::Result<()> {
        if !value.is_finite() {
            return Err(Error::invalid_action_data(format!(
                "set_numeric_value requires a finite value, got {}",
                value
            )));
        }
        self.revalidate_for_action()?;
        self.provider.set_numeric_value(&self.data, value)
    }

    /// Insert text at the current cursor position.
    ///
    /// Uses the platform accessibility API — never simulates keyboard events.
    pub fn type_text(&self, text: &str) -> crate::error::Result<()> {
        self.revalidate_for_action()?;
        self.provider.type_text(&self.data, text)
    }

    /// Select the text range from `start` to `end`: 0-based UTF-16 code-unit
    /// offsets, the unit every text offset in xa11y uses.
    ///
    /// Returns [`Error::InvalidTextRange`] if `start > end`, past the end of
    /// the text, or splitting a surrogate pair, and [`Error::Unsupported`] on a
    /// password field while protected content reads are off: checking the
    /// range reads the text.
    pub fn select_text(&self, start: u32, end: u32) -> crate::error::Result<()> {
        crate::text_api::TextRange::new(start, end)?;
        self.revalidate_for_action()?;
        self.refuse_if_withheld("selecting text")?;
        self.provider.set_text_selection(&self.data, start, end)
    }

    /// Read this element's text by range: caret, selection, ranges, rendered
    /// lines, geometry and formatting. Offsets are UTF-16 code units.
    ///
    /// Reads nothing yet, like [`crate::Locator::text`]: every method of the
    /// returned [`Text`] is a live read, and each first checks that this
    /// element still names the node it was captured from (failing with
    /// [`Error::ElementStale`] otherwise). An element with no text interface
    /// fails on the first read with [`Error::ActionNotSupported`] (action
    /// `"text"`). The [`Text`] stays bound to this element; use
    /// [`crate::Locator::text`] to re-resolve on every read.
    ///
    /// [`Text`]: crate::text_api::Text
    /// [`Error::ElementStale`]: crate::Error::ElementStale
    /// [`Error::ActionNotSupported`]: crate::Error::ActionNotSupported
    pub fn text(&self) -> crate::text_api::Text {
        crate::text_api::Text::for_element(self.clone())
    }

    /// On a table: the cell at 0-based `row` / `column`. A slot covered by a
    /// merged cell returns the merged cell. `None` when the slot is out of
    /// range or not realized; content is never realized implicitly.
    pub fn cell_at(&self, row: u32, column: u32) -> crate::error::Result<Option<Element>> {
        Ok(self
            .provider
            .table_cell_at(&self.data, row, column)?
            .map(|d| self.wrap(d)))
    }

    /// On a table: its column header cells.
    pub fn column_headers(&self) -> crate::error::Result<Vec<Element>> {
        self.wrap_all(
            self.provider
                .table_headers(&self.data, crate::table::HeaderKind::Column)?,
        )
    }

    /// On a table: its row header cells.
    pub fn row_headers(&self) -> crate::error::Result<Vec<Element>> {
        self.wrap_all(
            self.provider
                .table_headers(&self.data, crate::table::HeaderKind::Row)?,
        )
    }

    /// On a cell: the column header cells that head it.
    pub fn column_header_cells(&self) -> crate::error::Result<Vec<Element>> {
        self.wrap_all(
            self.provider
                .cell_headers(&self.data, crate::table::HeaderKind::Column)?,
        )
    }

    /// On a cell: the row header cells that head it.
    pub fn row_header_cells(&self) -> crate::error::Result<Vec<Element>> {
        self.wrap_all(
            self.provider
                .cell_headers(&self.data, crate::table::HeaderKind::Row)?,
        )
    }

    /// On a list, tree, table or tab list: the selected items (rows or cells,
    /// whichever the platform reports).
    pub fn selected_items(&self) -> crate::error::Result<Vec<Element>> {
        self.wrap_all(self.provider.selected_items(&self.data)?)
    }

    fn wrap(&self, data: ElementData) -> Element {
        Element::new(data, Arc::clone(&self.provider))
    }

    fn wrap_all(&self, data: Vec<ElementData>) -> crate::error::Result<Vec<Element>> {
        Ok(data.into_iter().map(|d| self.wrap(d)).collect())
    }

    /// Perform an action by its `snake_case` name.
    ///
    /// Use this for actions the element advertises in its [`actions`](ElementData::actions)
    /// list that don't have a dedicated method. Well-known names (`"press"`,
    /// `"focus"`, etc.) also work — providers delegate to the named methods.
    /// The nullary window verbs are routed through the typed methods so the
    /// shared role guard applies on this path too: `perform_action("activate")`
    /// on a non-window element must fail exactly like `activate()` does, however
    /// the generic escape hatch is reached.
    pub fn perform_action(&self, action: &str) -> crate::error::Result<()> {
        match action {
            "activate" => self.activate(),
            "minimize" => self.minimize(),
            "maximize" => self.maximize(),
            "enter_fullscreen" => self.enter_fullscreen(),
            "restore" => self.restore(),
            "close" => self.close(),
            // "move_to"/"resize_to" need payloads the generic path cannot
            // carry; the providers reject them surfaceably (InvalidActionData),
            // before any OS call.
            _ => {
                self.revalidate_for_action()?;
                self.provider.perform_action(&self.data, action)
            }
        }
    }

    // ── Window management ──────────────────────────────────────────
    //
    // These verbs operate on top-level window targets. The shared layer keeps
    // the obvious non-window roles out before delegation: inside a provider
    // the same call on a button has platform-dependent semantics (Linux
    // `activate` would GrabFocus it and report success; the mock would accept any
    // live node). Providers then enforce the stronger identity check for the
    // window-like roles whose meaning is broader than a real OS window (for
    // example `Role::Dialog` can be an in-page ARIA dialog).
    //
    // Multiple windows can be managed from any window element, not just the
    // app root. The platform semantics are:
    // - `minimize`/`maximize`/`enter_fullscreen`/`restore`/`close`: window
    //   state operations (`maximize` and `enter_fullscreen` are distinct: the
    //   first targets the platform's maximized state, the second native
    //   fullscreen).
    // - `activate`: bring the window to the foreground (activation).
    // - `move_to`/`resize_to`: geometry operations in logical coordinates.

    /// Reject a window verb whose target is not a plausible top-level window.
    ///
    /// The shared check is intentionally stricter than role alone: web/ARIA
    /// descendants can map to `Role::Dialog` without being an OS window. A
    /// candidate must therefore carry at least one window-only signal
    /// (advertised window action or readable window state). This is a
    /// first-pass filter, not the authoritative boundary: providers make the
    /// final platform-specific top-level check.
    fn require_window_like(&self, action: &str) -> crate::error::Result<()> {
        let has_window_signal = self.data.actions.iter().any(|a| {
            matches!(
                a.as_str(),
                "activate"
                    | "minimize"
                    | "maximize"
                    | "enter_fullscreen"
                    | "restore"
                    | "close"
                    | "move_to"
                    | "resize_to"
            )
        }) || self.data.states.minimized.is_some()
            || self.data.states.maximized.is_some()
            || self.data.states.fullscreen.is_some();
        if matches!(self.data.role, Role::Window)
            || (self.data.role == Role::Dialog && has_window_signal)
        {
            Ok(())
        } else {
            Err(Error::ActionNotSupported {
                action: action.to_string(),
                role: self.data.role,
            })
        }
    }

    /// Activate this window: bring it to the foreground and give it focus.
    pub fn activate(&self) -> crate::error::Result<()> {
        self.require_window_like("activate")?;
        self.revalidate_for_action()?;
        self.provider.activate(&self.data)
    }

    /// Minimize this window.
    pub fn minimize(&self) -> crate::error::Result<()> {
        self.require_window_like("minimize")?;
        self.revalidate_for_action()?;
        self.provider.minimize(&self.data)
    }

    /// Maximize this window.
    ///
    /// Distinct from [`Self::enter_fullscreen`], which targets native
    /// fullscreen: `maximize` drives the platform's maximized state, and a
    /// platform without an accessible maximize (macOS exposes no readable or
    /// writable zoom state) reports it as unsupported instead of substituting
    /// fullscreen.
    pub fn maximize(&self) -> crate::error::Result<()> {
        self.require_window_like("maximize")?;
        self.revalidate_for_action()?;
        self.provider.maximize(&self.data)
    }

    /// Put this window in native fullscreen.
    ///
    /// Distinct from [`Self::maximize`]: fullscreen is the platform's native
    /// fullscreen state (macOS `AXFullScreen`), and [`Self::restore`] leaves
    /// it. Callers should consult the element's `actions` list before calling:
    /// the platforms that cannot enter fullscreen through an accessibility API
    /// (Windows/Linux) report it as unsupported.
    pub fn enter_fullscreen(&self) -> crate::error::Result<()> {
        self.require_window_like("enter_fullscreen")?;
        self.revalidate_for_action()?;
        self.provider.enter_fullscreen(&self.data)
    }

    /// Restore this window to its normal state (from minimized/maximized/
    /// fullscreen).
    pub fn restore(&self) -> crate::error::Result<()> {
        self.require_window_like("restore")?;
        self.revalidate_for_action()?;
        self.provider.restore(&self.data)
    }

    /// Close this window.
    pub fn close(&self) -> crate::error::Result<()> {
        self.require_window_like("close")?;
        self.revalidate_for_action()?;
        self.provider.close(&self.data)
    }

    /// Move this window in the coordinates of [`ElementData::bounds`]
    /// (physical pixels on Windows, logical points elsewhere).
    pub fn move_to(&self, x: i32, y: i32) -> crate::error::Result<()> {
        self.require_window_like("move_to")?;
        self.revalidate_for_action()?;
        self.provider.move_to(&self.data, x, y)
    }

    /// Resize this window in the units of [`ElementData::bounds`].
    ///
    /// Returns [`Error::InvalidActionData`] if either dimension is 0.
    pub fn resize_to(&self, width: u32, height: u32) -> crate::error::Result<()> {
        if width == 0 || height == 0 {
            return Err(Error::invalid_action_data(format!(
                "resize_to requires positive width and height, got {width}x{height}"
            )));
        }
        self.require_window_like("resize_to")?;
        self.revalidate_for_action()?;
        self.provider.resize_to(&self.data, width, height)
    }
}

/// The relation kinds the running platform reports, from the capability
/// table, so an empty `kinds` never asks a backend for one it would refuse.
fn supported_relation_kinds(
    provider: &dyn crate::Provider,
) -> crate::error::Result<Vec<crate::semantics::RelationKind>> {
    let caps = provider.capabilities()?;
    Ok(crate::semantics::RelationKind::ALL
        .into_iter()
        .filter(|k| {
            caps.support(&k.feature_name())
                .is_ok_and(|s| s != crate::Support::Unsupported)
        })
        .collect())
}

// The walk uses heap frames, but TreeNode still nests recursively for
// rendering, binding conversion, serialization and drop. Bound the actual
// result even when the provider cannot supply stable identities.
const TREE_DEPTH_LIMIT: usize = 128;

struct TreeFrame {
    identity: Option<crate::NodeIdentity>,
    node: TreeNode,
    remaining: std::vec::IntoIter<Element>,
}

pub(crate) fn build_tree_node(
    element: &Element,
    max_depth: Option<usize>,
    root_children: impl FnOnce() -> crate::error::Result<Vec<Element>>,
) -> crate::error::Result<TreeNode> {
    let reader = element.provider.tree_reader();
    let mut path: Vec<TreeFrame> = Vec::new();
    let mut next = element.clone();
    let mut root_children = Some(root_children);
    loop {
        let depth = path.len();
        let mut enter = || -> crate::error::Result<Option<TreeFrame>> {
            // A root-only snapshot needs no provider reads.
            let identity = if max_depth == Some(0) {
                None
            } else {
                match next.identity() {
                    Ok(id) => Some(id),
                    Err(Error::Unsupported { .. }) => None,
                    Err(e) => return Err(e),
                }
            };
            if identity.is_some() && path.iter().any(|frame| frame.identity == identity) {
                return Ok(None);
            }
            if depth > TREE_DEPTH_LIMIT {
                return Err(Error::platform(0, format!(
                    "tree exceeds safe depth {TREE_DEPTH_LIMIT} at role {}. Use max_depth or capture()",
                    next.data.role.to_snake_case()
                )));
            }
            let children = if max_depth == Some(depth) {
                Vec::new()
            } else if let Some(read) = root_children.take() {
                read()?
            } else if let Some(read) = &reader {
                read(
                    &next.data,
                    max_depth.map_or(usize::MAX, |max| max - depth),
                    usize::MAX,
                )?
                .1
                .map(|data| Element::new(data, Arc::clone(&next.provider)))
                .collect()
            } else {
                next.children()?
            };
            Ok(Some(TreeFrame {
                identity,
                node: TreeNode {
                    role: next.data.role.to_snake_case().to_string(),
                    name: next.data.name.clone(),
                    value: next.data.value.clone(),
                    children: Vec::new(),
                },
                remaining: children.into_iter(),
            }))
        };
        match enter() {
            Ok(Some(frame)) => path.push(frame),
            Ok(None) => {}
            // A vanished child is absent. Eviction is the walk's own error.
            Err(Error::ElementStale { reason, .. })
                if depth != 0 && reason != crate::error::StaleReason::Evicted => {}
            Err(e) => return Err(e),
        }
        loop {
            let frame = path.last_mut().expect("the root was entered");
            if let Some(child) = frame.remaining.next() {
                next = child;
                break;
            }
            let node = path.pop().expect("the completed frame").node;
            match path.last_mut() {
                Some(parent) => parent.node.children.push(node),
                None => return Ok(node),
            }
        }
    }
}

pub(crate) fn write_tree_node(node: &TreeNode, depth: usize, out: &mut String) {
    use fmt::Write as _;
    let indent = "  ".repeat(depth);
    write!(out, "{}{}", indent, node.role).unwrap();
    if let Some(ref n) = node.name {
        write!(out, " \"{}\"", n).unwrap();
    }
    if let Some(ref v) = node.value {
        write!(out, " value=\"{}\"", v).unwrap();
    }
    out.push('\n');
    for child in &node.children {
        write_tree_node(child, depth + 1, out);
    }
}

reader_writer_pair_normalized! {
    normalize = StateSet::normalize;
    deserialize_from = "StateParts";

    /// Boolean state flags for an element.
    ///
    /// **Semantics for non-applicable states:** When a state doesn't apply to
    /// an element's role, the backend uses the platform's reported value or
    /// defaults:
    /// - `enabled`: `true` (elements are enabled unless explicitly disabled)
    /// - `visible`: `true` (elements are visible unless explicitly hidden/offscreen)
    /// - `focused`, `active`, `focusable`, `modal`, `selected`, `editable`, `required`, `busy`,
    ///   `password`, `content_withheld`: `false`
    ///
    /// States that are inherently inapplicable use `Option`: `checked` is
    /// `None` for non-checkable elements, `expanded` is `None` for
    /// non-expandable elements. The window states (`minimized`, `maximized`,
    /// `fullscreen`) are `Option` for a second reason: `None` also means
    /// *unknown* — a platform that cannot read the state reports `None`
    /// rather than a guessed `false` (Linux cannot report maximized or
    /// fullscreen at all, and Windows cannot report fullscreen).
    ///
    /// `#[non_exhaustive]`: more states arrive in compatible releases and must
    /// not break readers. Providers building a complete state set use
    /// [`StateParts`], which is exhaustive — the documented defaults above are
    /// what a *partial* construction falls back to, not a licence for a
    /// backend to skip deciding.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct StateSet;

    /// Every state a provider must decide on when it translates a platform
    /// node's state bits.
    ///
    /// Deliberately exhaustive, for the same reason as [`ElementParts`]: a new
    /// state must fail each backend's build rather than silently inherit
    /// [`StateSet::default`]. That matters more here than the defaults
    /// suggest — the parity check requires every state to surface as a binding
    /// getter, so a silently-defaulted state ships as a documented API that no
    /// platform populates.
    ///
    /// Not public API (`#[doc(hidden)]`).
    #[allow(
        clippy::exhaustive_structs,
        reason = "This type IS the completeness guard for element state. See \
                  ElementParts; the same reasoning applies."
    )]
    #[derive(Debug, Clone)]
    pub struct StateParts;

    fields {
        pub enabled: bool,
        pub visible: bool,
        /// Why the element is not visible: `Some` exactly when `visible` is
        /// `false`, `None` when it is `true`. See [`HiddenReason`] for what
        /// each platform can tell apart.
        #[serde(default)]
        pub hidden_reason: Option<HiddenReason>,
        pub focused: bool,
        /// Whether this element is the active (foreground) window — the window that
        /// currently receives the user's input. Only meaningful for window-like
        /// elements (windows, dialogs); `false` elsewhere. Distinct from `focused`,
        /// which is element-level keyboard focus. Platform mappings: the AT-SPI
        /// `ACTIVE` state (Linux), `AXMain` (macOS), and the foreground `HWND`
        /// (Windows).
        #[serde(default)]
        pub active: bool,
        /// Whether this element is the application in the foreground. xa11y
        /// sets it on the application elements that `App::list`, `App::find`
        /// and `App::foreground` resolve, as a snapshot taken at that moment;
        /// backends report `false`, and so does every other element.
        /// `App::is_foreground` reads it. Distinct from `focused` (keyboard
        /// focus) and `active` (the foreground *window*).
        #[serde(default)]
        pub foreground: bool,
        /// Whether the window is minimized (iconified).
        ///
        /// `None` = unknown or not a window. Unlike `enabled`/`visible`, the
        /// three window states are `Option<bool>` because `None` also means
        /// "this platform cannot report the state": Linux cannot read
        /// maximized or fullscreen at all, and Windows cannot read fullscreen
        /// (it reads `minimized` and `maximized` from
        /// `WindowPattern.CurrentWindowVisualState`), so a hard-coded `false`
        /// would be a silent guess.
        pub minimized: Option<bool>,
        /// Whether the window is maximized. `None` = unknown / not a window.
        pub maximized: Option<bool>,
        /// Whether the window is in fullscreen. `None` = unknown / not a window.
        pub fullscreen: Option<bool>,
        /// None = not checkable
        pub checked: Option<Toggled>,
        pub selected: bool,
        /// None = not expandable
        pub expanded: Option<bool>,
        pub editable: bool,
        /// Whether the element can receive keyboard focus
        pub focusable: bool,
        /// Whether the element is a modal dialog
        pub modal: bool,
        /// Form field required
        pub required: bool,
        /// Async operation in progress
        pub busy: bool,
        /// Whether this is a password (secure text) field, whose contents the
        /// platform treats as secret. The role stays `TextField`, so existing
        /// `text_field` selectors keep matching; this flag is how a caller
        /// tells the two apart. xa11y reads the contents like any other
        /// field's unless [`crate::set_protected_content_reads`] turns that
        /// off.
        /// Platform mappings: `AXSecureTextField` as the role or subrole
        /// (macOS), the `PasswordText` role (AT-SPI), and `IsPassword` (UIA).
        #[serde(default)]
        pub password: bool,
        /// Whether xa11y left this element's contents unread because protected
        /// content reads are off (see [`crate::set_protected_content_reads`]).
        /// Its `value` is then `None` whether or not the field is empty. Set on
        /// password fields, and on elements whose kind could not be read, so
        /// it can be `true` where `password` is `false`.
        #[serde(default)]
        pub content_withheld: bool,
    }
}

impl StateSet {
    /// Whether the contents of an element in this state must be left unread
    /// now. Judged from the snapshot, like every other check on a held element.
    pub(crate) fn is_withheld_now(&self) -> bool {
        (self.password || self.content_withheld) && crate::config::withhold_protected_content()
    }

    /// Holds `hidden_reason` to its invariant: `None` when visible, and a
    /// reason when hidden. A hidden element whose writer gave no reason (an
    /// older serialized snapshot, which predates the field) reads
    /// [`HiddenReason::Unknown`], which is what that writer knew.
    fn normalize(&mut self) {
        if self.visible {
            self.hidden_reason = None;
        } else if self.hidden_reason.is_none() {
            self.hidden_reason = Some(HiddenReason::Unknown);
        }
    }
}

impl Default for StateSet {
    fn default() -> Self {
        Self {
            enabled: true,
            visible: true,
            hidden_reason: None,
            focused: false,
            active: false,
            foreground: false,
            minimized: None,
            maximized: None,
            fullscreen: None,
            checked: None,
            selected: false,
            expanded: None,
            editable: false,
            focusable: false,
            modal: false,
            required: false,
            busy: false,
            password: false,
            content_withheld: false,
        }
    }
}

/// Tri-state toggle value.
#[allow(
    clippy::exhaustive_enums,
    reason = "Closed domain: a toggle is off, on, or indeterminate. Every \
              platform's tri-state checkbox is exactly these three values, \
              and a fourth would not be a toggle."
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Toggled {
    Off,
    On,
    /// Indeterminate / tri-state
    Mixed,
}

/// Why an element reads `visible: false`.
///
/// [`StateSet::hidden_reason`] carries one of these exactly when
/// [`StateSet::visible`] is `false`, and is `None` when it is `true`. A
/// provider reports the most specific reason it can establish, in the order
/// listed here: an element in a minimized window that is also scrolled out of
/// a list reads [`WindowMinimized`](Self::WindowMinimized), because restoring
/// the window is the first thing that has to happen.
///
/// `#[non_exhaustive]`: providers map platform facts *to* a reason, never the
/// reverse, so a new reason needs no work in a backend that cannot tell it
/// apart, and [`Unknown`](Self::Unknown) stays the fallback.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HiddenReason {
    /// The window that contains the element is minimized.
    WindowMinimized,
    /// The element lies outside the viewport of a scrolling ancestor: it is
    /// laid out and would be drawn if that ancestor scrolled to it. This is
    /// the reason `scroll_into_view` can fix.
    ScrolledOut,
    /// The platform reports the element as not drawn and gives no reason a
    /// provider can tell apart: content of a collapsed or closed container,
    /// an inactive tab page, an element its toolkit hid, or one outside the
    /// screen.
    NotShowing,
    /// The element is not visible and the provider did not establish why,
    /// for example an event target the event path did not inspect further.
    Unknown,
}

impl HiddenReason {
    /// The `snake_case` name this reason crosses the bindings, the CLI and
    /// MCP as (`"scrolled_out"`, `"window_minimized"`, …), and that the
    /// `hidden_reason` selector attribute matches.
    pub fn to_snake_case(self) -> &'static str {
        match self {
            Self::WindowMinimized => "window_minimized",
            Self::ScrolledOut => "scrolled_out",
            Self::NotShowing => "not_showing",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for HiddenReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.to_snake_case())
    }
}

/// Bounding rectangle (origin + size) in desktop coordinates: logical points on
/// macOS and Linux, physical pixels on Windows.
///
/// `x`/`y` are signed to support negative multi-monitor coordinates.
/// `width`/`height` are unsigned (always non-negative).
#[allow(
    clippy::exhaustive_structs,
    reason = "Closed domain: an axis-aligned rectangle is fully described by \
              an origin and a size. Literal construction is the point of the \
              type, and it will not gain a fifth field."
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// Convert a **logical** rectangle to **physical** device pixels by
    /// multiplying every component by `scale` (the physical-to-logical ratio,
    /// e.g. `1.5` at 150% or `2.0` on a typical Retina display).
    ///
    /// This is the inverse of [`Rect::to_logical`]. Each field is rounded to
    /// the nearest integer independently; for a single rectangle the position
    /// and size therefore round separately, which can differ by 1px from
    /// scaling the far edge — acceptable for capture/hit-test use where a 1px
    /// slack is expected on fractional scales.
    ///
    /// A non-finite or non-positive `scale` is treated as `1.0` (identity):
    /// callers on platforms without a known scale factor pass `1.0`, and a
    /// bogus value must never produce garbage coordinates.
    #[must_use]
    pub fn to_physical(self, scale: f64) -> Rect {
        let s = sane_scale(scale);
        Rect {
            x: scale_i32(self.x, s),
            y: scale_i32(self.y, s),
            width: scale_u32(self.width, s),
            height: scale_u32(self.height, s),
        }
    }

    /// Convert a **physical** rectangle (device pixels) to **logical**
    /// coordinates by dividing every component by `scale`. Inverse of
    /// [`Rect::to_physical`]. See that method for rounding and `scale`
    /// validity semantics.
    #[must_use]
    pub fn to_logical(self, scale: f64) -> Rect {
        self.to_physical(1.0 / sane_scale(scale))
    }
}

/// Clamp a scale factor to a usable positive, finite value. Non-finite or
/// non-positive inputs collapse to `1.0` so a bad platform reading degrades
/// to identity rather than producing nonsense coordinates.
pub(crate) fn sane_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn scale_i32(v: i32, scale: f64) -> i32 {
    (f64::from(v) * scale).round() as i32
}

fn scale_u32(v: u32, scale: f64) -> u32 {
    let scaled = (f64::from(v) * scale).round();
    if scaled < 0.0 {
        0
    } else {
        scaled as u32
    }
}

#[cfg(test)]
mod rect_scale_tests {
    use super::Rect;

    const R: Rect = Rect {
        x: 100,
        y: 200,
        width: 300,
        height: 40,
    };

    #[test]
    fn scale_one_is_identity() {
        assert_eq!(R.to_physical(1.0), R);
        assert_eq!(R.to_logical(1.0), R);
    }

    #[test]
    fn to_physical_multiplies_all_fields() {
        assert_eq!(
            R.to_physical(2.0),
            Rect {
                x: 200,
                y: 400,
                width: 600,
                height: 80
            }
        );
    }

    #[test]
    fn to_logical_divides_all_fields() {
        // Physical bounds on a 150% display -> logical points.
        let physical = Rect {
            x: 150,
            y: 300,
            width: 450,
            height: 60,
        };
        assert_eq!(
            physical.to_logical(1.5),
            Rect {
                x: 100,
                y: 200,
                width: 300,
                height: 40
            }
        );
    }

    #[test]
    fn round_trip_preserves_within_one_px() {
        for &scale in &[1.25_f64, 1.5, 1.75, 2.0] {
            let back = R.to_physical(scale).to_logical(scale);
            assert!((back.x - R.x).abs() <= 1, "x drift at {scale}");
            assert!((back.y - R.y).abs() <= 1, "y drift at {scale}");
            assert!(
                (back.width as i64 - R.width as i64).abs() <= 1,
                "w drift at {scale}"
            );
            assert!(
                (back.height as i64 - R.height as i64).abs() <= 1,
                "h drift at {scale}"
            );
        }
    }

    #[test]
    fn negative_origin_scales_correctly() {
        // Multi-monitor: a window on a display left of the primary.
        let r = Rect {
            x: -1920,
            y: -100,
            width: 200,
            height: 100,
        };
        assert_eq!(
            r.to_physical(2.0),
            Rect {
                x: -3840,
                y: -200,
                width: 400,
                height: 200
            }
        );
    }

    #[test]
    fn fractional_scale_rounds_to_nearest() {
        let r = Rect {
            x: 3,
            y: 3,
            width: 5,
            height: 5,
        };
        // 3 * 1.5 = 4.5 -> 5 (round half away from zero via f64::round);
        // 5 * 1.5 = 7.5 -> 8.
        assert_eq!(
            r.to_physical(1.5),
            Rect {
                x: 5,
                y: 5,
                width: 8,
                height: 8
            }
        );
    }

    #[test]
    fn bad_scale_degrades_to_identity() {
        assert_eq!(R.to_physical(0.0), R);
        assert_eq!(R.to_physical(-2.0), R);
        assert_eq!(R.to_physical(f64::NAN), R);
        assert_eq!(R.to_physical(f64::INFINITY), R);
        assert_eq!(R.to_logical(0.0), R);
    }
}

/// Platform-specific raw data attached to every element.
///
/// An untyped key-value map containing the original platform-specific data
/// exactly as the platform reported it. Keys use `snake_case` naming. This is
/// the escape hatch for consumers who need full platform fidelity.
pub type RawPlatformData = HashMap<String, serde_json::Value>;

/// A node in a recursive snapshot of the accessibility subtree.
///
/// Returned by [`Element::tree`] and [`Locator::tree`]. Each node carries the
/// role, display name, and value of one element, plus its children recursively.
/// `children` is empty when `max_depth` was reached or the element is a leaf.
///
/// `#[non_exhaustive]`: a dump node grows alongside [`ElementData`] — bounds
/// and stable ids are both plausible additions. Build one with
/// [`TreeNode::new`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TreeNode {
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub children: Vec<TreeNode>,
}

impl TreeNode {
    /// A leaf node with the given role and no name, value, or children.
    pub fn new(role: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            name: None,
            value: None,
            children: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for `Element` action methods. Verifies each action records the
    //! expected entry in the mock provider's action log and that validation
    //! errors fire before the provider is ever called.

    use super::*;
    use crate::error::{Result, StaleReason};
    use crate::mock::{build_provider, MockProvider};
    use crate::selector::Selector;
    use std::time::Duration;

    #[test]
    fn legacy_tree_bounds_the_result_even_without_identities() {
        let provider = crate::mock::build_web_area_provider(&[false; TREE_DEPTH_LIMIT + 2]);
        let root = find_element(&provider, r#"web_area[name="Page 0"]"#);
        for i in 0..=TREE_DEPTH_LIMIT {
            let name = format!("Page {i}");
            provider.link_child(&name, &format!("Page {}", i + 1));
            provider.fail_identity(
                &name,
                Error::Unsupported {
                    feature: "identity".into(),
                },
            );
        }
        let dump = root.dump(Some(TREE_DEPTH_LIMIT)).expect("depth boundary");
        assert_eq!(dump.lines().count(), TREE_DEPTH_LIMIT + 1);
        let err = root.tree(None).expect_err("one level beyond the limit");
        assert!(err.to_string().contains("safe depth"), "{err}");
    }

    /// Resolve `selector` against the mock tree and return the first match
    /// wrapped in an `Element`. Panics on no match — these are unit tests, not
    /// production paths.
    fn find_element(provider: &Arc<MockProvider>, selector: &str) -> Element {
        let parsed = Selector::parse(selector).expect("selector must parse");
        let provider_dyn: Arc<dyn Provider> = provider.clone();
        let root = provider_dyn
            .list_apps()
            .expect("list_apps must succeed")
            .into_iter()
            .next()
            .expect("mock provider must expose an application root");
        let mut matches = provider_dyn
            .find_elements(&root, &parsed, Some(1), None)
            .expect("find_elements must succeed");
        let data = matches.pop().expect("selector matched no elements");
        Element::new(data, provider_dyn)
    }

    fn last_action(provider: &Arc<MockProvider>) -> (u64, String, Option<String>) {
        provider
            .actions()
            .last()
            .cloned()
            .expect("expected at least one recorded action")
    }

    #[test]
    fn nullary_actions_record_correct_name() {
        let provider = build_provider();
        let cases = [
            (r#"button[name="Back"]"#, "press" as &str),
            (r#"button[name="Back"]"#, "focus"),
            (r#"button[name="Back"]"#, "blur"),
            (r#"check_box[name="Agree"]"#, "toggle"),
            (r#"list_item[name="Item 1"]"#, "select"),
            (r#"list[name="Items"]"#, "expand"),
            (r#"list[name="Items"]"#, "collapse"),
            (r#"button[name="Back"]"#, "show_menu"),
            (r#"slider[name="Volume"]"#, "increment"),
            (r#"slider[name="Volume"]"#, "decrement"),
            (r#"button[name="Back"]"#, "scroll_into_view"),
        ];
        for (selector, action) in cases {
            provider.clear_actions();
            let el = find_element(&provider, selector);
            match action {
                "press" => el.press().unwrap(),
                "focus" => el.focus().unwrap(),
                "blur" => el.blur().unwrap(),
                "toggle" => el.toggle().unwrap(),
                "select" => el.select().unwrap(),
                "expand" => el.expand().unwrap(),
                "collapse" => el.collapse().unwrap(),
                "show_menu" => el.show_menu().unwrap(),
                "increment" => el.increment().unwrap(),
                "decrement" => el.decrement().unwrap(),
                "scroll_into_view" => el.scroll_into_view().unwrap(),
                _ => unreachable!(),
            }
            let (handle, name, data) = last_action(&provider);
            assert_eq!(
                name, action,
                "wrong action recorded for selector {selector}"
            );
            assert_eq!(data, None, "nullary action should not carry data");
            assert_eq!(handle, el.data.handle);
        }
    }

    #[test]
    fn set_value_records_text_payload() {
        let provider = build_provider();
        let el = find_element(&provider, r#"text_field[name="Search"]"#);
        el.set_value("world").unwrap();
        let (handle, name, data) = last_action(&provider);
        assert_eq!(handle, el.data.handle);
        assert_eq!(name, "set_value");
        assert_eq!(data.as_deref(), Some("world"));
    }

    #[test]
    fn set_numeric_value_records_payload() {
        let provider = build_provider();
        let el = find_element(&provider, r#"slider[name="Volume"]"#);
        el.set_numeric_value(42.0).unwrap();
        let (_, name, data) = last_action(&provider);
        assert_eq!(name, "set_numeric_value");
        assert_eq!(data.as_deref(), Some("42"));
    }

    #[test]
    fn set_numeric_value_rejects_non_finite() {
        let provider = build_provider();
        let el = find_element(&provider, r#"slider[name="Volume"]"#);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                el.set_numeric_value(bad),
                Err(Error::InvalidActionData { .. })
            ));
        }
        // None of the validation failures should have reached the provider.
        assert!(provider.actions().is_empty());
    }

    #[test]
    fn type_text_records_payload() {
        let provider = build_provider();
        let el = find_element(&provider, r#"text_field[name="Search"]"#);
        el.type_text("abc").unwrap();
        let (_, name, data) = last_action(&provider);
        assert_eq!(name, "type_text");
        assert_eq!(data.as_deref(), Some("abc"));
    }

    #[test]
    fn select_text_records_range() {
        let provider = build_provider();
        let el = find_element(&provider, r#"text_field[name="Search"]"#);
        el.select_text(1, 4).unwrap();
        let (_, name, data) = last_action(&provider);
        assert_eq!(name, "set_text_selection");
        assert_eq!(data.as_deref(), Some("1..4"));
    }

    #[test]
    fn select_text_rejects_inverted_range() {
        let provider = build_provider();
        let el = find_element(&provider, r#"text_field[name="Search"]"#);
        assert!(matches!(
            el.select_text(5, 2),
            Err(Error::InvalidTextRange { .. })
        ));
        assert!(provider.actions().is_empty());
    }

    #[test]
    fn perform_action_records_arbitrary_name() {
        let provider = build_provider();
        let el = find_element(&provider, r#"button[name="Back"]"#);
        el.perform_action("custom_swipe").unwrap();
        let (_, name, _) = last_action(&provider);
        assert_eq!(name, "custom_swipe");
    }

    // ── Window management verbs ───────────────────────────────────

    #[test]
    fn window_verbs_record_correct_name() {
        let provider = build_provider();
        let cases = [
            ("window", "activate" as &str),
            ("window", "minimize"),
            ("window", "maximize"),
            ("window", "enter_fullscreen"),
            ("window", "restore"),
            ("window", "close"),
        ];
        for (selector, action) in cases {
            provider.clear_actions();
            let el = find_element(&provider, selector);
            match action {
                "activate" => el.activate().unwrap(),
                "minimize" => el.minimize().unwrap(),
                "maximize" => el.maximize().unwrap(),
                "enter_fullscreen" => el.enter_fullscreen().unwrap(),
                "restore" => el.restore().unwrap(),
                "close" => el.close().unwrap(),
                _ => unreachable!(),
            }
            let (handle, name, data) = last_action(&provider);
            assert_eq!(name, action, "wrong action recorded for {selector}");
            assert_eq!(data, None, "nullary action should not carry data");
            assert_eq!(handle, el.data.handle);
        }
    }

    #[test]
    fn move_to_records_coordinate_payload() {
        let provider = build_provider();
        let el = find_element(&provider, "window");
        el.move_to(10, 20).unwrap();
        let (_, name, data) = last_action(&provider);
        assert_eq!(name, "move_to");
        assert_eq!(data.as_deref(), Some("10,20"));
    }

    #[test]
    fn resize_to_records_size_payload() {
        let provider = build_provider();
        let el = find_element(&provider, "window");
        el.resize_to(640, 480).unwrap();
        let (_, name, data) = last_action(&provider);
        assert_eq!(name, "resize_to");
        assert_eq!(data.as_deref(), Some("640x480"));
    }

    #[test]
    fn window_verbs_reject_non_window_targets() {
        // The role guard lives in the shared Element layer so behavior is
        // identical across platforms: Linux `activate` would otherwise reach a
        // button's GrabFocus and report success, and the mock would accept
        // any live node — a test that passed here could fail everywhere.
        let provider = build_provider();
        let button = find_element(&provider, r#"button[name="Back"]"#);
        let errors = [
            button.activate(),
            button.minimize(),
            button.maximize(),
            button.enter_fullscreen(),
            button.restore(),
            button.close(),
            button.move_to(0, 0),
            button.resize_to(100, 100),
        ];
        for err in errors {
            assert!(
                matches!(err, Err(Error::ActionNotSupported { .. })),
                "a window verb on a button must be ActionNotSupported, got {err:?}"
            );
        }
        // The generic escape hatch routes the nullary window verbs through
        // the typed methods, so it cannot dodge the role guard.
        assert!(
            matches!(
                button.perform_action("activate"),
                Err(Error::ActionNotSupported { .. })
            ),
            "perform_action(\"activate\") on a button must fail like activate() does"
        );
        assert!(
            matches!(
                button.perform_action("close"),
                Err(Error::ActionNotSupported { .. })
            ),
            "perform_action(\"close\") on a button must fail like close() does"
        );
        assert!(
            matches!(
                button.perform_action("enter_fullscreen"),
                Err(Error::ActionNotSupported { .. })
            ),
            "perform_action(\"enter_fullscreen\") on a button must fail like enter_fullscreen() does"
        );
        assert!(
            provider.actions().is_empty(),
            "rejected window verbs must not reach the provider"
        );
    }

    #[test]
    fn window_verbs_reject_dialogs_without_window_signals() {
        let provider = build_provider();
        let provider_dyn: Arc<dyn Provider> = provider.clone();
        let dialog = Element::new(ElementData::for_role(Role::Dialog), provider_dyn);
        let errors = [
            dialog.activate(),
            dialog.minimize(),
            dialog.maximize(),
            dialog.enter_fullscreen(),
            dialog.restore(),
            dialog.close(),
            dialog.move_to(0, 0),
            dialog.resize_to(100, 100),
        ];
        for err in errors {
            assert!(
                matches!(err, Err(Error::ActionNotSupported { .. })),
                "a dialog with no window evidence must be rejected, got {err:?}"
            );
        }
        assert!(
            matches!(
                dialog.perform_action("activate"),
                Err(Error::ActionNotSupported { .. })
            ),
            "perform_action(\"activate\") on a non-window dialog must fail like activate() does"
        );
        assert!(
            provider.actions().is_empty(),
            "rejected dialog window verbs must not reach the provider"
        );
    }

    #[test]
    fn resize_to_rejects_zero_dimensions() {
        let provider = build_provider();
        let el = find_element(&provider, "window");
        for (w, h) in [(0u32, 100u32), (100, 0), (0, 0)] {
            assert!(matches!(
                el.resize_to(w, h),
                Err(Error::InvalidActionData { .. })
            ));
        }
        assert!(
            provider.actions().is_empty(),
            "validation failures must not reach the provider"
        );
    }

    #[test]
    fn minimize_then_restore_roundtrip_updates_state() {
        let provider = build_provider();
        let el = find_element(&provider, "window");
        el.minimize().unwrap();
        // Re-resolve: the window must now report minimized and be off-screen.
        let after = find_element(&provider, "window");
        assert_eq!(after.states.minimized, Some(true));
        // The mock decided the window is not maximized, so the real-provider
        // tri-state (UIA WindowVisualState_Minimized → (true, false)) must be
        // reported; `None` would mean "unknown", which it is not.
        assert_eq!(after.states.maximized, Some(false));
        assert_eq!(after.states.fullscreen, Some(false));
        assert!(!after.states.visible);
        el.restore().unwrap();
        let restored = find_element(&provider, "window");
        assert_eq!(restored.states.minimized, Some(false));
        assert_eq!(restored.states.maximized, Some(false));
        assert_eq!(restored.states.fullscreen, Some(false));
        assert!(restored.states.visible);
    }

    #[test]
    fn enter_fullscreen_then_restore_roundtrip_updates_state() {
        let provider = build_provider();
        let el = find_element(&provider, "window");
        el.enter_fullscreen().unwrap();
        let after = find_element(&provider, "window");
        assert_eq!(after.states.fullscreen, Some(true));
        // Fullscreen supersedes the other states, and the mock decided them:
        // a window entering fullscreen is not minimized or maximized.
        assert_eq!(after.states.minimized, Some(false));
        assert_eq!(after.states.maximized, Some(false));
        assert!(after.states.visible);
        el.restore().unwrap();
        let restored = find_element(&provider, "window");
        assert_eq!(restored.states.fullscreen, Some(false));
        assert!(restored.states.visible);
    }

    #[test]
    fn fullscreen_minimize_sequence_keeps_every_step_honest() {
        // The `max, min, max, min` shape the integration suites drive
        // back-to-back: each verb must land the state the next one reads,
        // with no transition left half-applied (macOS exits fullscreen before
        // minimizing, and the mock models exactly that).
        let provider = build_provider();
        let el = find_element(&provider, "window");
        el.enter_fullscreen().unwrap();
        assert_eq!(
            find_element(&provider, "window").states.fullscreen,
            Some(true)
        );
        el.minimize().unwrap();
        let minimized = find_element(&provider, "window");
        assert_eq!(minimized.states.minimized, Some(true));
        assert_eq!(minimized.states.fullscreen, Some(false));
        el.enter_fullscreen().unwrap();
        assert_eq!(
            find_element(&provider, "window").states.fullscreen,
            Some(true)
        );
        el.minimize().unwrap();
        assert_eq!(
            find_element(&provider, "window").states.minimized,
            Some(true)
        );
        el.restore().unwrap();
        let restored = find_element(&provider, "window");
        assert_eq!(restored.states.minimized, Some(false));
        assert_eq!(restored.states.fullscreen, Some(false));
        assert!(restored.states.visible);
    }

    #[test]
    fn locator_actions_desugar_to_element_actions() {
        // Locator's auto-wait wraps the resolved data in an Element and calls
        // its action — no duplication at the provider call site. This test
        // pins that behavior: pressing via the Locator should record exactly
        // the same entry as pressing via the Element it resolves to.
        let provider = build_provider();
        let provider_dyn: Arc<dyn Provider> = provider.clone();
        let locator = crate::locator::Locator::new(provider_dyn, None, r#"button[name="Back"]"#);
        locator.press().unwrap();
        let (_, name, data) = last_action(&provider);
        assert_eq!(name, "press");
        assert_eq!(data, None);
    }

    #[test]
    fn locator_validation_runs_before_auto_wait() {
        // Locator validates payloads before entering its 5s auto-wait poll.
        // We verify by passing invalid input against a never-matching selector:
        // if validation fired first we get InvalidActionData immediately, not
        // a Timeout 5 seconds later.
        let provider = build_provider();
        let provider_dyn: Arc<dyn Provider> = provider.clone();
        let locator =
            crate::locator::Locator::new(provider_dyn, None, r#"button[name="never-matches"]"#);
        let started = std::time::Instant::now();
        let err = locator.set_numeric_value(f64::NAN).unwrap_err();
        assert!(matches!(err, Error::InvalidActionData { .. }));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "validation must short-circuit auto-wait",
        );
    }

    #[test]
    fn state_set_payload_without_window_fields_still_deserializes() {
        // A `states` payload serialized before the window-management release
        // has no `minimized` / `maximized` / `fullscreen` keys at all. Those
        // are `Option<bool>`, and serde's derived `Deserialize` treats a
        // missing `Option` field as `None` implicitly — unlike a plain field
        // such as `active`, which is why `active` carries `#[serde(default)]`
        // while the three window fields need nothing. This test pins that
        // backward-compat guarantee so a payload from a previous release stays
        // readable.
        let json = r#"{
            "enabled": true, "visible": true, "focused": false, "active": false,
            "checked": null, "selected": false, "expanded": null, "editable": false,
            "focusable": false, "modal": false, "required": false, "busy": false
        }"#;
        let states: StateSet = serde_json::from_str(json)
            .expect("payloads without the window state fields must still deserialize");
        assert_eq!(states.minimized, None);
        assert_eq!(states.maximized, None);
        assert_eq!(states.fullscreen, None);
        // `password` arrived later still, and carries `#[serde(default)]`.
        assert!(!states.password);

        // And a payload that does carry a window state round-trips untouched.
        let mut data = ElementData::for_role(Role::Window);
        data.states.minimized = Some(true);
        let json = serde_json::to_string(&data.states).unwrap();
        assert!(json.contains("\"minimized\":true"));
        let round: StateSet = serde_json::from_str(&json).unwrap();
        assert_eq!(round.minimized, Some(true));
        assert_eq!(round.maximized, None);
        // Older payloads have no hidden_reason either.
        assert_eq!(states.hidden_reason, None);

        // A hidden element from such a payload gets a reason, so the
        // invariant "a reason exactly when hidden" holds for it too.
        let hidden: StateSet =
            serde_json::from_str(&json.replace("\"visible\":true", "\"visible\":false")).unwrap();
        assert!(!hidden.visible);
        assert_eq!(hidden.hidden_reason, Some(HiddenReason::Unknown));
    }

    #[test]
    fn state_parts_hold_hidden_reason_to_visibility() {
        let parts = StateSet {
            visible: false,
            ..Default::default()
        };
        let json = serde_json::to_string(&parts).unwrap();
        let read: StateSet = serde_json::from_str(&json).unwrap();
        assert_eq!(read.hidden_reason, Some(HiddenReason::Unknown));

        let visible = StateSet {
            hidden_reason: Some(HiddenReason::NotShowing),
            ..Default::default()
        };
        let json = serde_json::to_string(&visible).unwrap();
        let read: StateSet = serde_json::from_str(&json).unwrap();
        assert_eq!(read.hidden_reason, None);
    }

    #[test]
    fn hidden_reason_serializes_as_its_snake_case_name() {
        // The serde spelling and `to_snake_case` are the same string, so a
        // JSON consumer and a selector `[hidden_reason=...]` agree.
        for reason in [
            HiddenReason::WindowMinimized,
            HiddenReason::ScrolledOut,
            HiddenReason::NotShowing,
            HiddenReason::Unknown,
        ] {
            let json = serde_json::to_string(&reason).expect("serializes");
            assert_eq!(json, format!("\"{}\"", reason.to_snake_case()));
            assert_eq!(reason.to_string(), reason.to_snake_case());
            let back: HiddenReason = serde_json::from_str(&json).expect("round-trips");
            assert_eq!(back, reason);
        }
    }

    // ── Element::locator (#804) ─────────────────────────────────────

    const BACK: &str = r#"button[name="Back"]"#;

    /// The result of every kind of use of `locator` that must fail once the
    /// element it searches in is gone.
    fn uses(locator: &crate::Locator) -> Vec<(&'static str, Result<()>)> {
        let wait = Duration::from_secs(10);
        vec![
            ("exists", locator.exists().map(drop)),
            ("count", locator.count().map(drop)),
            ("element", locator.element().map(drop)),
            ("elements", locator.elements().map(drop)),
            ("elements_prefix", locator.elements_prefix(1).map(drop)),
            ("nth", locator.clone().nth(1).exists().map(drop)),
            ("child", locator.clone().child("button").count().map(drop)),
            ("dump", locator.dump(None).map(drop)),
            ("press", locator.press()),
            ("text", locator.text().length().map(drop)),
            ("wait_visible", locator.wait_visible(wait).map(drop)),
            ("wait_stable", locator.wait_stable(wait).map(drop)),
            (
                "wait_until",
                locator.wait_until(|el| el.is_none(), wait).map(drop),
            ),
        ]
    }

    #[test]
    fn an_element_locator_searches_only_inside_the_element() {
        let provider = build_provider();
        let toolbar = find_element(&provider, r#"toolbar[name="Navigation"]"#);
        let names: Vec<_> = toolbar
            .locator("button")
            .elements()
            .expect("search")
            .iter()
            .map(|e| e.name.clone().unwrap_or_default())
            .collect();
        assert_eq!(names, ["Back", "Forward"]);
        // Descendants only: neither the element nor what surrounds it.
        assert!(!toolbar.locator("toolbar").exists().expect("search"));
        assert!(!toolbar.locator("window").exists().expect("search"));

        toolbar.locator("button").nth(1).press().expect("press");
        let back = find_element(&provider, BACK);
        assert_eq!(last_action(&provider).0, back.handle);
    }

    #[test]
    fn an_element_locator_still_auto_waits() {
        let provider = build_provider();
        let toolbar = find_element(&provider, "toolbar");
        let back = find_element(&provider, BACK);
        provider.animate(
            "Back",
            vec![
                (back.bounds, false),
                (back.bounds, false),
                (back.bounds, true),
            ],
        );
        toolbar.locator(BACK).press().expect("waits until visible");
        assert_eq!(last_action(&provider).1, "press");
    }

    #[test]
    fn an_element_locator_fails_at_once_when_the_element_is_gone() {
        let provider = build_provider();
        let toolbar = find_element(&provider, "toolbar");
        let locator = toolbar
            .locator("button")
            .with_timeout(Duration::from_secs(10));
        provider.remove_node("Navigation");
        let start = std::time::Instant::now();
        for (name, result) in uses(&locator) {
            assert!(
                matches!(
                    result,
                    Err(Error::ElementStale {
                        reason: StaleReason::Removed,
                        ..
                    })
                ),
                "{name}: {result:?}"
            );
        }
        assert!(start.elapsed() < Duration::from_secs(5), "no wait ran out");
        assert!(provider.actions().is_empty(), "nothing reached the app");
    }

    #[test]
    fn an_element_locator_refuses_matches_under_a_reused_id() {
        // The id now names another node whose children still match.
        let provider = build_provider();
        let toolbar = find_element(&provider, "toolbar");
        provider.replace_node_role("Navigation", Role::Group);
        for (name, result) in uses(&toolbar.locator("button")) {
            assert!(
                matches!(
                    result,
                    Err(Error::ElementStale {
                        reason: StaleReason::IdentityChanged,
                        ..
                    })
                ),
                "{name}: {result:?}"
            );
        }
        assert!(provider.actions().is_empty(), "nothing reached the app");
    }

    #[test]
    fn waiting_for_absence_succeeds_only_when_the_element_is_known_gone() {
        for (reason, gone) in [
            (StaleReason::Removed, true),
            (StaleReason::ProcessExited, true),
            (StaleReason::ProcessRestarted, true),
            (StaleReason::IdentityChanged, false),
            (StaleReason::Evicted, false),
        ] {
            let provider = build_provider();
            let back = find_element(&provider, "toolbar").locator(BACK);
            provider.fail_revalidate("Navigation", Error::stale(reason, "toolbar"));
            for result in [
                back.wait_detached(Duration::from_secs(5)),
                back.wait_hidden(Duration::from_secs(5)),
            ] {
                match result {
                    Ok(()) => assert!(gone, "{reason}: the node may still exist"),
                    Err(Error::ElementStale { .. }) => assert!(!gone, "{reason}"),
                    Err(e) => panic!("{reason}: {e:?}"),
                }
            }
        }
    }

    #[test]
    fn a_stale_node_inside_a_live_element_is_not_absence() {
        for reason in [StaleReason::Removed, StaleReason::Evicted] {
            let provider = build_provider();
            let toolbar = find_element(&provider, "toolbar");
            provider.fail_children("Back", Error::stale(reason, "Back"));
            let forward = toolbar.locator(r#"button[name="Forward"]"#);
            for result in [
                forward.wait_detached(Duration::from_millis(300)),
                forward.wait_hidden(Duration::from_millis(300)),
            ] {
                // A removed node is skipped, so the wait goes on seeing
                // Forward. A lost handle fails the search itself.
                let expected = match result {
                    Err(Error::Timeout { .. }) => reason == StaleReason::Removed,
                    Err(Error::ElementStale { .. }) => reason == StaleReason::Evicted,
                    _ => false,
                };
                assert!(expected, "Forward is still there, {reason}: {result:?}");
            }
        }
    }

    #[test]
    fn an_element_removed_during_a_wait_ends_the_wait() {
        let provider = build_provider();
        let toolbar = find_element(&provider, "toolbar");
        let long = Duration::from_secs(30);
        let start = std::time::Instant::now();
        let (appears, leaves) = std::thread::scope(|s| {
            let appears = s.spawn(|| toolbar.locator("slider").wait_visible(long));
            let leaves = s.spawn(|| toolbar.locator(BACK).wait_detached(long));
            std::thread::sleep(Duration::from_millis(250));
            provider.remove_node("Navigation");
            (
                appears.join().expect("no panic"),
                leaves.join().expect("no panic"),
            )
        });
        assert!(
            matches!(appears, Err(Error::ElementStale { .. })),
            "{appears:?}"
        );
        leaves.expect("Back went away with its toolbar");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn an_element_locator_reports_a_failed_check_and_keeps_a_failed_search() {
        let failure = |code| Error::platform(code, "broken");
        let code = |r: Result<bool>| match r {
            Err(Error::Platform { code, .. }) => code,
            other => panic!("expected a platform error, got {other:?}"),
        };
        let provider = build_provider();
        let back = find_element(&provider, "toolbar").locator(BACK);
        provider.fail_revalidate("Navigation", failure(1));
        assert_eq!(code(back.exists()), 1, "an unproven element is not trusted");
        provider.fail_children("Navigation", failure(2));
        assert_eq!(code(back.exists()), 2, "the search failed first");
    }

    // ── Identity and liveness (#481) ────────────────────────────────

    #[test]
    fn two_captures_of_one_node_are_the_same_and_others_are_not() {
        let provider = build_provider();
        let back = find_element(&provider, r#"button[name="Back"]"#);
        let back_again = find_element(&provider, r#"[name="Back"]"#);
        let forward = find_element(&provider, r#"button[name="Forward"]"#);
        assert!(back.same_as(&back_again).expect("identity"));
        assert!(!back.same_as(&forward).expect("identity"));
        let set: std::collections::HashSet<_> = [&back, &back_again, &forward]
            .iter()
            .map(|e| e.identity().expect("identity"))
            .collect();
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn an_action_on_a_removed_node_fails_stale_and_reaches_nothing() {
        let provider = build_provider();
        let back = find_element(&provider, r#"button[name="Back"]"#);
        back.check_alive().expect("alive before removal");
        let before = provider.actions().len();
        provider.remove_node("Back");
        let err = back.press().expect_err("removed node must not be pressed");
        assert!(
            matches!(
                &err,
                Error::ElementStale {
                    reason: crate::error::StaleReason::Removed,
                    element,
                } if element.contains("Back")
            ),
            "{err:?}"
        );
        assert_eq!(err.delivery(), crate::error::Delivery::NotDelivered);
        assert_eq!(
            provider.actions().len(),
            before,
            "nothing reached the provider"
        );
        assert!(
            err.to_string().starts_with("Element stale (removed)"),
            "{err}"
        );
    }

    #[test]
    fn a_platform_failure_in_the_liveness_check_is_not_delivered() {
        // The check runs before dispatch, so a platform error from it
        // reached nothing, though a `Platform` error is `Unknown` by default.
        let provider = build_provider();
        let back = find_element(&provider, r#"button[name="Back"]"#);
        provider.fail_revalidate("Back", Error::platform(5, "the read of the node failed"));
        let before = provider.actions().len();
        let err = back.press().expect_err("the check failed");
        assert!(matches!(err, Error::Platform { code: 5, .. }), "{err:?}");
        assert_eq!(err.delivery(), crate::error::Delivery::NotDelivered);
        assert_eq!(provider.actions().len(), before, "nothing was dispatched");
        // The disposition adds nothing to the message.
        assert_eq!(
            err.to_string(),
            "Platform error (5): the read of the node failed"
        );
        // Every variant the check can fail with is not delivered.
        for e in [
            Error::platform(1, "x"),
            Error::timeout(std::time::Duration::from_secs(1)),
            Error::stale(crate::error::StaleReason::Removed, "button"),
            Error::Unsupported {
                feature: "revalidate".into(),
            },
        ] {
            provider.fail_revalidate("Back", e.clone());
            let err = back.press().expect_err("the check failed");
            assert_eq!(
                err.delivery(),
                crate::error::Delivery::NotDelivered,
                "{e:?}"
            );
        }
    }

    #[test]
    fn a_reused_id_with_another_role_is_identity_changed_not_retargeted() {
        let provider = build_provider();
        let back = find_element(&provider, r#"button[name="Back"]"#);
        provider.replace_node_role("Back", Role::TextField);
        let before = provider.actions().len();
        for result in [back.press(), back.focus(), back.check_alive()] {
            let err = result.expect_err("a different node must not be acted on");
            assert!(
                matches!(
                    err,
                    Error::ElementStale {
                        reason: crate::error::StaleReason::IdentityChanged,
                        ..
                    }
                ),
                "{err:?}"
            );
        }
        assert_eq!(provider.actions().len(), before);
    }

    #[test]
    fn perform_action_checks_liveness_too() {
        let provider = build_provider();
        let back = find_element(&provider, r#"button[name="Back"]"#);
        provider.remove_node("Back");
        assert!(matches!(
            back.perform_action("custom_thing"),
            Err(Error::ElementStale { .. })
        ));
    }

    // ── Document semantics (#476) ───────────────────────────────────

    #[test]
    fn document_semantics_are_fields_and_selector_attributes() {
        let provider = crate::mock::build_document_provider();
        let main = find_element(&provider, r#"landmark[landmark_type="main"]"#);
        assert_eq!(main.name.as_deref(), Some("Article"));
        assert_eq!(main.web_role.as_deref(), Some("main"));
        let h2 = find_element(&provider, r#"heading[heading_level="2"]"#);
        assert_eq!(h2.name.as_deref(), Some("Section"));
        let link = find_element(&provider, r#"link[url*="example.com"]"#);
        assert_eq!(link.link_url.as_deref(), Some("https://example.com/docs"));
        let live = find_element(&provider, r#"[live="polite"]"#);
        let region = live.live_region.as_ref().expect("live region");
        assert_eq!(region.atomic, Some(true));
        assert_eq!(region.relevant.as_deref(), Some("additions text"));
    }

    #[test]
    fn navigation_is_refused_with_its_replacement() {
        let err = Selector::parse("navigation").expect_err("no longer a role");
        assert!(
            matches!(&err, Error::InvalidSelector { message, .. }
                if message.contains(r#"landmark[landmark_type="navigation"]"#)),
            "{err:?}"
        );
        assert!(
            Selector::parse("navigation_bar").is_ok(),
            "other names are untouched"
        );
    }

    #[test]
    fn relations_come_back_in_request_order_and_unsupported_kinds_fail() {
        use crate::semantics::RelationKind as K;
        let provider = crate::mock::build_document_provider();
        let field = find_element(&provider, r#"text_field[name="Email"]"#);
        let rel = field
            .relations(&[K::DescribedBy, K::LabelledBy, K::Controls])
            .expect("relations");
        let kinds: Vec<_> = rel.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [K::DescribedBy, K::LabelledBy, K::Controls]);
        assert_eq!(rel[1].elements[0].name.as_deref(), Some("Email address"));
        assert_eq!(
            rel[0].elements[0].name.as_deref(),
            Some("We never share it")
        );
        assert!(
            rel[2].elements.is_empty(),
            "supported but empty is an empty list"
        );
        // `linked` is macOS-only; elsewhere the mock refuses it, as the
        // platform would.
        let linked = field.relations(&[K::Linked]);
        if cfg!(target_os = "macos") {
            assert!(linked.is_ok(), "{linked:?}");
        } else {
            assert!(matches!(linked, Err(Error::Unsupported { .. })));
        }
        // The labelled-by target is actionable: it is an Element.
        rel[1].elements[0].check_alive().expect("a live element");
    }
}
