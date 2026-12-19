use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::element::{Element, ElementData, TreeNode};
use crate::error::{Diagnosis, Error, Result};
use crate::event_provider::Subscription;
use crate::locator::Locator;
use crate::provider::Provider;
use crate::role::Role;

/// Polling interval shared by all timeout-bearing lookups (application and
/// shell-surface alike — see `shell.rs`).
pub(crate) const LOOKUP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Maximum number of running applications listed in a lookup-failure
/// diagnosis. Bounded per tenet 6 — diagnostics must not grow with an
/// unbounded environment.
const DIAG_APP_LIST_LIMIT: usize = 20;

/// Run `attempt` repeatedly until it succeeds or `timeout` elapses, treating
/// `SelectorNotMatched` as a "not yet" signal. All other errors short-circuit.
///
/// `Duration::ZERO` performs exactly one attempt — identical to a non-polling
/// call. On timeout, returns the last `SelectorNotMatched` error enriched
/// with `diagnose()`'s context. `diagnose` runs only on that terminal
/// failure (tenet 6: enrich at the terminal site, keep the retry signal
/// cheap).
fn poll_lookup<F, D>(timeout: Duration, mut attempt: F, diagnose: D) -> Result<App>
where
    F: FnMut() -> Result<App>,
    D: FnOnce() -> Diagnosis,
{
    crate::deadline::within(timeout, || {
        let start = Instant::now();
        loop {
            match crate::deadline::distrust(attempt()) {
                Ok(app) => return Ok(app),
                Err(e @ Error::SelectorNotMatched { .. }) => {
                    if start.elapsed() >= timeout
                        || !crate::deadline::pause(start, timeout, LOOKUP_POLL_INTERVAL)
                    {
                        return Err(merge_diagnosis(e, crate::deadline::for_diagnosis(diagnose)));
                    }
                }
                // A read the deadline cut short: the lookup timed out with
                // that read still pending (issue #531). `diagnose` is not
                // run: it enumerates applications, which is the read that
                // just hung.
                Err(e) => match crate::deadline::pending_of(&e) {
                    Some(pending) => {
                        let mut d = e.diagnosis().cloned().unwrap_or_default();
                        d.pending = pending;
                        return Err(Error::timeout(start.elapsed()).diagnose(d));
                    }
                    None => return Err(e),
                },
            }
        }
    })
}

/// Merge terminal-site context into an error that may already carry a cheap
/// diagnosis from its construction site (e.g. the enumeration counts that
/// `Provider::app_by_pid` records). Fields already present win — they
/// describe the actual failing attempt.
fn merge_diagnosis(err: Error, extra: Diagnosis) -> Error {
    let mut d = err.diagnosis().cloned().unwrap_or_default();
    if d.condition.is_none() {
        d.condition = extra.condition;
    }
    if d.last_observed.is_none() {
        d.last_observed = extra.last_observed;
    }
    if d.candidates.is_empty() {
        d.candidates = extra.candidates;
    }
    if d.scope.is_none() {
        d.scope = extra.scope;
    }
    err.diagnose(d)
}

/// Tag the foreground application within an enumerated app list.
///
/// Resolves the focused app's pid *once* via [`Provider::focused_app`] and
/// sets [`StateSet::focused`](crate::element::StateSet::focused) on the
/// entry that is actually in the foreground, so `App::is_foreground` reflects
/// foreground status for apps obtained through `list`/`find` without a per-app
/// focus query.
///
/// Tagging is process-scoped: all native registrations with the foreground
/// PID represent the same public application. To identify the exact window,
/// inspect the `active` flag on [`App::windows`] instead.
///
/// "Nothing is focused" ([`Error::SelectorNotMatched`]) is not an error here:
/// it leaves every entry untagged (`focused = false`). Any other error is a
/// genuine focus-resolution failure and propagates rather than being silently
/// swallowed (tenet 1) — on every backend the focus query needs no more access
/// than the enumeration that produced `apps`.
fn tag_focused(provider: &Arc<dyn Provider>, apps: &mut [ElementData]) -> Result<()> {
    let focused = match provider.focused_app() {
        Ok(data) => Some(data),
        Err(Error::SelectorNotMatched { .. }) => None,
        Err(e) => return Err(e),
    };
    for app in apps.iter_mut() {
        app.states.focused = focused.as_ref().is_some_and(|f| {
            same_window_identity(app, f) || (app.pid.is_some() && app.pid == f.pid)
        });
    }
    Ok(())
}

/// Collapse native registrations into the process-level applications exposed
/// by the public API. Entries without a PID cannot be proven equivalent and
/// remain distinct.
fn dedup_processes(apps: Vec<ElementData>) -> Vec<ElementData> {
    let mut seen = std::collections::HashSet::new();
    apps.into_iter()
        .filter(|app| app.pid.is_none_or(|pid| seen.insert(pid)))
        .collect()
}

/// Bounded "what *is* running" snapshot for application-lookup failures:
/// the candidate list a consumer would otherwise produce by hand-logging
/// `App::list()` around the failure.
fn running_apps_diagnosis(provider: &Arc<dyn Provider>) -> Diagnosis {
    running_apps_diagnosis_with(provider, provider.list_apps())
}

/// Reuse the last enumeration from this lookup when it already read the
/// applications. This is local to a single call, not a cache: later lookups
/// enumerate again, and a timeout describes the actual final observation.
fn running_apps_diagnosis_with(
    provider: &Arc<dyn Provider>,
    observed: Result<Vec<ElementData>>,
) -> Diagnosis {
    let candidates = match observed {
        Ok(apps) => {
            let total = apps.len();
            let mut out: Vec<String> = apps
                .iter()
                .take(DIAG_APP_LIST_LIMIT)
                .map(|a| {
                    let pid = a.pid.map(|p| format!(" (pid={p})")).unwrap_or_default();
                    format!("\"{}\"{pid}", a.name.clone().unwrap_or_default())
                })
                .collect();
            if total > DIAG_APP_LIST_LIMIT {
                out.push(format!("… (+{} more)", total - DIAG_APP_LIST_LIMIT));
            }
            out
        }
        // Surface the collection failure inside the diagnosis instead of
        // dropping it (tenet 1) — the original lookup error still wins.
        Err(e) => vec![format!("(application enumeration failed: {e})")],
    };
    let mut candidates = candidates;
    match provider.unlisted_apps() {
        Ok(unlisted) => {
            let total = unlisted.len();
            candidates.extend(
                unlisted
                    .into_iter()
                    .take(DIAG_APP_LIST_LIMIT)
                    .map(|note| format!("(not listed: {note})")),
            );
            if total > DIAG_APP_LIST_LIMIT {
                candidates.push(format!(
                    "(… +{} more not listed)",
                    total - DIAG_APP_LIST_LIMIT
                ));
            }
        }
        Err(e) => candidates.push(format!("(scan for unlisted applications failed: {e})")),
    }
    Diagnosis {
        condition: Some("application discovery".to_string()),
        candidates,
        ..Diagnosis::default()
    }
}

/// Whether two element snapshots identify the same window (or the same
/// Application entry).
///
/// Keyed by the platform's stable identity: `stable_id` — on Linux the D-Bus
/// object path, scoped by the access bus name recorded in `raw["bus_name"]`
/// (two bus connections of one process can expose distinct windows under the
/// same path), on Windows the native HWND for top-level windows. Elements
/// without a stable_id (macOS `AXIdentifier` is often absent) key on the
/// handle, which is unique per built node within one enumeration — distinct
/// windows are never merged on presentation data like a shared title and
/// bounds.
pub(crate) fn same_window_identity(a: &ElementData, b: &ElementData) -> bool {
    fn key(d: &ElementData) -> String {
        d.stable_id
            .clone()
            .map(|sid| match d.raw.get("bus_name") {
                Some(serde_json::Value::String(bus)) => format!("{bus}:{sid}"),
                _ => sid,
            })
            .unwrap_or_else(|| format!("h{}", d.handle))
    }
    key(a) == key(b)
}

/// Most web areas [`App::enable_web_accessibility`] inspects per app root.
/// One populated area is enough; the cap bounds a page of many frames.
const WEB_AREA_SCAN_LIMIT: usize = 16;

/// What one [`App::web_content`] scan saw.
#[derive(Debug, Default)]
struct WebContent {
    areas: usize,
    populated: usize,
}

impl WebContent {
    fn describe(&self) -> String {
        match self.areas {
            0 => "no web_area in the app's tree".to_string(),
            n => format!("{n} web_area(s), none with children"),
        }
    }
}

/// A running application, the entry point for accessibility queries.
///
/// `App` is **not** an [`Element`] — it represents the application as a whole
/// and provides a [`locator`](App::locator) to search its accessibility tree.
pub struct App {
    /// Application name.
    pub name: String,
    /// Process ID.
    pub pid: Option<u32>,
    /// The underlying element data for this application.
    pub data: ElementData,
    provider: Arc<dyn Provider>,
}

impl App {
    /// Find an application matching `predicate`, using an explicit provider.
    ///
    /// Prefer `App::find` from the `xa11y` crate which uses the global
    /// singleton provider. `predicate` runs against each running app's
    /// [`ElementData`] on every poll; the first match in enumeration order
    /// wins. Timeout / polling semantics match
    /// [`by_name_with`](Self::by_name_with): `Duration::ZERO` performs a
    /// single attempt, only [`Error::SelectorNotMatched`] triggers a retry,
    /// and a failing `list_apps()` short-circuits.
    ///
    /// For a predicate that can itself fail, see
    /// [`try_find_with`](Self::try_find_with).
    pub fn find_with<F>(
        provider: Arc<dyn Provider>,
        timeout: Duration,
        predicate: F,
    ) -> Result<Self>
    where
        F: Fn(&ElementData) -> bool,
    {
        Self::try_find_with(provider, timeout, move |d| Ok(predicate(d)))
    }

    /// Like [`find_with`](Self::find_with), but with a fallible predicate.
    ///
    /// The predicate's result drives the same retry contract the lookup uses
    /// for the apps it enumerates: `Ok(false)` means "not this one, keep
    /// polling", while `Err(_)` aborts the search immediately and propagates
    /// — it is *not* treated as "no match". Language bindings use this so a
    /// predicate exception fails fast instead of being silently swallowed and
    /// surfacing later as a spurious timeout.
    pub fn try_find_with<F>(
        provider: Arc<dyn Provider>,
        timeout: Duration,
        predicate: F,
    ) -> Result<Self>
    where
        F: Fn(&ElementData) -> Result<bool>,
    {
        // Predicate finders tag the foreground app so the predicate can match
        // on `focused` (e.g. `find(|a| a.focused)`) and matched apps carry
        // correct foreground state.
        Self::find_matching(
            provider,
            timeout,
            predicate,
            || "application matching predicate".to_string(),
            true,
        )
    }

    /// Shared predicate-based discovery loop. `describe` supplies the
    /// [`Error::SelectorNotMatched`] selector string so name/pid lookups keep
    /// their specific, actionable error messages while sharing one match loop.
    ///
    /// `tag_focus` controls whether each poll resolves the foreground app and
    /// tags it onto the enumerated candidates. The predicate finders enable it
    /// (so `focused` is visible to the predicate); `by_name` disables it — a
    /// name lookup neither needs foreground state nor should pay the per-tick
    /// focus query (and shouldn't gain a focus-resolution failure mode).
    fn find_matching<F, D>(
        provider: Arc<dyn Provider>,
        timeout: Duration,
        predicate: F,
        describe: D,
        tag_focus: bool,
    ) -> Result<Self>
    where
        F: Fn(&ElementData) -> Result<bool>,
        D: Fn() -> String,
    {
        let diag_provider = Arc::clone(&provider);
        let last_apps = std::cell::RefCell::new(Vec::new());
        poll_lookup(
            timeout,
            || {
                // Discovery is platform-specific (CGWindowList on macOS, AT-SPI
                // registry on Linux, UIA desktop root on Windows). `list_apps()`
                // is the canonical enumeration primitive and we filter in Rust,
                // so app names containing `"`, `]`, or other characters
                // significant in the selector grammar don't need escaping.
                //
                // Errors from `list_apps()` propagate so callers can distinguish
                // "app not found" from "accessibility is broken". A predicate
                // error propagates for the same reason — `poll_lookup` only
                // retries `SelectorNotMatched`, so anything else fails fast.
                let mut apps = dedup_processes(provider.list_apps()?);
                if tag_focus {
                    tag_focused(&provider, &mut apps)?;
                }
                // Save the observation before user predicates run: a predicate
                // can itself return the retryable SelectorNotMatched variant.
                last_apps.replace(apps);
                for data in last_apps.borrow().iter() {
                    if predicate(data)? {
                        return Ok(Self::from_data(Arc::clone(&provider), data.clone()));
                    }
                }
                Err(Error::selector_not_matched(describe()))
            },
            || running_apps_diagnosis_with(&diag_provider, Ok(last_apps.take())),
        )
    }

    /// Find an application by exact name, using an explicit provider.
    ///
    /// Prefer `App::by_name` from the `xa11y` crate which uses the global
    /// singleton provider. Use this variant when you need to supply a specific
    /// provider (e.g. a mock in unit tests).
    ///
    /// Polls the accessibility API until the app appears or `timeout` elapses.
    /// `Duration::ZERO` performs exactly one attempt (no waiting). Only
    /// [`Error::SelectorNotMatched`] triggers a retry; other errors
    /// (permission, parse, platform) short-circuit immediately.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidSelector`] if `name` contains a double quote
    /// (`"`). The not-found diagnostic for this lookup is the selector string
    /// `application[name="<name>"]`, and the selector grammar has no escape
    /// sequence for quotes inside attribute values, so such a name cannot be
    /// represented — rather than emitting a malformed selector, the lookup is
    /// rejected up front. Use [`find_with`](Self::find_with) with a name
    /// predicate to locate apps whose names contain double quotes.
    pub fn by_name_with(
        provider: Arc<dyn Provider>,
        name: &str,
        timeout: Duration,
    ) -> Result<Self> {
        // The selector grammar's attribute values (`"..."` / `'...'`) have no
        // escape support (see `selector.rs`), so a name containing `"` would
        // interpolate into a malformed `application[name="..."]` selector
        // string below. Surface that clearly instead of producing it.
        if name.contains('"') {
            return Err(Error::InvalidSelector {
                selector: name.to_string(),
                message: "app name contains a double quote, which cannot be escaped in the \
                          selector grammar; use App::find_with with a name predicate instead"
                    .to_string(),
            });
        }
        // `tag_focus = false`: a name lookup doesn't need foreground state, so
        // it skips the per-tick focus query (apps from `by_name` therefore
        // report `focused() == false` — use `list`/`find` to query foreground
        // status).
        Self::find_matching(
            provider,
            timeout,
            |d| Ok(d.name.as_deref() == Some(name)),
            || format!(r#"application[name="{}"]"#, name),
            false,
        )
    }

    /// Find an application by process ID, using an explicit provider.
    ///
    /// Prefer `App::by_pid` from the `xa11y` crate which uses the global
    /// singleton provider.
    ///
    /// This is the supported way to **wait for a freshly launched process to
    /// surface** in the accessibility tree: the lookup polls
    /// [`Provider::app_by_pid`] until the application becomes reachable or
    /// `timeout` elapses, covering the window between process spawn and the
    /// platform bridge registering the app (slow CI runners, toolkits that
    /// initialise accessibility lazily). There is no need to hand-roll a
    /// poll over [`list_with`](Self::list_with).
    ///
    /// Timeout / polling semantics match [`by_name_with`](Self::by_name_with):
    /// `Duration::ZERO` performs exactly one attempt, only
    /// [`Error::SelectorNotMatched`] ("not reachable yet") triggers a retry,
    /// and permission / platform errors short-circuit immediately.
    ///
    /// Where the platform supports it (macOS AX, Windows UIA), the provider
    /// attaches to the process directly instead of filtering app enumeration,
    /// so an app whose window is still unnamed mid-startup is found as soon
    /// as the accessibility API can reach it.
    pub fn by_pid_with(provider: Arc<dyn Provider>, pid: u32, timeout: Duration) -> Result<Self> {
        let diag_provider = Arc::clone(&provider);
        let start = Instant::now();
        poll_lookup(
            timeout,
            || {
                let data = provider.app_by_pid(pid)?;
                Ok(Self::from_data(Arc::clone(&provider), data))
            },
            || running_apps_diagnosis(&diag_provider),
        )
        .map_err(|err| match err {
            // The loop gave up. Ask the backend whether it knows why the
            // process stayed unreachable, once, for the error the caller sees.
            Error::SelectorNotMatched { .. } => {
                let failure = crate::deadline::for_diagnosis(|| {
                    provider.app_by_pid_failure(pid, start.elapsed())
                });
                match failure {
                    // Still "app absent": keep the loop's diagnosis (the
                    // running-apps candidates) under the hook's own fields.
                    Some(better @ Error::SelectorNotMatched { .. }) => {
                        merge_diagnosis(better, err.diagnosis().cloned().unwrap_or_default())
                    }
                    Some(better) => better,
                    None => err,
                }
            }
            other => other,
        })
    }

    /// Resolve the application that currently holds the system foreground,
    /// using an explicit provider.
    ///
    /// Prefer `App::foreground` from the `xa11y` crate which uses the global
    /// singleton provider.
    ///
    /// Identifies the foreground application via each platform's canonical
    /// mechanism: the system-wide `AXUIElement`'s focused-application attribute
    /// (macOS), `GetForegroundWindow` + `ElementFromHandle` (Windows), and the
    /// focused element's `Application` ancestor in the AT-SPI registry (Linux).
    /// Unlike [`find_with`](Self::find_with) with a `|d| d.states.focused`
    /// predicate — which enumerates apps and tags foreground state by pid —
    /// this calls the platform foreground query directly. The result is the
    /// foreground *process*'s `Application` node — one per process on every
    /// platform — not the exact window holding the foreground. On Windows the
    /// query resolves the foreground HWND to its process's synthesized
    /// `Application` node instead of returning the window itself (the modal
    /// case; issues #304/#305). To reach the exact foreground window, list the
    /// node's [`windows`](Self::windows) and pick the one reporting
    /// [`active`](crate::element::StateSet::active).
    ///
    /// Timeout / polling semantics match [`by_name_with`](Self::by_name_with):
    /// `Duration::ZERO` performs exactly one attempt, only
    /// [`Error::SelectorNotMatched`] ("nothing currently holds focus" — focus
    /// rests on the desktop / shell, or the screen is locked) triggers a retry,
    /// and any other error short-circuits immediately. The returned `App`
    /// always reports [`is_foreground()`](Self::is_foreground) `== true`.
    pub fn foreground_with(provider: Arc<dyn Provider>, timeout: Duration) -> Result<Self> {
        let diag_provider = Arc::clone(&provider);
        poll_lookup(
            timeout,
            || {
                let mut data = provider.focused_app()?;
                // focused_app resolves the foreground app by definition; tag it
                // so `App::is_foreground()` agrees with how list/find populate
                // the flag.
                data.states.focused = true;
                Ok(Self::from_data(Arc::clone(&provider), data))
            },
            || running_apps_diagnosis(&diag_provider),
        )
    }

    /// List all running applications, using an explicit provider.
    ///
    /// Prefer `App::list` from the `xa11y` crate which uses the global
    /// singleton provider.
    pub fn list_with(provider: Arc<dyn Provider>) -> Result<Vec<Self>> {
        // Collapse platform registrations by pid: a public App consistently
        // represents a process on every backend.
        let mut datas = dedup_processes(provider.list_apps()?);
        // Mark the foreground app (one focus query) so `App::focused` is
        // populated across the returned list without an extra call per app.
        tag_focused(&provider, &mut datas)?;
        Ok(datas
            .into_iter()
            .map(|d| Self::from_data(Arc::clone(&provider), d))
            .collect())
    }

    /// List the top-level windows of the process owning `data`, using an
    /// explicit provider.
    ///
    /// Prefer [`App::windows`], which uses this `App`'s provider.
    ///
    /// `data` must be an `Application` element. Passing any other role is an
    /// [`Error::ActionNotSupported`] naming the role; the "windows of a
    /// window" question has no meaning once app entries stopped being
    /// windows. On Windows the children of the synthetic `Application` node
    /// *are* the process's top-level windows, so this returns them in
    /// enumeration (z-) order; on macOS and Linux it is the same
    /// `app_windows` + `Window|Dialog` filter applied to the platform's
    /// Application node.
    ///
    /// The listing is **process-complete**: macOS and Windows guarantee one
    /// Application node per pid, so the single node's children already cover
    /// the process, but the Linux AT-SPI registry can register several
    /// `Application` entries for one pid (a main application plus a dialog
    /// exposed as its own app node), and each entry's `get_children` answer is
    /// only its own windows. `App::by_pid` resolves a single entry, so
    /// without aggregation `by_pid(pid).windows()` would silently omit the
    /// sibling entries' windows. Every same-pid entry is therefore merged and
    /// deduplicated by the platform's stable identity — the same key the
    /// `xa11y windows` listing applies per pid, with one subtle difference:
    /// results here keep the *windows* of the calling entry first, in
    /// enumeration order, followed by the other entries' windows (registry
    /// order), so a window is never listed twice whatever the entry count.
    /// The merge runs only for providers that can split a process across
    /// entries ([`Provider::splits_app_across_entries`]): on macOS and
    /// Windows one entry covers the process, so `list_apps` is not
    /// re-enumerated there at all.
    pub fn windows_with(provider: Arc<dyn Provider>, data: &ElementData) -> Result<Vec<Element>> {
        if data.role != Role::Application {
            return Err(Error::ActionNotSupported {
                action: "windows".into(),
                role: data.role,
            });
        }
        let roots = provider.app_roots(data)?;
        let mut children = Vec::new();
        for root in &roots {
            for child in provider.app_windows(root)? {
                if !children.iter().any(|c| same_window_identity(c, &child)) {
                    children.push(child);
                }
            }
        }
        // Only providers that can expose several Application entries per pid
        // need the cross-entry merge. On macOS and Windows one entry covers
        // the process, so re-enumerating `list_apps` here would be pure waste
        // — and a re-enumeration rebuilds macOS data with fresh handles, so
        // windows without an AXIdentifier would no longer deduplicate and
        // `windows()` would report each window twice. See
        // `Provider::splits_app_across_entries`.
        if roots.len() == 1 {
            if let Some(pid) = data.pid {
                if provider.splits_app_across_entries() {
                    for entry in provider.list_apps()? {
                        // Skip the calling entry itself (its children are already in
                        // the list) — identified by the same stable-identity key, not
                        // by handle: entries are rebuilt per query on Linux, so the
                        // handle differs across calls while the stable identity
                        // (D-Bus object path scoped by bus name) does not.
                        if entry.pid != Some(pid) || same_window_identity(&entry, data) {
                            continue;
                        }
                        for child in provider.app_windows(&entry)? {
                            if !children.iter().any(|c| same_window_identity(c, &child)) {
                                children.push(child);
                            }
                        }
                    }
                }
            }
        }
        Ok(children
            .into_iter()
            .filter(|d| matches!(d.role, Role::Window | Role::Dialog))
            .map(|d| Element::new(d, Arc::clone(&provider)))
            .collect())
    }

    /// List the top-level windows of this application.
    ///
    /// Each call queries the provider — results are not cached. The windows
    /// are the application's top-level windows with role `window` or
    /// `dialog`, in enumeration order. On Windows the application entry is a
    /// synthesized process node; this listing includes native dialogs even
    /// when UIA nests them below a main window. macOS's Application node
    /// has the same one-entry-per-process property. On Linux the answer is
    /// process-complete: [`App::windows_with`] merges the filtered children of
    /// every same-pid AT-SPI Application entry (an app that registers several
    /// entries reports its whole process), so the results need not be the
    /// direct children of this node and no single z-order spans them. Calling
    /// `windows` on a non-Application element (e.g. a window from a previous
    /// release, or the `Window` entries this API used to return on Windows)
    /// fails with [`Error::ActionNotSupported`] rather than silently
    /// answering a question that no longer has a meaning.
    pub fn windows(&self) -> Result<Vec<Element>> {
        Self::windows_with(Arc::clone(&self.provider), &self.data)
    }

    /// Reconstruct an application snapshot in a language binding without
    /// repeating discovery or losing the process-scoped core operations.
    #[doc(hidden)]
    pub fn from_data(provider: Arc<dyn Provider>, data: ElementData) -> Self {
        let name = data.name.clone().unwrap_or_default();
        let pid = data.pid;
        Self {
            name,
            pid,
            data,
            provider,
        }
    }

    /// Create a [`Locator`] to search this application's accessibility tree.
    pub fn locator(&self, selector: &str) -> Locator {
        Locator::new_for_app(Arc::clone(&self.provider), self.data.clone(), selector)
    }

    /// Subscribe to accessibility events from this application.
    pub fn subscribe(&self) -> Result<Subscription> {
        self.provider.subscribe(&self.data)
    }

    /// Subscribe to some kinds of event, or with another buffer size.
    ///
    /// A kind this platform never sends fails [`Error::Unsupported`]
    /// (`crate::Error`) at once, with the capability table's reason, rather
    /// than leaving a wait for it to time out.
    pub fn subscribe_with(
        &self,
        options: &crate::event_provider::SubscribeOptions,
    ) -> Result<Subscription> {
        crate::event_provider::subscribe_with(&*self.provider, &self.data, options)
    }

    /// Get direct children (typically windows) of this application.
    pub fn children(&self) -> Result<Vec<Element>> {
        let mut children = Vec::new();
        for root in self.provider.app_roots(&self.data)? {
            for child in self.provider.get_children(Some(&root))? {
                if !children.iter().any(|c| same_window_identity(c, &child)) {
                    children.push(child);
                }
            }
        }
        Ok(children
            .into_iter()
            .map(|d| Element::new(d, Arc::clone(&self.provider)))
            .collect())
    }

    /// Capture the application's accessibility tree as a recursive snapshot,
    /// rooted at the application element.
    ///
    /// Includes children from every native registration of the process. See
    /// [`Element::tree`] for `max_depth` semantics.
    pub fn tree(&self, max_depth: Option<usize>) -> Result<TreeNode> {
        crate::element::build_tree_node(&self.as_element(), max_depth, || self.children())
    }

    /// Read the application's accessibility tree into a bounded, flat
    /// [`Capture`](crate::capture::Capture), rooted at the application
    /// element. The root's children are those of every native registration
    /// of the process, as in [`Self::children`].
    pub fn capture(
        &self,
        options: &crate::capture::CaptureOptions,
    ) -> Result<crate::capture::Capture> {
        crate::capture::capture_from(
            self.as_element(),
            |_| {
                let children = self.children()?;
                Ok((children.len(), Box::new(children.into_iter())))
            },
            options,
        )
    }

    /// Render the application's accessibility tree as an indented string,
    /// rooted at the application element.
    ///
    /// The primary inspection helper for figuring out the role/name of every
    /// element in an app before writing selectors. Includes all process
    /// registrations, like [`Self::tree`]. See [`Element::dump`] for the output format.
    pub fn dump(&self, max_depth: Option<usize>) -> Result<String> {
        let mut out = String::new();
        crate::element::write_tree_node(&self.tree(max_depth)?, 0, &mut out);
        Ok(out)
    }

    /// Turn on the accessibility tree for the app's web content, then wait
    /// up to `timeout` for that content to appear.
    ///
    /// Chromium and Electron apps build the accessibility tree for their web
    /// content only when a client asks for it. Until then a selector for a
    /// button on the page finds nothing, though the button is on screen.
    /// This method makes that request. It is never made implicitly, because
    /// building the tree costs the app memory and CPU for as long as it runs.
    ///
    /// - **macOS**: sets `AXManualAccessibility` (Electron) on the
    ///   application element and reads it back. The request counts as taken
    ///   when the write succeeds or the value reads back set, because apps
    ///   give different evidence: Chromium can answer the write with an error
    ///   and still read back `true`, and Electron accepts the write and reads
    ///   back `false`. When neither holds, this returns
    ///   [`Error::AccessibilityNotEnabled`] naming what the write and the read
    ///   returned; relaunch such an app with
    ///   `--force-renderer-accessibility`. xa11y never sets
    ///   `AXEnhancedUserInterface` (what VoiceOver sets), which changes the
    ///   app's behaviour for every client. The method does not check that
    ///   the app is Chromium-based: an app that keeps the value counts as
    ///   having taken the request, and then this waits for web content that
    ///   may never appear and returns [`Error::Timeout`].
    ///
    ///   **Side effect:** the attribute stays set to `true` on the app after
    ///   this returns, and xa11y does not restore it, so call this only on
    ///   apps whose web content you need.
    /// - **Linux and Windows**: return [`Error::Unsupported`] naming what to
    ///   do instead. On Linux the switch is a launch-time flag
    ///   (`--force-renderer-accessibility`, plus `ACCESSIBILITY_ENABLED=1` in
    ///   a session without a settings daemon). On Windows Chromium builds the
    ///   tree on its own when a UI Automation client connects.
    ///
    /// Once the request is accepted, this polls until some `web_area` in the
    /// app has at least one child. When `timeout` runs out first, it returns
    /// [`Error::Timeout`] whose diagnosis says how many web areas it saw.
    /// `Duration::ZERO` checks once.
    pub fn enable_web_accessibility(&self, timeout: Duration) -> Result<()> {
        crate::deadline::within(timeout, || self.enable_web_accessibility_within(timeout))
    }

    /// The body of [`Self::enable_web_accessibility`], run inside its
    /// deadline.
    fn enable_web_accessibility_within(&self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        let condition = || {
            format!(
                "web content of {} (a web_area with at least one child)",
                self.describe()
            )
        };
        let mut previous: Option<WebContent> = None;
        let timed_out = |observed: Option<&WebContent>, pending: Option<String>| {
            let mut d = Diagnosis::new().condition(condition());
            d.last_observed = observed.map(WebContent::describe);
            d.pending = pending;
            Error::timeout(start.elapsed()).diagnose(d)
        };
        let read = |r: Result<WebContent>, previous: Option<&WebContent>| {
            crate::deadline::distrust(r).map_err(|e| match crate::deadline::pending_of(&e) {
                Some(pending) => timed_out(previous, pending),
                None => e,
            })
        };
        read(
            self.provider
                .enable_web_accessibility(&self.data)
                .map(|()| WebContent::default()),
            None,
        )?;
        loop {
            let observed = read(self.web_content(), previous.as_ref())?;
            if observed.populated > 0 {
                return Ok(());
            }
            if start.elapsed() >= timeout
                || !crate::deadline::pause(start, timeout, LOOKUP_POLL_INTERVAL)
            {
                return Err(timed_out(Some(&observed), None));
            }
            previous = Some(observed);
        }
    }

    /// One look at the app's web areas: how many there are, and how many
    /// have children. Bounded by [`WEB_AREA_SCAN_LIMIT`].
    ///
    /// A web area that goes stale mid-scan is the page rebuilding while the
    /// tree fills, which is what this poll waits through, so
    /// [`Error::ElementStale`] counts as "not yet" for that root or area.
    /// Every other error propagates.
    fn web_content(&self) -> Result<WebContent> {
        let selector = crate::selector::Selector::parse("web_area")?;
        let mut observed = WebContent::default();
        for root in self.provider.app_roots(&self.data)? {
            let areas =
                match self
                    .provider
                    .find_elements(&root, &selector, Some(WEB_AREA_SCAN_LIMIT), None)
                {
                    Ok(areas) => areas,
                    Err(Error::ElementStale { .. }) => continue,
                    Err(e) => return Err(e),
                };
            for area in areas {
                observed.areas += 1;
                match self.provider.get_children(Some(&area)) {
                    Ok(children) if !children.is_empty() => observed.populated += 1,
                    Ok(_) | Err(Error::ElementStale { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(observed)
    }

    /// `application "Name" (pid=N)`, for diagnoses.
    fn describe(&self) -> String {
        let pid = self.pid.map(|p| format!(" (pid={p})")).unwrap_or_default();
        format!("application \"{}\"{pid}", self.name)
    }

    /// Get an [`Element`] handle for the application root.
    ///
    /// This represents one native root. On a platform with several roots per
    /// process, use App-level `tree`, `dump`, `children`, and `locator` for the
    /// complete process scope.
    pub fn as_element(&self) -> Element {
        Element::new(self.data.clone(), Arc::clone(&self.provider))
    }

    /// Whether this application is the foreground application.
    ///
    /// Named `is_foreground` because "focused" is reserved for element-level
    /// keyboard focus ([`StateSet::focused`](crate::element::StateSet::focused))
    /// elsewhere in the API; this is the foreground-*application* flag.
    ///
    /// Populated when the `App` is obtained via [`list_with`](Self::list_with)
    /// or the predicate finders ([`find_with`](Self::find_with) /
    /// [`try_find_with`](Self::try_find_with) — where it is also visible to the
    /// predicate via `d.states.focused`, so `find(|a| a.states.focused)` selects
    /// the foreground app). The value is a point-in-time snapshot taken when the
    /// `App` was resolved. Apps obtained directly via
    /// [`by_pid_with`](Self::by_pid_with) carry the platform's raw app-element
    /// focus state instead (typically `false`).
    ///
    /// This identifies the foreground process. The window-level `active`
    /// state identifies the exact foreground window returned by `windows()`.
    /// Use [`foreground_with`](Self::foreground_with) (or `App::foreground`
    /// from the `xa11y` crate) to resolve the foreground application directly,
    /// then pick the exact foreground window from its [`windows`](Self::windows)
    /// by the [`active`](crate::element::StateSet::active) state.
    pub fn is_foreground(&self) -> bool {
        self.data.states.focused
    }

    /// Deprecated alias for [`is_foreground`](Self::is_foreground).
    #[deprecated(
        note = "renamed to `is_foreground`; `focused` refers to element keyboard focus elsewhere in the API"
    )]
    pub fn focused(&self) -> bool {
        self.is_foreground()
    }

    /// Get the provider reference.
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }
}

impl std::fmt::Display for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "application \"{}\"", self.name)
    }
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("name", &self.name)
            .field("pid", &self.pid)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::build_provider;
    use crate::role::Role;

    fn mock_app() -> App {
        let provider: Arc<dyn Provider> = build_provider();
        App::by_name_with(provider, "TestApp", Duration::ZERO)
            .expect("TestApp must exist in mock tree")
    }

    #[test]
    fn a_provider_that_states_no_capabilities_does_not_borrow_the_hosts() {
        // FocusModeProvider overrides nothing about capabilities.
        let provider = FocusModeProvider::new(FocusMode::None);
        assert!(matches!(
            provider.capabilities(),
            Err(Error::Unsupported { .. })
        ));
    }

    #[test]
    fn a_tree_drops_a_child_that_went_stale_but_not_an_evicted_one() {
        let provider = build_provider();
        provider.fail_children(
            "Navigation",
            Error::stale(crate::StaleReason::Removed, "toolbar"),
        );
        let dyn_provider: Arc<dyn Provider> = provider.clone();
        let app = App::by_name_with(dyn_provider, "TestApp", Duration::ZERO).expect("app");
        let dump = app
            .dump(None)
            .expect("a vanished subtree does not fail the dump");
        assert!(!dump.contains("Navigation"), "{dump}");
        assert!(dump.contains("Content"), "{dump}");

        provider.fail_children(
            "Navigation",
            Error::stale(crate::StaleReason::Evicted, "toolbar"),
        );
        assert!(matches!(
            app.tree(None),
            Err(Error::ElementStale {
                reason: crate::StaleReason::Evicted,
                ..
            })
        ));
    }

    /// What [`FocusModeProvider`] reports from `focused_app`.
    enum FocusMode {
        /// No application currently holds focus.
        None,
        /// Focus resolution hit a genuine platform failure.
        Error,
    }

    /// Wraps the standard mock provider but overrides `focused_app` so the
    /// foreground-tagging error paths can be exercised. Everything else
    /// delegates to the inner mock.
    struct FocusModeProvider {
        inner: Arc<crate::mock::MockProvider>,
        mode: FocusMode,
        /// What `unlisted_apps` reports.
        unlisted: Vec<String>,
    }

    impl FocusModeProvider {
        fn new(mode: FocusMode) -> Self {
            Self {
                inner: build_provider(),
                mode,
                unlisted: Vec::new(),
            }
        }
    }

    impl Provider for FocusModeProvider {
        fn unlisted_apps(&self) -> Result<Vec<String>> {
            Ok(self.unlisted.clone())
        }
        fn focused_app(&self) -> Result<ElementData> {
            match self.mode {
                FocusMode::None => Err(Error::selector_not_matched("focused application")),
                FocusMode::Error => Err(Error::platform(99, "focus query failed")),
            }
        }
        fn get_children(&self, e: Option<&ElementData>) -> Result<Vec<ElementData>> {
            self.inner.get_children(e)
        }
        fn get_parent(&self, e: &ElementData) -> Result<Option<ElementData>> {
            self.inner.get_parent(e)
        }
        fn list_apps(&self) -> Result<Vec<ElementData>> {
            self.inner.list_apps()
        }
        fn list_shell_surfaces(
            &self,
        ) -> Result<Vec<(crate::shell::ShellSurfaceKind, ElementData)>> {
            self.inner.list_shell_surfaces()
        }
        fn press(&self, e: &ElementData) -> Result<()> {
            self.inner.press(e)
        }
        fn focus(&self, e: &ElementData) -> Result<()> {
            self.inner.focus(e)
        }
        fn blur(&self, e: &ElementData) -> Result<()> {
            self.inner.blur(e)
        }
        fn toggle(&self, e: &ElementData) -> Result<()> {
            self.inner.toggle(e)
        }
        fn select(&self, e: &ElementData) -> Result<()> {
            self.inner.select(e)
        }
        fn expand(&self, e: &ElementData) -> Result<()> {
            self.inner.expand(e)
        }
        fn collapse(&self, e: &ElementData) -> Result<()> {
            self.inner.collapse(e)
        }
        fn show_menu(&self, e: &ElementData) -> Result<()> {
            self.inner.show_menu(e)
        }
        fn increment(&self, e: &ElementData) -> Result<()> {
            self.inner.increment(e)
        }
        fn decrement(&self, e: &ElementData) -> Result<()> {
            self.inner.decrement(e)
        }
        fn scroll_into_view(&self, e: &ElementData) -> Result<()> {
            self.inner.scroll_into_view(e)
        }
        fn set_value(&self, e: &ElementData, v: &str) -> Result<()> {
            self.inner.set_value(e, v)
        }
        fn set_numeric_value(&self, e: &ElementData, v: f64) -> Result<()> {
            self.inner.set_numeric_value(e, v)
        }
        fn type_text(&self, e: &ElementData, t: &str) -> Result<()> {
            self.inner.type_text(e, t)
        }
        fn set_text_selection(&self, e: &ElementData, s: u32, end: u32) -> Result<()> {
            self.inner.set_text_selection(e, s, end)
        }
        fn perform_action(&self, e: &ElementData, a: &str) -> Result<()> {
            self.inner.perform_action(e, a)
        }
        fn activate(&self, e: &ElementData) -> Result<()> {
            self.inner.activate(e)
        }
        fn minimize(&self, e: &ElementData) -> Result<()> {
            self.inner.minimize(e)
        }
        fn maximize(&self, e: &ElementData) -> Result<()> {
            self.inner.maximize(e)
        }
        fn enter_fullscreen(&self, e: &ElementData) -> Result<()> {
            self.inner.enter_fullscreen(e)
        }
        fn restore(&self, e: &ElementData) -> Result<()> {
            self.inner.restore(e)
        }
        fn close(&self, e: &ElementData) -> Result<()> {
            self.inner.close(e)
        }
        fn move_to(&self, e: &ElementData, x: i32, y: i32) -> Result<()> {
            self.inner.move_to(e, x, y)
        }
        fn resize_to(&self, e: &ElementData, w: u32, h: u32) -> Result<()> {
            self.inner.resize_to(e, w, h)
        }
        fn subscribe(&self, e: &ElementData) -> Result<Subscription> {
            self.inner.subscribe(e)
        }
    }

    #[test]
    fn app_lookup_diagnosis_lists_unlisted_apps() {
        let mut provider = FocusModeProvider::new(FocusMode::None);
        provider.unlisted = vec!["UWP frame \"Calculator\" whose app has exited".into()];
        let provider: Arc<dyn Provider> = Arc::new(provider);
        let d = running_apps_diagnosis(&provider);
        assert!(
            d.candidates
                .iter()
                .any(|c| c == "(not listed: UWP frame \"Calculator\" whose app has exited)"),
            "{:?}",
            d.candidates
        );
        // The listed apps are still there ahead of it.
        assert!(
            d.candidates.iter().any(|c| c.contains("TestApp")),
            "{:?}",
            d.candidates
        );
    }

    /// Provider modelling the Windows modal case (issue #304): one process
    /// owning two top-level windows. By default both are tree roots. One
    /// test instead lists both native windows while keeping only the main
    /// window as an app tree root, as Windows UIA can nest a dialog below it.
    /// Only the dialog reports `active`, the window-level foreground flag.
    struct MultiWindowProvider {
        inner: Arc<crate::mock::MockProvider>,
        windows: std::sync::Mutex<Vec<ElementData>>,
        native_dialog_below_tree_root: bool,
    }

    impl MultiWindowProvider {
        fn new() -> Self {
            Self {
                inner: build_provider(),
                windows: std::sync::Mutex::new(vec![
                    Self::window("Main", 100, false),
                    Self::window("Modal", 101, true),
                ]),
                native_dialog_below_tree_root: false,
            }
        }

        fn replace_windows(&self, windows: Vec<ElementData>) {
            *self.windows.lock().unwrap_or_else(|e| e.into_inner()) = windows;
        }

        /// The Application node for the shared process (pid 42).
        fn app(handle: u64) -> ElementData {
            ElementData {
                heading_level: None,
                landmark_type: None,
                web_role: None,
                link_url: None,
                live_region: None,
                role: Role::Application,
                name: Some("SharedApp".to_string()),
                value: None,
                description: None,
                placeholder: None,
                bounds: None,
                actions: vec![],
                states: crate::element::StateSet::default(),
                numeric_value: None,
                min_value: None,
                max_value: None,
                table: None,
                cell: None,
                table_row: None,
                collection: None,
                stable_id: None,
                pid: Some(42),
                raw: Default::default(),
                handle,
            }
        }

        /// A top-level window owned by the shared process (pid 42). `active`
        /// models the platform's window-level foreground flag — only the
        /// window actually in the foreground reports it.
        fn window(name: &str, handle: u64, active: bool) -> ElementData {
            ElementData {
                heading_level: None,
                landmark_type: None,
                web_role: None,
                link_url: None,
                live_region: None,
                role: Role::Window,
                name: Some(name.to_string()),
                value: None,
                description: None,
                placeholder: None,
                bounds: None,
                actions: vec![],
                states: crate::element::StateSet {
                    active,
                    ..crate::element::StateSet::default()
                },
                numeric_value: None,
                min_value: None,
                max_value: None,
                table: None,
                cell: None,
                table_row: None,
                collection: None,
                stable_id: None,
                pid: Some(42),
                raw: Default::default(),
                handle,
            }
        }
    }

    impl Provider for MultiWindowProvider {
        fn list_apps(&self) -> Result<Vec<ElementData>> {
            // One Application node per process; both top-level windows of the
            // shared process are its children (issue #304). The app node is
            // not a window, so enumerating it yields the windows, not the
            // process twice.
            Ok(vec![Self::app(700)])
        }
        fn focused_app(&self) -> Result<ElementData> {
            Ok(Self::app(700))
        }
        fn list_shell_surfaces(
            &self,
        ) -> Result<Vec<(crate::shell::ShellSurfaceKind, ElementData)>> {
            self.inner.list_shell_surfaces()
        }
        fn get_children(&self, e: Option<&ElementData>) -> Result<Vec<ElementData>> {
            match e {
                // The Application node's children are the process's top-level
                // windows — main + modal, in enumeration (z-) order.
                Some(el) if matches!(el.role, Role::Application) && el.pid == Some(42) => {
                    let mut windows = self
                        .windows
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if self.native_dialog_below_tree_root {
                        windows.truncate(1);
                    }
                    Ok(windows)
                }
                _ => self.inner.get_children(e),
            }
        }
        fn app_windows(&self, app: &ElementData) -> Result<Vec<ElementData>> {
            if self.native_dialog_below_tree_root && app.pid == Some(42) {
                return Ok(self
                    .windows
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone());
            }
            self.get_children(Some(app))
        }
        fn get_parent(&self, e: &ElementData) -> Result<Option<ElementData>> {
            if matches!(e.role, Role::Window | Role::Dialog) && e.pid == Some(42) {
                return Ok(Some(Self::app(700)));
            }
            self.inner.get_parent(e)
        }
        fn press(&self, e: &ElementData) -> Result<()> {
            self.inner.press(e)
        }
        fn focus(&self, e: &ElementData) -> Result<()> {
            self.inner.focus(e)
        }
        fn blur(&self, e: &ElementData) -> Result<()> {
            self.inner.blur(e)
        }
        fn toggle(&self, e: &ElementData) -> Result<()> {
            self.inner.toggle(e)
        }
        fn select(&self, e: &ElementData) -> Result<()> {
            self.inner.select(e)
        }
        fn expand(&self, e: &ElementData) -> Result<()> {
            self.inner.expand(e)
        }
        fn collapse(&self, e: &ElementData) -> Result<()> {
            self.inner.collapse(e)
        }
        fn show_menu(&self, e: &ElementData) -> Result<()> {
            self.inner.show_menu(e)
        }
        fn increment(&self, e: &ElementData) -> Result<()> {
            self.inner.increment(e)
        }
        fn decrement(&self, e: &ElementData) -> Result<()> {
            self.inner.decrement(e)
        }
        fn scroll_into_view(&self, e: &ElementData) -> Result<()> {
            self.inner.scroll_into_view(e)
        }
        fn set_value(&self, e: &ElementData, v: &str) -> Result<()> {
            self.inner.set_value(e, v)
        }
        fn set_numeric_value(&self, e: &ElementData, v: f64) -> Result<()> {
            self.inner.set_numeric_value(e, v)
        }
        fn type_text(&self, e: &ElementData, t: &str) -> Result<()> {
            self.inner.type_text(e, t)
        }
        fn set_text_selection(&self, e: &ElementData, s: u32, end: u32) -> Result<()> {
            self.inner.set_text_selection(e, s, end)
        }
        fn perform_action(&self, e: &ElementData, a: &str) -> Result<()> {
            self.inner.perform_action(e, a)
        }
        fn activate(&self, e: &ElementData) -> Result<()> {
            self.inner.activate(e)
        }
        fn minimize(&self, e: &ElementData) -> Result<()> {
            self.inner.minimize(e)
        }
        fn maximize(&self, e: &ElementData) -> Result<()> {
            self.inner.maximize(e)
        }
        fn enter_fullscreen(&self, e: &ElementData) -> Result<()> {
            self.inner.enter_fullscreen(e)
        }
        fn restore(&self, e: &ElementData) -> Result<()> {
            self.inner.restore(e)
        }
        fn close(&self, e: &ElementData) -> Result<()> {
            self.inner.close(e)
        }
        fn move_to(&self, e: &ElementData, x: i32, y: i32) -> Result<()> {
            self.inner.move_to(e, x, y)
        }
        fn resize_to(&self, e: &ElementData, w: u32, h: u32) -> Result<()> {
            self.inner.resize_to(e, w, h)
        }
        fn subscribe(&self, e: &ElementData) -> Result<Subscription> {
            self.inner.subscribe(e)
        }
    }

    /// Provider modelling several Application registrations for one process —
    /// the shape the Linux AT-SPI registry can legitimately produce (two
    /// accessibles sharing a pid, as `desktop-testing.mdx` documents) and what
    /// `tag_focused` must disambiguate with the entry-level `active` flag. Two
    /// Application entries share pid 42; only the modal one reports `active`.
    struct SharedPidAppProvider {
        inner: Arc<crate::mock::MockProvider>,
    }

    impl SharedPidAppProvider {
        fn new() -> Self {
            Self {
                inner: build_provider(),
            }
        }

        /// An Application entry for the shared process (pid 42). `active`
        /// models the window-level foreground flag — only the entry whose
        /// window is actually in the foreground reports it.
        fn app(name: &str, handle: u64, active: bool) -> ElementData {
            ElementData {
                heading_level: None,
                landmark_type: None,
                web_role: None,
                link_url: None,
                live_region: None,
                role: Role::Application,
                name: Some(name.to_string()),
                value: None,
                description: None,
                placeholder: None,
                bounds: None,
                actions: vec![],
                states: crate::element::StateSet {
                    active,
                    ..crate::element::StateSet::default()
                },
                numeric_value: None,
                min_value: None,
                max_value: None,
                table: None,
                cell: None,
                table_row: None,
                collection: None,
                stable_id: None,
                pid: Some(42),
                raw: Default::default(),
                handle,
            }
        }
    }

    impl Provider for SharedPidAppProvider {
        fn splits_app_across_entries(&self) -> bool {
            true
        }
        fn list_apps(&self) -> Result<Vec<ElementData>> {
            Ok(vec![
                Self::app("Main", 200, false),
                Self::app("Modal", 201, true),
            ])
        }
        fn focused_app(&self) -> Result<ElementData> {
            Ok(Self::app("Modal", 201, true))
        }
        fn list_shell_surfaces(
            &self,
        ) -> Result<Vec<(crate::shell::ShellSurfaceKind, ElementData)>> {
            self.inner.list_shell_surfaces()
        }
        fn get_children(&self, e: Option<&ElementData>) -> Result<Vec<ElementData>> {
            self.inner.get_children(e)
        }
        fn get_parent(&self, e: &ElementData) -> Result<Option<ElementData>> {
            self.inner.get_parent(e)
        }
        fn press(&self, e: &ElementData) -> Result<()> {
            self.inner.press(e)
        }
        fn focus(&self, e: &ElementData) -> Result<()> {
            self.inner.focus(e)
        }
        fn blur(&self, e: &ElementData) -> Result<()> {
            self.inner.blur(e)
        }
        fn toggle(&self, e: &ElementData) -> Result<()> {
            self.inner.toggle(e)
        }
        fn select(&self, e: &ElementData) -> Result<()> {
            self.inner.select(e)
        }
        fn expand(&self, e: &ElementData) -> Result<()> {
            self.inner.expand(e)
        }
        fn collapse(&self, e: &ElementData) -> Result<()> {
            self.inner.collapse(e)
        }
        fn show_menu(&self, e: &ElementData) -> Result<()> {
            self.inner.show_menu(e)
        }
        fn increment(&self, e: &ElementData) -> Result<()> {
            self.inner.increment(e)
        }
        fn decrement(&self, e: &ElementData) -> Result<()> {
            self.inner.decrement(e)
        }
        fn scroll_into_view(&self, e: &ElementData) -> Result<()> {
            self.inner.scroll_into_view(e)
        }
        fn set_value(&self, e: &ElementData, v: &str) -> Result<()> {
            self.inner.set_value(e, v)
        }
        fn set_numeric_value(&self, e: &ElementData, v: f64) -> Result<()> {
            self.inner.set_numeric_value(e, v)
        }
        fn type_text(&self, e: &ElementData, t: &str) -> Result<()> {
            self.inner.type_text(e, t)
        }
        fn set_text_selection(&self, e: &ElementData, s: u32, end: u32) -> Result<()> {
            self.inner.set_text_selection(e, s, end)
        }
        fn perform_action(&self, e: &ElementData, a: &str) -> Result<()> {
            self.inner.perform_action(e, a)
        }
        fn activate(&self, e: &ElementData) -> Result<()> {
            self.inner.activate(e)
        }
        fn minimize(&self, e: &ElementData) -> Result<()> {
            self.inner.minimize(e)
        }
        fn maximize(&self, e: &ElementData) -> Result<()> {
            self.inner.maximize(e)
        }
        fn enter_fullscreen(&self, e: &ElementData) -> Result<()> {
            self.inner.enter_fullscreen(e)
        }
        fn restore(&self, e: &ElementData) -> Result<()> {
            self.inner.restore(e)
        }
        fn close(&self, e: &ElementData) -> Result<()> {
            self.inner.close(e)
        }
        fn move_to(&self, e: &ElementData, x: i32, y: i32) -> Result<()> {
            self.inner.move_to(e, x, y)
        }
        fn resize_to(&self, e: &ElementData, w: u32, h: u32) -> Result<()> {
            self.inner.resize_to(e, w, h)
        }
        fn subscribe(&self, e: &ElementData) -> Result<Subscription> {
            self.inner.subscribe(e)
        }
    }

    /// Provider modelling the Linux AT-SPI shape where one process registers
    /// twice and each entry exposes **distinct** windows (a main application
    /// plus a dialog surfaced as its own app node). `App::by_pid` resolves a
    /// single entry, so without the aggregation in [`App::windows_with`] the
    /// sibling entry's window would be silently omitted.
    struct SplitPidAppProvider {
        inner: Arc<crate::mock::MockProvider>,
        /// When true the second entry reports the same window as the first
        /// (same stable id) — the registry can surface one window under both
        /// entries, and the listing must not duplicate it.
        overlap: bool,
        /// Whether the fixture claims `splits_app_across_entries`. The merge
        /// tests build the Linux shape (`true`); the gate test builds a
        /// provider that violates the contract by returning two same-pid
        /// entries while claiming `false`, so `windows_with` must skip the
        /// merge.
        claims_split: bool,
        /// `list_apps` call counter — the gate test asserts `windows_with`
        /// does not re-enumerate when the provider claims a single entry.
        list_apps_calls: std::sync::atomic::AtomicUsize,
    }

    impl SplitPidAppProvider {
        fn new(overlap: bool) -> Self {
            Self {
                inner: build_provider(),
                overlap,
                claims_split: true,
                list_apps_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn new_claiming_single_entry(overlap: bool) -> Self {
            Self {
                inner: build_provider(),
                overlap,
                claims_split: false,
                list_apps_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn app(handle: u64) -> ElementData {
            ElementData {
                heading_level: None,
                landmark_type: None,
                web_role: None,
                link_url: None,
                live_region: None,
                role: Role::Application,
                name: Some("SharedApp".to_string()),
                value: None,
                description: None,
                placeholder: None,
                bounds: None,
                actions: vec![],
                states: crate::element::StateSet::default(),
                numeric_value: None,
                min_value: None,
                max_value: None,
                table: None,
                cell: None,
                table_row: None,
                collection: None,
                stable_id: None,
                pid: Some(42),
                raw: Default::default(),
                handle,
            }
        }

        fn window(name: &str, handle: u64, stable_id: &str) -> ElementData {
            ElementData {
                heading_level: None,
                landmark_type: None,
                web_role: None,
                link_url: None,
                live_region: None,
                role: Role::Window,
                name: Some(name.to_string()),
                value: None,
                description: None,
                placeholder: None,
                bounds: None,
                actions: vec![],
                states: crate::element::StateSet::default(),
                numeric_value: None,
                min_value: None,
                max_value: None,
                table: None,
                cell: None,
                table_row: None,
                collection: None,
                stable_id: Some(stable_id.to_string()),
                pid: Some(42),
                raw: Default::default(),
                handle,
            }
        }
    }

    impl Provider for SplitPidAppProvider {
        fn splits_app_across_entries(&self) -> bool {
            self.claims_split
        }
        fn app_roots(&self, app: &ElementData) -> Result<Vec<ElementData>> {
            if self.claims_split {
                Ok(vec![Self::app(700), Self::app(701)])
            } else {
                Ok(vec![app.clone()])
            }
        }
        fn list_apps(&self) -> Result<Vec<ElementData>> {
            self.list_apps_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![Self::app(700), Self::app(701)])
        }
        fn focused_app(&self) -> Result<ElementData> {
            Ok(Self::app(700))
        }
        fn list_shell_surfaces(
            &self,
        ) -> Result<Vec<(crate::shell::ShellSurfaceKind, ElementData)>> {
            self.inner.list_shell_surfaces()
        }
        fn get_children(&self, e: Option<&ElementData>) -> Result<Vec<ElementData>> {
            match e {
                Some(el) if matches!(el.role, Role::Application) && el.pid == Some(42) => {
                    if el.handle == 701 {
                        let modal = Self::window("Modal", 101, "path/modal");
                        Ok(if self.overlap {
                            vec![Self::window("Main", 100, "path/main")]
                        } else {
                            vec![modal]
                        })
                    } else {
                        Ok(vec![Self::window("Main", 100, "path/main")])
                    }
                }
                _ => self.inner.get_children(e),
            }
        }
        fn get_parent(&self, e: &ElementData) -> Result<Option<ElementData>> {
            if matches!(e.role, Role::Window | Role::Dialog) && e.pid == Some(42) {
                if e.stable_id.as_deref() == Some("path/main") {
                    return Ok(Some(Self::app(700)));
                }
                return Ok(Some(Self::app(701)));
            }
            self.inner.get_parent(e)
        }
        fn press(&self, e: &ElementData) -> Result<()> {
            self.inner.press(e)
        }
        fn focus(&self, e: &ElementData) -> Result<()> {
            self.inner.focus(e)
        }
        fn blur(&self, e: &ElementData) -> Result<()> {
            self.inner.blur(e)
        }
        fn toggle(&self, e: &ElementData) -> Result<()> {
            self.inner.toggle(e)
        }
        fn select(&self, e: &ElementData) -> Result<()> {
            self.inner.select(e)
        }
        fn expand(&self, e: &ElementData) -> Result<()> {
            self.inner.expand(e)
        }
        fn collapse(&self, e: &ElementData) -> Result<()> {
            self.inner.collapse(e)
        }
        fn show_menu(&self, e: &ElementData) -> Result<()> {
            self.inner.show_menu(e)
        }
        fn increment(&self, e: &ElementData) -> Result<()> {
            self.inner.increment(e)
        }
        fn decrement(&self, e: &ElementData) -> Result<()> {
            self.inner.decrement(e)
        }
        fn scroll_into_view(&self, e: &ElementData) -> Result<()> {
            self.inner.scroll_into_view(e)
        }
        fn set_value(&self, e: &ElementData, v: &str) -> Result<()> {
            self.inner.set_value(e, v)
        }
        fn set_numeric_value(&self, e: &ElementData, v: f64) -> Result<()> {
            self.inner.set_numeric_value(e, v)
        }
        fn type_text(&self, e: &ElementData, t: &str) -> Result<()> {
            self.inner.type_text(e, t)
        }
        fn set_text_selection(&self, e: &ElementData, s: u32, end: u32) -> Result<()> {
            self.inner.set_text_selection(e, s, end)
        }
        fn perform_action(&self, e: &ElementData, a: &str) -> Result<()> {
            self.inner.perform_action(e, a)
        }
        fn activate(&self, e: &ElementData) -> Result<()> {
            self.inner.activate(e)
        }
        fn minimize(&self, e: &ElementData) -> Result<()> {
            self.inner.minimize(e)
        }
        fn maximize(&self, e: &ElementData) -> Result<()> {
            self.inner.maximize(e)
        }
        fn enter_fullscreen(&self, e: &ElementData) -> Result<()> {
            self.inner.enter_fullscreen(e)
        }
        fn restore(&self, e: &ElementData) -> Result<()> {
            self.inner.restore(e)
        }
        fn close(&self, e: &ElementData) -> Result<()> {
            self.inner.close(e)
        }
        fn move_to(&self, e: &ElementData, x: i32, y: i32) -> Result<()> {
            self.inner.move_to(e, x, y)
        }
        fn resize_to(&self, e: &ElementData, w: u32, h: u32) -> Result<()> {
            self.inner.resize_to(e, w, h)
        }
        fn subscribe(&self, e: &ElementData) -> Result<Subscription> {
            self.inner.subscribe(e)
        }
    }

    #[test]
    fn windows_with_merges_windows_of_same_pid_application_entries() {
        // `App::by_pid` resolves the first same-pid entry only; the Linux
        // registry can register a second entry (the dialog's own app node),
        // and `windows_with` must merge its windows — the D2 gap the review
        // flagged: `by_pid(pid).windows()` used to silently omit them.
        let provider: Arc<dyn Provider> = Arc::new(SplitPidAppProvider::new(false));
        let app = App::by_pid_with(Arc::clone(&provider), 42, Duration::ZERO)
            .expect("pid 42 must resolve in the split fixture");
        let windows =
            App::windows_with(Arc::clone(&provider), &app.data).expect("windows_with must succeed");
        let names: Vec<&str> = windows
            .iter()
            .map(|w| w.data().name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            vec!["Main", "Modal"],
            "both entries' windows must list"
        );
        assert_eq!(
            app.locator("window")
                .count()
                .expect("locator must search every process registration"),
            2
        );
        assert_eq!(
            app.tree(Some(1))
                .expect("tree must include every process registration")
                .children
                .len(),
            2
        );
        assert!(app.dump(Some(1)).unwrap().contains("Modal"));
        assert_eq!(app.locator("window:nth(1)").count().unwrap(), 1);
        assert_eq!(
            app.locator("window:nth(2)")
                .element()
                .unwrap()
                .name
                .as_deref(),
            Some("Modal")
        );
    }

    #[test]
    fn windows_with_deduplicates_a_window_reported_by_two_entries() {
        // The registry can surface one window under both Application entries
        // (same stable id); the merged listing must not duplicate it.
        let provider: Arc<dyn Provider> = Arc::new(SplitPidAppProvider::new(true));
        let app = App::by_pid_with(Arc::clone(&provider), 42, Duration::ZERO)
            .expect("pid 42 must resolve in the split fixture");
        let windows =
            App::windows_with(Arc::clone(&provider), &app.data).expect("windows_with must succeed");
        let names: Vec<&str> = windows
            .iter()
            .map(|w| w.data().name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            vec!["Main"],
            "a window shared by entries must list once"
        );
        assert_eq!(app.tree(Some(1)).unwrap().children.len(), 1);
    }

    #[test]
    fn windows_with_skips_the_pid_merge_for_single_entry_providers() {
        // macOS and Windows guarantee one Application entry per pid, so the
        // same-pid merge must not run there: `windows_with` trusts the
        // provider's `splits_app_across_entries` claim. This fixture
        // deliberately violates the contract — `list_apps` returns two
        // same-pid entries while the provider claims `false` — and the test
        // pins the trust: the sibling entry's window must NOT be merged, and
        // `list_apps` must not be re-enumerated at all. That re-enumeration is
        // also the macOS duplicate-window bug: a rebuilt entry carries fresh
        // handles, so an unclaimed merge duplicates windows without an
        // AXIdentifier instead of deduplicating them.
        let provider = Arc::new(SplitPidAppProvider::new_claiming_single_entry(false));
        let any: Arc<dyn Provider> = provider.clone();
        let app = App::by_pid_with(Arc::clone(&any), 42, Duration::ZERO)
            .expect("pid 42 must resolve in the split fixture");
        let calls_after_by_pid = provider
            .list_apps_calls
            .load(std::sync::atomic::Ordering::SeqCst);
        let windows =
            App::windows_with(Arc::clone(&any), &app.data).expect("windows_with must succeed");
        let names: Vec<&str> = windows
            .iter()
            .map(|w| w.data().name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            vec!["Main"],
            "a provider claiming one entry per pid must not merge a sibling entry's window"
        );
        assert_eq!(
            provider
                .list_apps_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            calls_after_by_pid,
            "windows_with must not re-enumerate list_apps on a one-entry-per-pid provider"
        );
    }

    #[test]
    fn legacy_tree_prunes_only_ancestor_edges() {
        let provider = build_provider();
        provider.link_child("Content", "Back");
        provider.link_child("Back", "Back");
        let app = App::by_name_with(provider, "TestApp", Duration::ZERO).expect("app");
        let dump = app.dump(None).expect("shared child on both paths");
        assert_eq!(dump.matches("\"Back\"").count(), 2, "{dump}");
        let root = app.as_element();
        assert_eq!(root.dump(Some(usize::MAX)).expect("large limit"), dump);
        let shallow = root.tree(Some(1)).expect("direct children");
        assert!(!shallow.children.is_empty());
        assert!(shallow.children.iter().all(|n| n.children.is_empty()));
        assert!(root.tree(Some(0)).expect("root").children.is_empty());
    }

    #[test]
    fn app_tree_returns_application_root() {
        let node = mock_app().tree(None).expect("tree must succeed");
        assert_eq!(node.role, "application");
        assert_eq!(node.name.as_deref(), Some("TestApp"));
        assert!(
            !node.children.is_empty(),
            "TestApp must have at least one window child"
        );
    }

    #[test]
    fn app_tree_max_depth_zero_has_no_children() {
        let node = mock_app().tree(Some(0)).expect("tree must succeed");
        assert_eq!(node.role, "application");
        assert!(node.children.is_empty());
    }

    #[test]
    fn app_tree_max_depth_one_stops_at_direct_children() {
        let node = mock_app().tree(Some(1)).expect("tree must succeed");
        assert!(!node.children.is_empty());
        for child in &node.children {
            assert!(
                child.children.is_empty(),
                "max_depth=1 must stop after direct children"
            );
        }
    }

    #[test]
    fn app_dump_contains_application_root() {
        let s = mock_app().dump(None).expect("dump must succeed");
        assert!(
            s.contains(r#"application "TestApp""#),
            "dump output should include the application root: {s}"
        );
    }

    #[test]
    fn app_dump_max_depth_zero_is_one_line() {
        let s = mock_app().dump(Some(0)).expect("dump must succeed");
        let non_empty: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(non_empty.len(), 1, "max_depth=0 should be a single line");
        assert!(non_empty[0].contains("application"));
    }

    #[test]
    fn app_as_element_is_root() {
        let app = mock_app();
        let el = app.as_element();
        assert_eq!(el.data().role, Role::Application);
        assert_eq!(el.data().name.as_deref(), Some("TestApp"));
    }

    #[test]
    fn by_name_with_rejects_double_quote_in_name() {
        // The selector grammar has no escape sequence for quotes inside
        // attribute values, so a name containing `"` cannot be represented
        // in the `application[name="..."]` diagnostic selector. The lookup
        // must fail clearly up front instead of emitting a malformed
        // selector (tenet 1: no silent fallback to a broken string).
        let provider: Arc<dyn Provider> = build_provider();
        let err = App::by_name_with(provider, r#"My "Quoted" App"#, Duration::ZERO)
            .expect_err("names containing '\"' must be rejected");
        match err {
            Error::InvalidSelector { selector, message } => {
                assert_eq!(selector, r#"My "Quoted" App"#);
                assert!(
                    message.contains("double quote"),
                    "message must explain the quote limitation: {message}"
                );
                assert!(
                    message.contains("find_with"),
                    "message must point at the predicate-based alternative: {message}"
                );
            }
            other => panic!("expected InvalidSelector, got: {other:?}"),
        }
    }

    #[test]
    fn find_with_matches_by_predicate() {
        let provider: Arc<dyn Provider> = build_provider();
        let app = App::find_with(provider, Duration::ZERO, |d| {
            d.name.as_deref() == Some("TestApp")
        })
        .expect("predicate must match TestApp in mock tree");
        assert_eq!(app.name, "TestApp");
    }

    #[test]
    fn find_with_no_match_returns_selector_not_matched() {
        let provider: Arc<dyn Provider> = build_provider();
        let err = App::find_with(provider, Duration::ZERO, |_| false)
            .expect_err("a never-true predicate must not match any app");
        assert!(matches!(err, Error::SelectorNotMatched { .. }));
    }

    #[test]
    fn missed_name_lookup_diagnoses_its_final_read_without_reenumerating() {
        let provider = Arc::new(SplitPidAppProvider::new(false));
        for expected_calls in 1..=2 {
            let any: Arc<dyn Provider> = provider.clone();
            let err = App::by_name_with(any, "Missing", Duration::ZERO)
                .expect_err("the absent application must not match");
            assert!(err
                .diagnosis()
                .expect("the miss needs candidates")
                .candidates
                .iter()
                .any(|candidate| candidate.contains("SharedApp")));
            assert_eq!(
                provider
                    .list_apps_calls
                    .load(std::sync::atomic::Ordering::SeqCst),
                expected_calls,
                "each lookup reads fresh once; its diagnostic reuses that observation"
            );
        }
    }

    #[test]
    fn try_find_with_propagates_predicate_error_and_fails_fast() {
        let provider: Arc<dyn Provider> = build_provider();
        // A generous timeout: if the predicate error were treated as "no
        // match" the call would block for 30s. Returning immediately proves
        // the error short-circuits the poll loop.
        let start = Instant::now();
        let err = App::try_find_with(provider, Duration::from_secs(30), |_| {
            Err(Error::platform(7, "boom"))
        })
        .expect_err("a predicate error must propagate, not retry");
        assert!(matches!(err, Error::Platform { code: 7, .. }));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "predicate error must fail fast, not wait out the timeout"
        );
    }

    #[test]
    fn list_with_tags_foreground_app_as_foreground() {
        // MockProvider::focused_app reports the application root (pid 1234) as
        // foreground. It's the lone pid-matching entry (the macOS/Linux shape),
        // so even though the app root itself carries active=false it is tagged
        // via the n_matches == 1 rule and comes back `is_foreground()`.
        let provider: Arc<dyn Provider> = build_provider();
        let apps = App::list_with(provider).expect("list must succeed");
        assert_eq!(apps.len(), 1);
        assert!(
            !apps[0].data.states.active,
            "the app root itself is not an active window"
        );
        assert!(
            apps[0].is_foreground(),
            "the sole pid-matching entry must be tagged foreground by list_with"
        );
    }

    #[test]
    fn find_with_predicate_sees_focused_flag() {
        // The predicate runs against the tagged ElementData, so selecting on
        // `focused` must match the foreground app.
        let provider: Arc<dyn Provider> = build_provider();
        let app = App::find_with(provider, Duration::ZERO, |d| d.states.focused)
            .expect("the foreground app must be findable via the focused flag");
        assert_eq!(app.name, "TestApp");
        assert!(app.is_foreground());
    }

    #[test]
    fn list_with_leaves_apps_untagged_when_nothing_focused() {
        // A provider whose `focused_app` reports "nothing focused"
        // (SelectorNotMatched) must not fail enumeration — every app stays
        // unfocused rather than the error propagating.
        let provider: Arc<dyn Provider> = Arc::new(FocusModeProvider::new(FocusMode::None));
        let apps = App::list_with(provider).expect("list must succeed with no focused app");
        assert_eq!(apps.len(), 1);
        assert!(
            !apps[0].is_foreground(),
            "no app should be foreground when focused_app reports none"
        );
    }

    #[test]
    fn list_with_propagates_real_focus_errors() {
        // A genuine focus-resolution failure (not "nothing focused") must
        // surface, not be silently swallowed (tenet 1).
        let provider: Arc<dyn Provider> = Arc::new(FocusModeProvider::new(FocusMode::Error));
        let err = App::list_with(provider).expect_err("a real focus error must propagate");
        assert!(matches!(err, Error::Platform { code: 99, .. }));
    }

    #[test]
    fn try_find_with_ok_false_keeps_polling_then_times_out() {
        let provider: Arc<dyn Provider> = build_provider();
        // `Ok(false)` is "not yet" — with a zero timeout that's one attempt
        // and then a normal not-found result (no error propagation).
        let err = App::try_find_with(provider, Duration::ZERO, |_| Ok(false))
            .expect_err("an always-Ok(false) predicate must not match");
        assert!(matches!(err, Error::SelectorNotMatched { .. }));
    }

    #[test]
    fn windows_with_lists_both_windows_of_shared_pid() {
        // The unified shape: ONE Application node per process whose children
        // are the process's top-level windows (issue #304: main + modal, in
        // enumeration order). Both windows must survive the enumeration, and
        // the per-app `windows()` convenience must agree with the explicit
        // `windows_with` call.
        let provider: Arc<dyn Provider> = Arc::new(MultiWindowProvider::new());
        let app = App::by_pid_with(Arc::clone(&provider), 42, Duration::ZERO)
            .expect("pid 42 must resolve in the multi-window fixture");
        let windows =
            App::windows_with(Arc::clone(&provider), &app.data).expect("windows_with must succeed");
        let names: Vec<&str> = windows
            .iter()
            .map(|w| w.data().name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names, vec!["Main", "Modal"], "both windows must list");
        let via_app = app.windows().expect("App::windows must succeed");
        let names2: Vec<&str> = via_app
            .iter()
            .map(|w| w.data().name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names2, vec!["Main", "Modal"]);
    }

    #[test]
    fn windows_keep_distinct_windows_with_duplicate_titles() {
        // Window titles are presentation, never identity. Two sibling or
        // modal windows may legitimately have the same title, and discovery
        // must preserve both so a caller can disambiguate with :nth or other
        // attributes instead of silently losing one.
        let provider = Arc::new(MultiWindowProvider::new());
        provider.replace_windows(vec![
            MultiWindowProvider::window("Untitled", 100, false),
            MultiWindowProvider::window("Untitled", 101, true),
        ]);
        let any: Arc<dyn Provider> = provider;
        let app = App::by_pid_with(any, 42, Duration::ZERO)
            .expect("the duplicate-title app must resolve");

        let windows = app
            .windows()
            .expect("duplicate-title windows must enumerate");
        assert_eq!(windows.len(), 2, "titles must not be used as a dedup key");
        assert_ne!(windows[0].data().handle, windows[1].data().handle);
        assert_eq!(
            app.locator(r#"window[name="Untitled"]"#)
                .count()
                .expect("both titled windows must be selectable"),
            2
        );
    }

    #[test]
    fn locator_re_resolves_when_the_matching_window_changes() {
        // A Locator is a live query, not a saved Element handle. Model the
        // common window-churn case: the first matching window disappears (or
        // changes title) and a sibling becomes the match between operations.
        let provider = Arc::new(MultiWindowProvider::new());
        provider.replace_windows(vec![
            MultiWindowProvider::window("Target", 100, true),
            MultiWindowProvider::window("Other", 101, false),
        ]);
        let any: Arc<dyn Provider> = provider.clone();
        let app = App::by_pid_with(any, 42, Duration::ZERO)
            .expect("the changing-window app must resolve");
        let locator = app
            .locator(r#"window[name="Target"]"#)
            .with_timeout(Duration::ZERO);
        let first = locator.element().expect("the first target must resolve");
        assert_eq!(first.data().handle, 100);

        provider.replace_windows(vec![
            MultiWindowProvider::window("Other", 100, false),
            MultiWindowProvider::window("Target", 101, true),
        ]);
        let second = locator
            .element()
            .expect("the locator must resolve the replacement target");
        assert_eq!(second.data().handle, 101);
        assert_ne!(first.data().handle, second.data().handle);
    }

    #[test]
    fn windows_keep_provider_reported_invisible_windows_discoverable() {
        // Once a platform provider reports a live top-level window, core
        // discovery filters only by role. It must not apply a second
        // visibility filter: minimized windows commonly report visible=false,
        // while closed windows are removed by the provider (and are covered
        // by closed_window_leaves_windows_enumeration).
        let provider = Arc::new(MultiWindowProvider::new());
        let mut hidden = MultiWindowProvider::window("Provider-reported", 100, false);
        hidden.states.visible = false;
        hidden.states.hidden_reason = Some(crate::HiddenReason::NotShowing);
        hidden.states.minimized = Some(false);
        let mut minimized = MultiWindowProvider::window("Minimized", 101, false);
        minimized.states.visible = false;
        minimized.states.hidden_reason = Some(crate::HiddenReason::WindowMinimized);
        minimized.states.minimized = Some(true);
        provider.replace_windows(vec![hidden, minimized]);
        let any: Arc<dyn Provider> = provider;
        let app = App::by_pid_with(any, 42, Duration::ZERO)
            .expect("the invisible-window app must resolve");

        let windows = app.windows().expect("reported windows must enumerate");
        assert_eq!(windows.len(), 2);
        assert!(windows.iter().all(|w| !w.states.visible));
        assert_eq!(windows[0].states.minimized, Some(false));
        assert_eq!(windows[1].states.minimized, Some(true));
    }

    #[test]
    fn windows_rejects_non_application_elements() {
        // "Windows of an app" is defined only for Application elements — the
        // app-node-unified contract every platform reports. Asking a window
        // for its windows can no longer mean anything, so it must fail with
        // the role named in the error (tenet 6), not silently answer
        // "no windows".
        let app = mock_app();
        let window = app
            .windows()
            .expect("windows must succeed")
            .pop()
            .expect("the mock app owns a window");
        let err = App::windows_with(Arc::clone(app.provider()), window.data())
            .expect_err("windows_with on a window must fail");
        assert!(
            matches!(
                &err,
                Error::ActionNotSupported { action, role: Role::Window } if action == "windows"
            ),
            "expected ActionNotSupported naming the window role, got {err:?}"
        );
    }

    #[test]
    fn windows_on_mock_returns_main_window_child() {
        // The macOS/Linux shape: the app element's `role=Window` children.
        let app = mock_app();
        let windows = app.windows().expect("windows must succeed");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].data().name.as_deref(), Some("Main Window"));
    }

    #[test]
    fn windows_can_list_native_dialog_without_adding_an_app_tree_root() {
        let mut provider = MultiWindowProvider::new();
        provider.native_dialog_below_tree_root = true;
        let provider: Arc<dyn Provider> = Arc::new(provider);
        let app = App::by_pid_with(provider, 42, Duration::ZERO).unwrap();

        let names: Vec<_> = app
            .windows()
            .unwrap()
            .into_iter()
            .map(|w| w.name.clone())
            .collect();
        assert_eq!(names, [Some("Main".into()), Some("Modal".into())]);
        assert_eq!(app.tree(Some(1)).unwrap().children.len(), 1);
    }

    #[test]
    fn closed_window_leaves_windows_enumeration() {
        // Real providers drop a closed window from the tree; the mock must
        // model that too, or a close regression would pass against the mock
        // and fail on real platforms. A minimized window (also visible=false)
        // must by contrast STAY listed — `closed`, not `visible`, is the
        // removal signal.
        let app = mock_app();
        let windows = app.windows().expect("windows must succeed");
        assert_eq!(
            windows.len(),
            1,
            "mock app must expose exactly its main window before any mutation"
        );
        windows[0].minimize().expect("minimize must succeed");
        assert_eq!(
            app.windows().expect("windows must succeed").len(),
            1,
            "a minimized window is visible=false but must stay listed"
        );
        let windows = app.windows().expect("windows must succeed");
        windows[0].close().expect("close must succeed");
        assert_eq!(
            app.windows().expect("windows must succeed").len(),
            0,
            "a closed window must drop out of the enumeration"
        );
    }

    #[test]
    fn closed_window_stale_handle_is_dead() {
        // The `closed` flag must make a window vanish not only from
        // `App::windows()` but from every access through a stale handle:
        // `get_children` and `get_parent` both treat it as gone, exactly as
        // real providers do after destroying the element. A mock that
        // resolved a closed window's subtree would pass tests that fail on
        // real platforms.
        let app = mock_app();
        let windows = app.windows().expect("windows must succeed");
        let window = windows[0].clone();
        // A descendant captured before close — real providers destroy the
        // whole subtree with the window, so this handle must die too.
        let button = app
            .locator("button")
            .elements()
            .expect("buttons must resolve before the window closes")
            .pop()
            .expect("the mock app owns a button");
        window.close().expect("close must succeed");

        assert!(
            window
                .children()
                .expect("children of a closed window must resolve")
                .is_empty(),
            "a closed window must not resolve children through a stale handle"
        );
        assert!(
            window
                .parent()
                .expect("parent of a closed window must resolve")
                .is_none(),
            "a closed window must not resolve a parent through a stale handle"
        );
        assert!(
            button
                .parent()
                .expect("parent of a stale descendant must resolve")
                .is_none(),
            "a closed window's descendant must not resolve a parent"
        );
        assert!(
            matches!(
                button.press(),
                Err(Error::ElementStale {
                    reason: crate::error::StaleReason::Removed,
                    ..
                })
            ),
            "a closed window's descendant must fail stale, not act"
        );
        // `windows_with` on a window is a role error after the app-node
        // unification (a window is not an Application, and the self-inclusion
        // question it used to answer is gone); a closed window's liveness is
        // asserted through the app instead — `closed_window_leaves_windows_enumeration`
        // covers the empty listing, this asserts the role gate itself.
        assert!(
            matches!(
                App::windows_with(Arc::clone(app.provider()), window.data()),
                Err(Error::ActionNotSupported { action, role: Role::Window }) if action == "windows"
            ),
            "windows_with on a window must be ActionNotSupported, not a listing"
        );
        // The verbs are the same rule with a handle: act on a closed window
        // and the mock must fail, not silently mutate a dead node and report
        // success (which would let stale-handle regressions pass against the
        // mock, tenet 1).
        for action in [
            "activate",
            "minimize",
            "maximize",
            "enter_fullscreen",
            "restore",
            "close",
            "move_to",
            "resize_to",
        ] {
            let err = match action {
                "activate" => window
                    .activate()
                    .expect_err("activate on a closed window must fail"),
                "minimize" => window
                    .minimize()
                    .expect_err("minimize on a closed window must fail"),
                "maximize" => window
                    .maximize()
                    .expect_err("maximize on a closed window must fail"),
                "enter_fullscreen" => window
                    .enter_fullscreen()
                    .expect_err("enter_fullscreen on a closed window must fail"),
                "restore" => window
                    .restore()
                    .expect_err("restore on a closed window must fail"),
                "close" => window
                    .close()
                    .expect_err("close on a closed window must fail"),
                "move_to" => window
                    .move_to(0, 0)
                    .expect_err("move_to on a closed window must fail"),
                "resize_to" => window
                    .resize_to(100, 100)
                    .expect_err("resize_to on a closed window must fail"),
                _ => unreachable!(),
            };
            assert!(
                matches!(
                    err,
                    Error::ElementStale {
                        reason: crate::error::StaleReason::Removed,
                        ..
                    }
                ),
                "{action} on a closed window must fail stale (removed), got {err:?}"
            );
        }
    }

    #[test]
    fn perform_action_window_verbs_match_the_typed_verbs() {
        // `perform_action` is the generic escape hatch; the window names are
        // well-known, so the mock must route them to the typed methods
        // exactly like the real providers (see WindowsProvider: uia.rs). A
        // mock that only recorded the string would let a test that fails on
        // every platform pass against it — and the payload verbs take no data
        // on this path, so they are rejected surfaceably (tenet 1).
        let app = mock_app();
        let windows = app.windows().expect("windows must succeed");
        let window = windows[0].clone();
        window
            .perform_action("minimize")
            .expect("perform_action(minimize) must succeed");
        let re_listed = app.windows().expect("windows must succeed");
        assert_eq!(
            re_listed[0].states.minimized,
            Some(true),
            "perform_action(\"minimize\") must really minimize the window"
        );
        assert!(
            matches!(
                window.perform_action("move_to"),
                Err(Error::InvalidActionData { .. })
            ),
            "perform_action(\"move_to\") must be rejected without coordinates"
        );
        assert!(
            matches!(
                window.perform_action("resize_to"),
                Err(Error::InvalidActionData { .. })
            ),
            "perform_action(\"resize_to\") must be rejected without dimensions"
        );
    }

    #[test]
    fn list_with_collapses_shared_pid_registrations_into_one_process() {
        // Regression for issue #304: a process owning several top-level
        // windows (main window + modal dialog) must surface as one entry per
        // registration sharing the pid in `App::list_with` — the old pid
        // dedup silently dropped one. Both Application entries share pid 42,
        // which `focused_app` reports as foreground, but tagging is
        // window-precise: only the *active* entry (the modal) comes back
        // `is_foreground()`, not every entry of the process.
        let provider: Arc<dyn Provider> = Arc::new(SharedPidAppProvider::new());
        let apps = App::list_with(provider).expect("list must succeed");
        assert_eq!(apps.len(), 1, "App is process-scoped");
        assert_eq!(apps[0].pid, Some(42));
        assert!(apps[0].is_foreground());
    }

    #[test]
    fn list_with_tags_none_when_shared_pid_has_no_active_window() {
        // Several Application entries share the foreground pid but none
        // reports `active` (the actual foreground window wasn't enumerable).
        // Window-precise tagging must then tag *none* of them — honest, not a
        // fallback to "tag them all" (tenet 1).
        struct NoActiveMultiWindow {
            inner: Arc<crate::mock::MockProvider>,
        }
        impl Provider for NoActiveMultiWindow {
            fn list_apps(&self) -> Result<Vec<ElementData>> {
                Ok(vec![
                    SharedPidAppProvider::app("Main", 200, false),
                    SharedPidAppProvider::app("Modal", 201, false),
                ])
            }
            fn focused_app(&self) -> Result<ElementData> {
                // Reports pid 42 as foreground, but no enumerated entry is
                // active.
                Ok(SharedPidAppProvider::app("Ghost", 202, false))
            }
            fn list_shell_surfaces(
                &self,
            ) -> Result<Vec<(crate::shell::ShellSurfaceKind, ElementData)>> {
                self.inner.list_shell_surfaces()
            }
            fn get_children(&self, e: Option<&ElementData>) -> Result<Vec<ElementData>> {
                self.inner.get_children(e)
            }
            fn get_parent(&self, e: &ElementData) -> Result<Option<ElementData>> {
                self.inner.get_parent(e)
            }
            fn press(&self, e: &ElementData) -> Result<()> {
                self.inner.press(e)
            }
            fn focus(&self, e: &ElementData) -> Result<()> {
                self.inner.focus(e)
            }
            fn blur(&self, e: &ElementData) -> Result<()> {
                self.inner.blur(e)
            }
            fn toggle(&self, e: &ElementData) -> Result<()> {
                self.inner.toggle(e)
            }
            fn select(&self, e: &ElementData) -> Result<()> {
                self.inner.select(e)
            }
            fn expand(&self, e: &ElementData) -> Result<()> {
                self.inner.expand(e)
            }
            fn collapse(&self, e: &ElementData) -> Result<()> {
                self.inner.collapse(e)
            }
            fn show_menu(&self, e: &ElementData) -> Result<()> {
                self.inner.show_menu(e)
            }
            fn increment(&self, e: &ElementData) -> Result<()> {
                self.inner.increment(e)
            }
            fn decrement(&self, e: &ElementData) -> Result<()> {
                self.inner.decrement(e)
            }
            fn scroll_into_view(&self, e: &ElementData) -> Result<()> {
                self.inner.scroll_into_view(e)
            }
            fn set_value(&self, e: &ElementData, v: &str) -> Result<()> {
                self.inner.set_value(e, v)
            }
            fn set_numeric_value(&self, e: &ElementData, v: f64) -> Result<()> {
                self.inner.set_numeric_value(e, v)
            }
            fn type_text(&self, e: &ElementData, t: &str) -> Result<()> {
                self.inner.type_text(e, t)
            }
            fn set_text_selection(&self, e: &ElementData, s: u32, end: u32) -> Result<()> {
                self.inner.set_text_selection(e, s, end)
            }
            fn perform_action(&self, e: &ElementData, a: &str) -> Result<()> {
                self.inner.perform_action(e, a)
            }
            fn activate(&self, e: &ElementData) -> Result<()> {
                self.inner.activate(e)
            }
            fn minimize(&self, e: &ElementData) -> Result<()> {
                self.inner.minimize(e)
            }
            fn maximize(&self, e: &ElementData) -> Result<()> {
                self.inner.maximize(e)
            }
            fn enter_fullscreen(&self, e: &ElementData) -> Result<()> {
                self.inner.enter_fullscreen(e)
            }
            fn restore(&self, e: &ElementData) -> Result<()> {
                self.inner.restore(e)
            }
            fn close(&self, e: &ElementData) -> Result<()> {
                self.inner.close(e)
            }
            fn move_to(&self, e: &ElementData, x: i32, y: i32) -> Result<()> {
                self.inner.move_to(e, x, y)
            }
            fn resize_to(&self, e: &ElementData, w: u32, h: u32) -> Result<()> {
                self.inner.resize_to(e, w, h)
            }
            fn subscribe(&self, e: &ElementData) -> Result<Subscription> {
                self.inner.subscribe(e)
            }
        }

        let provider: Arc<dyn Provider> = Arc::new(NoActiveMultiWindow {
            inner: build_provider(),
        });
        let apps = App::list_with(provider).expect("list must succeed");
        assert_eq!(apps.len(), 1);
        assert!(
            apps[0].is_foreground(),
            "foreground identity comes from focused_app"
        );
    }

    #[test]
    fn foreground_with_resolves_and_tags_the_foreground_app() {
        // The mock reports its application root (pid 1234) as the foreground
        // app; `foreground_with` must return it and mark it `focused()`.
        let provider: Arc<dyn Provider> = build_provider();
        let app = App::foreground_with(provider, Duration::ZERO)
            .expect("the mock's foreground app must resolve");
        assert_eq!(app.name, "TestApp");
        assert!(
            app.is_foreground(),
            "the app returned by foreground_with must always be is_foreground()"
        );
    }

    #[test]
    #[allow(deprecated)]
    fn focused_is_deprecated_alias_for_is_foreground() {
        // `focused()` is retained only as a deprecated alias; it must return
        // exactly what `is_foreground()` returns.
        let provider: Arc<dyn Provider> = build_provider();
        let apps = App::list_with(provider).expect("list must succeed");
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].focused(), apps[0].is_foreground());
        assert!(apps[0].focused());
    }

    #[test]
    fn foreground_with_returns_selector_not_matched_when_nothing_focused() {
        // "Nothing holds focus" is the retryable not-found signal; with a zero
        // timeout that's one attempt and a plain SelectorNotMatched.
        let provider: Arc<dyn Provider> = Arc::new(FocusModeProvider::new(FocusMode::None));
        let err = App::foreground_with(provider, Duration::ZERO)
            .expect_err("nothing focused must surface as not-matched");
        assert!(matches!(err, Error::SelectorNotMatched { .. }));
    }

    #[test]
    fn foreground_with_propagates_real_focus_errors_and_fails_fast() {
        // A genuine foreground-query failure (not "nothing focused") must
        // short-circuit the poll immediately rather than being retried until
        // the timeout (mirrors `try_find_with_propagates_predicate_error_...`).
        let provider: Arc<dyn Provider> = Arc::new(FocusModeProvider::new(FocusMode::Error));
        let start = Instant::now();
        let err = App::foreground_with(provider, Duration::from_secs(30))
            .expect_err("a real focus error must propagate");
        assert!(matches!(err, Error::Platform { code: 99, .. }));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "a real focus error must fail fast, not wait out the timeout"
        );
    }

    /// A one-window app whose window holds one web area, for
    /// `enable_web_accessibility`. `accept` is what the provider's request
    /// returns; the web area gains a button once a request was accepted and
    /// `fills` is set, the way Electron fills its tree after the switch.
    struct WebProvider {
        accept: Result<()>,
        fills: bool,
        requests: std::sync::Mutex<usize>,
        /// How many reads of the web area's children fail as stale before
        /// they answer, the way a page does while it rebuilds.
        stale_reads: std::sync::Mutex<usize>,
        /// A non-stale error to return from reading the web area's children.
        children_error: Option<Error>,
    }

    impl WebProvider {
        fn new(accept: Result<()>, fills: bool) -> Self {
            Self {
                accept,
                fills,
                requests: std::sync::Mutex::new(0),
                stale_reads: std::sync::Mutex::new(0),
                children_error: None,
            }
        }

        fn stale_for(self, reads: usize) -> Self {
            *self.stale_reads.lock().unwrap_or_else(|e| e.into_inner()) = reads;
            self
        }

        fn failing_children(mut self, error: Error) -> Self {
            self.children_error = Some(error);
            self
        }

        fn node(role: Role, handle: u64, name: &str) -> ElementData {
            let mut data = ElementData::for_role(role);
            data.handle = handle;
            data.pid = Some(77);
            data.name = Some(name.to_string());
            data
        }

        fn requests(&self) -> usize {
            *self.requests.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    fn unsupported() -> Error {
        Error::Unsupported {
            feature: "not part of this test provider".to_string(),
        }
    }

    impl Provider for WebProvider {
        fn get_children(&self, e: Option<&ElementData>) -> Result<Vec<ElementData>> {
            if e.map(|e| e.handle) == Some(3) {
                if let Some(error) = &self.children_error {
                    return Err(error.clone());
                }
                let mut stale = self.stale_reads.lock().unwrap_or_else(|e| e.into_inner());
                if *stale > 0 {
                    *stale -= 1;
                    return Err(Error::stale(
                        crate::error::StaleReason::Removed,
                        "web_area".to_string(),
                    ));
                }
            }
            Ok(match e.map(|e| e.handle) {
                None => vec![Self::node(Role::Application, 1, "Web")],
                Some(1) => vec![Self::node(Role::Window, 2, "Main")],
                Some(2) => vec![Self::node(Role::WebArea, 3, "Page")],
                Some(3) if self.fills && self.requests() > 0 => {
                    vec![Self::node(Role::Button, 4, "OK")]
                }
                Some(_) => Vec::new(),
            })
        }
        fn get_parent(&self, _: &ElementData) -> Result<Option<ElementData>> {
            Err(unsupported())
        }
        fn list_apps(&self) -> Result<Vec<ElementData>> {
            self.get_children(None)
        }
        fn focused_app(&self) -> Result<ElementData> {
            Err(unsupported())
        }
        fn list_shell_surfaces(
            &self,
        ) -> Result<Vec<(crate::shell::ShellSurfaceKind, ElementData)>> {
            Ok(Vec::new())
        }
        fn enable_web_accessibility(&self, app: &ElementData) -> Result<()> {
            assert_eq!(app.role, Role::Application, "the request goes to the app");
            *self.requests.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            self.accept.clone()
        }
        fn press(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn focus(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn blur(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn toggle(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn select(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn expand(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn collapse(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn show_menu(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn increment(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn decrement(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn scroll_into_view(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn set_value(&self, _: &ElementData, _: &str) -> Result<()> {
            Err(unsupported())
        }
        fn set_numeric_value(&self, _: &ElementData, _: f64) -> Result<()> {
            Err(unsupported())
        }
        fn type_text(&self, _: &ElementData, _: &str) -> Result<()> {
            Err(unsupported())
        }
        fn set_text_selection(&self, _: &ElementData, _: u32, _: u32) -> Result<()> {
            Err(unsupported())
        }
        fn perform_action(&self, _: &ElementData, _: &str) -> Result<()> {
            Err(unsupported())
        }
        fn activate(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn minimize(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn maximize(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn enter_fullscreen(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn restore(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn close(&self, _: &ElementData) -> Result<()> {
            Err(unsupported())
        }
        fn move_to(&self, _: &ElementData, _: i32, _: i32) -> Result<()> {
            Err(unsupported())
        }
        fn resize_to(&self, _: &ElementData, _: u32, _: u32) -> Result<()> {
            Err(unsupported())
        }
        fn subscribe(&self, _: &ElementData) -> Result<Subscription> {
            Err(unsupported())
        }
    }

    fn web_app(provider: &Arc<WebProvider>) -> App {
        let dyn_provider: Arc<dyn Provider> = Arc::clone(provider) as Arc<dyn Provider>;
        App::by_name_with(dyn_provider, "Web", Duration::ZERO).expect("the web app is listed")
    }

    #[test]
    fn enable_web_accessibility_waits_for_web_content() {
        let provider = Arc::new(WebProvider::new(Ok(()), true));
        let app = web_app(&provider);
        assert!(!app.locator(r#"button[name="OK"]"#).exists().unwrap());
        app.enable_web_accessibility(Duration::from_secs(1))
            .expect("the content appears once the request is taken");
        assert_eq!(provider.requests(), 1, "the request is made exactly once");
        assert!(app.locator(r#"button[name="OK"]"#).exists().unwrap());
    }

    #[test]
    fn enable_web_accessibility_times_out_naming_the_empty_web_area() {
        let provider = Arc::new(WebProvider::new(Ok(()), false));
        let err = web_app(&provider)
            .enable_web_accessibility(Duration::from_millis(250))
            .expect_err("a web area that never fills must time out");
        let Error::Timeout { .. } = err else {
            panic!("expected a timeout, got {err:?}");
        };
        let d = err.diagnosis().expect("the timeout carries a diagnosis");
        assert_eq!(
            d.condition.as_deref(),
            Some(
                r#"web content of application "Web" (pid=77) (a web_area with at least one child)"#
            )
        );
        assert_eq!(
            d.last_observed.as_deref(),
            Some("1 web_area(s), none with children")
        );
    }

    #[test]
    fn enable_web_accessibility_treats_a_stale_web_area_as_not_yet() {
        // The first two reads of the web area's children fail as stale, the
        // way a page does while it rebuilds. That is "not yet", so the poll
        // goes on and finds the content on the third.
        let provider = Arc::new(WebProvider::new(Ok(()), true).stale_for(2));
        web_app(&provider)
            .enable_web_accessibility(Duration::from_secs(2))
            .expect("a stale read is retried, not reported");
    }

    #[test]
    fn enable_web_accessibility_propagates_a_non_stale_scan_error() {
        let provider = Arc::new(
            WebProvider::new(Ok(()), true).failing_children(Error::platform(42, "scan broke")),
        );
        let start = Instant::now();
        let err = web_app(&provider)
            .enable_web_accessibility(Duration::from_secs(30))
            .expect_err("a real scan error must not read as 'not yet'");
        assert!(matches!(err, Error::Platform { code: 42, .. }), "{err}");
        assert!(start.elapsed() < Duration::from_secs(1), "must fail fast");
    }

    #[test]
    fn enable_web_accessibility_returns_the_providers_refusal_without_waiting() {
        let provider = Arc::new(WebProvider::new(
            Err(Error::AccessibilityNotEnabled {
                app: "Web".to_string(),
                instructions: "AXManualAccessibility did not read back true".to_string(),
            }),
            true,
        ));
        let start = Instant::now();
        let err = web_app(&provider)
            .enable_web_accessibility(Duration::from_secs(5))
            .expect_err("a refused request is the error");
        assert!(
            matches!(err, Error::AccessibilityNotEnabled { .. }),
            "{err:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "a refusal must not wait"
        );
    }

    #[test]
    fn enable_web_accessibility_is_unsupported_by_default() {
        let provider: Arc<dyn Provider> = build_provider();
        let app = App::by_name_with(provider, "TestApp", Duration::ZERO).unwrap();
        let err = app
            .enable_web_accessibility(Duration::ZERO)
            .expect_err("the default provider method refuses");
        assert!(matches!(err, Error::Unsupported { .. }), "{err:?}");
    }

    #[test]
    fn a_miss_beside_an_empty_web_area_suggests_enable_web_accessibility() {
        let provider = Arc::new(WebProvider::new(Ok(()), true));
        let err = web_app(&provider)
            .locator(r#"button[name="OK"]"#)
            .element()
            .expect_err("the web area is empty before the request");
        let observed = err
            .diagnosis()
            .and_then(|d| d.last_observed.clone())
            .unwrap_or_default();
        assert!(
            observed.contains("App.enable_web_accessibility"),
            "{observed:?}"
        );
    }
}
