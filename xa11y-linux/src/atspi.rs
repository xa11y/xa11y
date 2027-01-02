//! Real AT-SPI2 backend implementation using zbus D-Bus bindings.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use xa11y_core::handle_cache::{BoundedHandleCache, MAX_CACHED_ELEMENTS};
use xa11y_core::path_query::{Branch, Hit, PathQuery};
use xa11y_core::query_plan::{plan_query, Query, QueryOutput, ReadStrategy};
use xa11y_core::selector::{match_op, matches_simple, RoleMatch, SimpleSelector};
use xa11y_core::RelationKind;

use bounded::Proxy;
pub(crate) use bounded::Proxy as BoundedProxy;
use rayon::prelude::*;
use xa11y_core::{
    ElementData, ElementParts, Error, HiddenReason, Provider, Rect, Result, Role, ShellSurfaceKind,
    StateParts, StateSet, Subscription, Toggled,
};
use zbus::blocking::Connection;
use zbus::DBusError;

use crate::window::{ActiveWindow, WindowManager};

mod ahead;
use ahead::{off_pool, overlapped};
mod bounded;
mod collection;
use collection::QueryCache;
#[cfg(test)]
mod ahead_tests;
#[cfg(test)]
mod bus_daemon_tests;
#[cfg(test)]
mod random_tests;
mod rich;
pub(crate) use rich::{read_offset_unit_unless_gone, OffsetUnit};

/// Upper bound on a single AT-SPI D-Bus method call.
///
/// zbus applies no method timeout of its own, so without this a call to an
/// application that is stopped (`SIGSTOP`, a debugger) or whose main loop is
/// hung blocks forever — and because enumeration reads every application on
/// the bus, one such app hangs `App::list` and `App::by_name` for everyone.
/// Long enough for a slow but live toolkit to answer a large `GetChildren`;
/// short enough that a hung peer surfaces as an error in seconds.
pub(crate) const ATSPI_METHOD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Global handle counter for mapping ElementData back to AccessibleRefs.
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

/// Format a normalized state attribute as the same string `xa11y_core::selector::resolve_attr`
/// would produce, so fast-path matching agrees byte-for-byte with the slow path.
fn state_attr_to_string(name: &str, s: &StateSet) -> Option<String> {
    match name {
        "enabled" => Some(s.enabled.to_string()),
        "visible" => Some(s.visible.to_string()),
        "focused" => Some(s.focused.to_string()),
        "active" => Some(s.active.to_string()),
        "focusable" => Some(s.focusable.to_string()),
        "selected" => Some(s.selected.to_string()),
        "editable" => Some(s.editable.to_string()),
        "modal" => Some(s.modal.to_string()),
        "required" => Some(s.required.to_string()),
        "busy" => Some(s.busy.to_string()),
        "expanded" => s.expanded.map(|b| b.to_string()),
        "checked" => s.checked.map(|c| {
            match c {
                Toggled::On => "on",
                Toggled::Off => "off",
                Toggled::Mixed => "mixed",
            }
            .to_string()
        }),
        _ => None,
    }
}

/// Linux accessibility provider using AT-SPI2 over D-Bus.
pub struct LinuxProvider {
    /// The accessibility-bus connection. Behind a lock so a connection the
    /// bus closed can be replaced; see [`LinuxProvider::connection`].
    a11y_bus: Mutex<Connection>,
    /// Cached AT-SPI accessible refs keyed by handle ID. Shared with every
    /// event subscription (see [`HandleRegistrar`]), so an event's target is
    /// a handle into this same cache.
    handle_cache: Arc<Mutex<HandleTable>>,
    /// Cached AT-SPI2 action indices keyed by element handle.
    /// Maps each action name (snake_case) to the integer index used by `DoAction(i)`.
    action_indices: Arc<Mutex<BoundedHandleCache<HashMap<String, i32>>>>,
    /// Native X11/Wayland window-manager channel, selected independently of
    /// the AT-SPI accessibility connection.
    window_manager: WindowManager,
    /// Per-application facts for GTK 4's screen extents (issue #487).
    gtk4: Gtk4Geometry,
}

/// Caches for [`LinuxProvider::gtk4_screen_extents`]: which GTK major
/// version each application bus runs, and each object's top-level window.
/// Cleared with the handle cache on a reconnect, which reuses bus names.
#[derive(Default)]
struct Gtk4Geometry {
    /// Each application bus's [`ApplicationToolkit`].
    toolkits: Mutex<HashMap<String, ApplicationToolkit>>,
    /// Each GTK 4 application bus's process id.
    pids: Mutex<HashMap<String, u32>>,
    /// `bus + path` → the top-level window's `(bus, path)`. Bounded by
    /// [`GTK4_TOPLEVEL_CACHE_LIMIT`]: objects that go defunct are never
    /// removed one by one, so the map is cleared when it fills.
    toplevels: Mutex<HashMap<String, AccessibleRef>>,
    /// Each application bus's text offset unit (see `rich::OffsetUnit`).
    /// Kept here because it shares this cache's per-bus lifetime.
    offset_units: Mutex<HashMap<String, rich::OffsetUnit>>,
}

/// Entries [`Gtk4Geometry::toplevels`] holds before it is cleared.
const GTK4_TOPLEVEL_CACHE_LIMIT: usize = 4096;

/// AT-SPI2 accessible reference: (bus_name, object_path).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct AccessibleRef {
    pub(crate) bus_name: String,
    pub(crate) path: String,
}

impl From<(String, zbus::zvariant::OwnedObjectPath)> for AccessibleRef {
    fn from((bus_name, path): (String, zbus::zvariant::OwnedObjectPath)) -> Self {
        Self {
            bus_name,
            path: path.to_string(),
        }
    }
}

impl AccessibleRef {
    /// AT-SPI's null reference (`/org/a11y/atspi/null`, or an empty bus or
    /// path): "no object", e.g. the `Parent` of a detached accessible.
    fn is_null(&self) -> bool {
        self.path == "/org/a11y/atspi/null" || self.bus_name.is_empty() || self.path.is_empty()
    }
}

/// Owned by one query, shared by selector clauses and the selected result.
/// No cell lives on a provider, handle or locator. A retry starts empty.
/// Store raw values (including absence) before role-specific normalization.
#[derive(Default)]
struct QueryReads {
    children: OnceLock<Result<Option<Vec<AccessibleRef>>>>,
    role_number: OnceLock<Option<u32>>,
    role: OnceLock<Role>,
    role_name: OnceLock<String>,
    name: OnceLock<Option<String>>,
    description: OnceLock<Option<String>>,
    value: OnceLock<Option<String>>,
    current: OnceLock<Option<f64>>,
    interfaces: OnceLock<Interfaces>,
    state_bits: OnceLock<(u64, bool)>,
    actions: OnceLock<Result<ActionList>>,
    snapshot: OnceLock<Box<QuerySnapshot>>,
}

impl QueryReads {
    fn number(&self, provider: &LinuxProvider, node: &AccessibleRef) -> Option<u32> {
        *self
            .role_number
            .get_or_init(|| provider.get_role_number(node).ok())
    }
}

type ActionList = (Vec<String>, HashMap<String, i32>);

struct QueryMatch {
    aref: AccessibleRef,
    reads: Arc<QueryReads>,
}

#[derive(Clone)]
struct QuerySnapshot {
    data: ElementData,
    action_indices: Option<HashMap<String, i32>>,
}

/// Siblings a first-match walk searches together after the first.
const FIRST_SIBLINGS: usize = 4;

/// Where a first-match walk stands among siblings searched at the same time,
/// at every level above it.
struct Later<'a> {
    /// The first sibling known to hold a hit.
    earliest: &'a AtomicUsize,
    index: usize,
    outer: Option<&'a Later<'a>>,
}

impl Later<'_> {
    /// Whether a hit is known earlier in document order, so that nothing
    /// found from here on can be the answer.
    fn than_a_hit(&self) -> bool {
        self.earliest.load(Ordering::Relaxed) < self.index
            || self.outer.is_some_and(Self::than_a_hit)
    }
}

struct QueryWalk<'a> {
    path: Option<xa11y_core::query_plan::Descendant<'a>>,
    ancestors: Arc<AncestorMemo>,
    cache: Arc<QueryCache>,
    clauses: &'a [&'a SimpleSelector],
    max_depth: u32,
    limit: Option<usize>,
    pid: Option<u32>,
    output: QueryOutput,
    /// Visits a first-match walk may still make before it gives up so that
    /// the application can be asked instead. Negative once it has.
    probe: Option<AtomicIsize>,
}

/// The optional AT-SPI interfaces an object reports via
/// `Accessible.GetInterfaces`, read once per node so every property fetch
/// that depends on one can be gated without another round trip.
///
/// Gating matters beyond the round trips: atk-bridge answers `Text`,
/// `Value` and `Component` reads on *every* object and its handlers log a
/// `CRITICAL` assertion for each one whose `AtkObject` lacks the interface
/// (issue #465 for Text/Value; GTK TreeView cell renderers for Component).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Interfaces {
    collection: bool,
    pub(crate) component: bool,
    pub(crate) text: bool,
    editable_text: bool,
    pub(crate) value: bool,
    pub(crate) table: bool,
    pub(crate) table_cell: bool,
    pub(crate) selection: bool,
    pub(crate) hyperlink: bool,
}

impl Interfaces {
    pub(crate) fn from_names<S: AsRef<str>>(names: &[S]) -> Self {
        let has = |iface: &str| names.iter().any(|n| n.as_ref() == iface);
        Self {
            collection: has("org.a11y.atspi.Collection"),
            component: has("org.a11y.atspi.Component"),
            text: has("org.a11y.atspi.Text"),
            editable_text: has("org.a11y.atspi.EditableText"),
            value: has("org.a11y.atspi.Value"),
            table: has("org.a11y.atspi.Table"),
            table_cell: has("org.a11y.atspi.TableCell"),
            selection: has("org.a11y.atspi.Selection"),
            hyperlink: has("org.a11y.atspi.Hyperlink"),
        }
    }
}

/// Call `GetInterfaces` on a proxy for an object's
/// `org.a11y.atspi.Accessible` interface.
pub(crate) fn read_interfaces(accessible: &Proxy<'_>) -> Result<Interfaces> {
    let reply = accessible
        .call_method("GetInterfaces", &())
        .map_err(|e| Error::platform(-1, format!("GetInterfaces failed: {}", e)))?;
    let names: Vec<String> = reply
        .body()
        .deserialize()
        .map_err(|e| Error::platform(-1, format!("GetInterfaces deserialize failed: {}", e)))?;
    Ok(Interfaces::from_names(&names))
}

/// Read the actions an object's `org.a11y.atspi.Action` proxy reports, with
/// each one's `DoAction` index, keeping the first index of each canonical
/// name ([`map_atspi_action_name`]). Shared by the query path
/// (`LinuxProvider::get_actions`) and event targets, so both advertise the
/// same list for the same object.
///
/// An object that does not implement `Action` (an absent `NActions`
/// property) reports no actions. Any other failure, a timeout included, is
/// returned: "no actions" read from a failed call would clear the `DoAction`
/// indices a held handle relies on (see [`store_action_indices`]), and its
/// `press` would then fail `ActionNotSupported`.
pub(crate) fn read_actions(proxy: &Proxy<'_>) -> zbus::Result<(Vec<String>, HashMap<String, i32>)> {
    let mut actions = Vec::new();
    let mut indices = HashMap::new();
    // AT-SPI declares NActions as `i`, but some implementations send `u`;
    // read the variant once and accept either signature.
    let n_actions: i32 = match proxy.get_property::<zbus::zvariant::OwnedValue>("NActions") {
        Ok(value) => match &*value {
            zbus::zvariant::Value::I32(n) => *n,
            zbus::zvariant::Value::U32(n) => i32::try_from(*n).map_err(|_| {
                zbus::Error::Failure(format!("Action.NActions {n} is out of range"))
            })?,
            other => {
                return Err(zbus::Error::Failure(format!(
                    "Action.NActions has signature {}, expected i or u",
                    other.value_signature()
                )))
            }
        },
        Err(e) if is_property_absent(&e) => return Ok((actions, indices)),
        Err(e) => return Err(e),
    };
    for i in 0..n_actions {
        let name: String = proxy.call_method("GetName", &(i,))?.body().deserialize()?;
        if let Some(action_name) = map_atspi_action_name(&name) {
            if !actions.contains(&action_name) {
                indices.insert(action_name.clone(), i);
                actions.push(action_name);
            }
        }
    }
    Ok((actions, indices))
}

/// Mints handles into a [`LinuxProvider`]'s handle and action-index caches
/// from outside the provider: an event subscription's worker thread, which
/// holds no reference to the provider, uses one to make each event's target
/// a live handle (issue #480).
///
/// A handle minted here is indistinguishable from one a query minted: the
/// provider resolves it through [`LinuxProvider::get_cached`], every action
/// revalidates it first, and a reconnect forgets it with the rest.
#[derive(Clone)]
pub(crate) struct HandleRegistrar {
    handle_cache: Arc<Mutex<HandleTable>>,
    action_indices: Arc<Mutex<BoundedHandleCache<HashMap<String, i32>>>>,
}

impl HandleRegistrar {
    /// Register `aref` and the action indices read for it, returning its
    /// handle: the one it already has if the table still holds it (see
    /// [`HandleTable`]), so a busy subscription re-reports the same widget
    /// under one handle instead of minting a cache entry per event.
    ///
    /// `None` for the indices means the read failed, and leaves whatever the
    /// handle already holds in place.
    pub(crate) fn register(
        &self,
        aref: AccessibleRef,
        role: Role,
        action_indices: Option<HashMap<String, i32>>,
    ) -> u64 {
        let handle = self
            .handle_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .intern(aref, role);
        if let Some(indices) = action_indices {
            store_action_indices(&self.action_indices, handle, indices);
        }
        handle
    }
}

/// Record the `DoAction` indices just read for `handle`.
///
/// An empty map stores nothing for a handle the table has never seen, as
/// before handles were reused; for a reused handle it empties the earlier
/// map, so actions the object no longer reports cannot be dispatched by
/// their old index.
fn store_action_indices(
    cache: &Mutex<BoundedHandleCache<HashMap<String, i32>>>,
    handle: u64,
    indices: HashMap<String, i32>,
) {
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    if !indices.is_empty() {
        cache.insert(handle, indices);
    } else if let Some(previous) = cache.get_mut(&handle) {
        previous.clear();
    }
}

/// The provider's handle table: handle → [`AccessibleRef`], bounded by
/// [`BoundedHandleCache`], plus the reverse map that gives one platform
/// object, keyed by `(bus name, object path)`, one handle for as long as it
/// stays resident.
///
/// Without the reverse map every query result and every event target minted
/// a fresh handle, so a busy event subscription (or repeated polling) pushed
/// the elements a caller still held out of the table, and their actions
/// failed `ElementStale { Evicted }`. Reusing the handle refreshes the one
/// entry instead.
///
/// Reuse changes nothing a handle resolves to: two handles for the same
/// `(bus, path)` already addressed the same D-Bus object. Liveness is still
/// decided per call (`ensure_attached`, `revalidate_atspi`), never by handle
/// freshness. An evicted handle is never re-minted, because its reverse
/// entry is dropped in the same insert that evicts it, so the object's next
/// registration takes a new number.
///
/// Windows and dialogs are the exception and always take a fresh handle
/// (see [`handle_is_reusable`]).
#[derive(Debug)]
pub(crate) struct HandleTable {
    refs: BoundedHandleCache<AccessibleRef>,
    by_ref: HashMap<(String, String), u64>,
}

impl HandleTable {
    /// A table holding at most `capacity` objects.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            refs: BoundedHandleCache::new(capacity),
            by_ref: HashMap::new(),
        }
    }

    /// The handle for `aref`, an object of `role`: its resident handle
    /// refreshed, or a new one. A role [`handle_is_reusable`] rules out
    /// always gets a new one.
    pub(crate) fn intern(&mut self, aref: AccessibleRef, role: Role) -> u64 {
        let key = handle_is_reusable(role).then(|| (aref.bus_name.clone(), aref.path.clone()));
        let handle = match key.as_ref().and_then(|key| self.by_ref.get(key)) {
            // Invariant: `by_ref` only names handles `refs` holds (evictions
            // below and `clear` keep them in step), so this is a refresh.
            Some(&handle) => handle,
            None => NEXT_HANDLE.fetch_add(1, Ordering::Relaxed),
        };
        for (evicted, old) in self.refs.insert_evicting(handle, aref) {
            let old_key = (old.bus_name, old.path);
            if self.by_ref.get(&old_key) == Some(&evicted) {
                self.by_ref.remove(&old_key);
            }
        }
        if let Some(key) = key {
            self.by_ref.insert(key, handle);
        }
        handle
    }

    /// The object `handle` names, if the table still holds it.
    pub(crate) fn get(&self, handle: &u64) -> Option<&AccessibleRef> {
        self.refs.get(handle)
    }

    /// Forget every handle (see [`LinuxProvider::connection_with`]).
    pub(crate) fn clear(&mut self) {
        self.refs.clear();
        self.by_ref.clear();
    }
}

/// Whether an object of `role` may keep its handle across registrations.
///
/// Not a window or dialog: the native window manager binds a window's
/// handle to the X11 / Sway window it resolved at first use and never
/// rebinds it (`window::X11WindowBackend::bind`), so that an old handle to a
/// destroyed window is stale rather than silently retargeted. A window
/// hidden and shown again keeps its accessible path but gets a new native
/// window; with a reused handle every later read would carry the dead
/// binding. Windows are few, so minting them fresh costs the cache nothing.
fn handle_is_reusable(role: Role) -> bool {
    !matches!(role, Role::Window | Role::Dialog)
}

/// A table filled with fixed `(handle, ref)` pairs, for test fixtures that
/// address objects by known handles. Later registrations of the same object
/// reuse the fixture's handle.
#[cfg(test)]
impl FromIterator<(u64, AccessibleRef)> for HandleTable {
    fn from_iter<I: IntoIterator<Item = (u64, AccessibleRef)>>(iter: I) -> Self {
        let mut table = Self::new(MAX_CACHED_ELEMENTS);
        for (handle, aref) in iter {
            table
                .by_ref
                .insert((aref.bus_name.clone(), aref.path.clone()), handle);
            table.refs.insert(handle, aref);
        }
        table
    }
}

impl LinuxProvider {
    /// Create a new Linux accessibility provider.
    ///
    /// Connects to the dedicated AT-SPI2 accessibility bus, whose address
    /// the `org.a11y.Bus` launcher publishes on the session bus. There is no
    /// fallback to the session bus itself: the AT-SPI registry never lives
    /// there, so a provider connected to it would answer every query with an
    /// empty desktop and lose the reason the real connection failed.
    pub fn new() -> Result<Self> {
        let a11y_bus = Self::connect_a11y_bus()?;
        Ok(Self {
            a11y_bus: Mutex::new(a11y_bus),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        })
    }

    /// Connect to the AT-SPI2 accessibility bus.
    ///
    /// Each way this can fail is reported as its own error naming what was
    /// tried: the session bus being unreachable, the `org.a11y.Bus` launcher
    /// being absent (AT-SPI is not installed or not running), the launcher
    /// failing to answer, or the published address refusing a connection.
    ///
    /// Both connections carry [`ATSPI_METHOD_TIMEOUT`], so a hung bus
    /// launcher or a stopped application fails a call instead of blocking it
    /// forever (zbus has no default method timeout).
    pub(crate) fn connect_a11y_bus() -> Result<Connection> {
        let address = Self::a11y_bus_address()?;
        let parsed = zbus::Address::try_from(address.as_str()).map_err(|e| {
            Error::platform(
                -1,
                format!(
                    "the AT-SPI bus launcher (org.a11y.Bus) published an unparsable \
                 accessibility bus address {address:?}: {e}"
                ),
            )
        })?;
        zbus::blocking::connection::Builder::address(parsed)
            .map(|b| b.method_timeout(ATSPI_METHOD_TIMEOUT))
            .and_then(|b| b.build())
            .map_err(|e| {
                Error::platform(
                    -1,
                    format!(
                        "could not connect to the AT-SPI accessibility bus at {address:?} \
                     (published by org.a11y.Bus on the session bus): {e}"
                    ),
                )
            })
    }

    /// Ask the `org.a11y.Bus` launcher on the session bus for the address
    /// of the accessibility bus.
    fn a11y_bus_address() -> Result<String> {
        let session_address =
            std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_else(|_| "<unset>".to_string());
        let session = zbus::blocking::connection::Builder::session()
            .map(|b| b.method_timeout(ATSPI_METHOD_TIMEOUT))
            .and_then(|b| b.build())
            .map_err(|e| {
                Error::platform(
                    -1,
                    format!(
                        "could not connect to the D-Bus session bus \
                     (DBUS_SESSION_BUS_ADDRESS={session_address}) to look up the AT-SPI \
                     accessibility bus: {e}"
                    ),
                )
            })?;
        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .map_err(|e| {
                if is_peer_gone(&e) {
                    Error::platform(
                        -1,
                        format!(
                            "AT-SPI is not running: no org.a11y.Bus service on the session bus \
                             (DBUS_SESSION_BUS_ADDRESS={session_address}). Install at-spi2-core \
                             and start at-spi-bus-launcher, or log in to a desktop session that \
                             runs it: {e}"
                        ),
                    )
                } else {
                    Error::platform(
                        -1,
                        format!(
                            "the AT-SPI bus launcher (org.a11y.Bus on the session bus \
                             {session_address}) did not return the accessibility bus address: {e}"
                        ),
                    )
                }
            })?;
        reply.body().deserialize::<String>().map_err(|e| {
            Error::platform(
                -1,
                format!("org.a11y.Bus.GetAddress returned an unexpected reply: {e}"),
            )
        })
    }

    /// The live accessibility-bus connection, reconnecting first when the
    /// previous one has closed.
    ///
    /// zbus marks a connection closed when its socket hits an I/O error or
    /// the bus hangs up (the bus was restarted, the session ended). Every call
    /// on a closed connection fails, and the provider is memoized for the
    /// life of the process, so without this one dropped socket would break
    /// the process for good. The call that observed the failure still
    /// returned its error; only the next one reconnects. A failed reconnect
    /// is returned as-is and leaves the closed connection in place, so the
    /// call after that tries again.
    fn connection(&self) -> Result<Connection> {
        self.connection_with(Self::connect_a11y_bus)
    }

    /// [`connection`](Self::connection) with the reconnect step supplied,
    /// so the replacement path is testable without a desktop bus.
    fn connection_with(
        &self,
        reconnect: impl FnOnce() -> Result<Connection>,
    ) -> Result<Connection> {
        let mut conn = self.a11y_bus.lock().unwrap_or_else(|e| e.into_inner());
        if conn.is_closed() {
            log::warn!("AT-SPI accessibility bus connection closed; reconnecting");
            *conn = reconnect()?;
            // Handles minted on the old connection name objects by bus
            // unique name, and a restarted bus hands the same `:1.N` names
            // out again — to different applications. Forget them, so an old
            // handle is `ElementStale` instead of silently resolving to
            // whatever owns that name now. Taken while `a11y_bus` is held so
            // no call can mint a handle on the new connection first; neither
            // map's lock is ever held while acquiring `a11y_bus`.
            self.handle_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.action_indices
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.gtk4
                .toolkits
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.gtk4
                .pids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.gtk4
                .toplevels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            // Keyed by bus name like the rest: a reused `:1.N` may now be a
            // toolkit with a different text offset unit.
            self.gtk4
                .offset_units
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        Ok(conn.clone())
    }

    fn make_proxy(&self, bus_name: &str, path: &str, interface: &str) -> Result<Proxy<'_>> {
        // Use uncached proxy to avoid GetAll calls — Qt's AT-SPI adaptor
        // doesn't support GetAll on all objects, causing spurious errors.
        let conn = self.connection()?;
        zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&conn)
            .destination(bus_name.to_owned())
            .map_err(|e| Error::platform(-1, format!("Failed to set proxy destination: {}", e)))?
            .path(path.to_owned())
            .map_err(|e| Error::platform(-1, format!("Failed to set proxy path: {}", e)))?
            .interface(interface.to_owned())
            .map_err(|e| Error::platform(-1, format!("Failed to set proxy interface: {}", e)))?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .map(Proxy::from)
            .map_err(|e| Error::platform(-1, format!("Failed to create proxy: {}", e)))
    }

    /// Read the interfaces an accessible object reports via
    /// `Accessible.GetInterfaces`.
    fn get_interfaces(&self, aref: &AccessibleRef) -> Result<Interfaces> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        read_interfaces(&proxy)
    }

    /// Get the numeric AT-SPI role via GetRole method.
    fn get_role_number(&self, aref: &AccessibleRef) -> Result<u32> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = proxy
            .call_method("GetRole", &())
            .map_err(|e| Error::platform(-1, format!("GetRole failed: {}", e)))?;
        reply
            .body()
            .deserialize::<u32>()
            .map_err(|e| Error::platform(-1, format!("GetRole deserialize failed: {}", e)))
    }

    /// Get the AT-SPI role name string.
    fn get_role_name(&self, aref: &AccessibleRef) -> Result<String> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = proxy
            .call_method("GetRoleName", &())
            .map_err(|e| Error::platform(-1, format!("GetRoleName failed: {}", e)))?;
        reply
            .body()
            .deserialize::<String>()
            .map_err(|e| Error::platform(-1, format!("GetRoleName deserialize failed: {}", e)))
    }

    /// Detect Chromium/Electron's "accessibility bridge disabled" signature.
    ///
    /// On Linux, Chromium-based apps (Electron, Chrome, VS Code, …) register
    /// with AT-SPI but expose only an `application → frame` skeleton — the
    /// frame's children list is empty (just the `/org/a11y/atspi/null`
    /// sentinel) — unless the process was launched with the
    /// `--force-renderer-accessibility` flag. Without this detection, callers
    /// see zero results and assume their selector is wrong.
    ///
    /// Call this after observing an empty filtered children list. Returns an
    /// error only when the parent is a window/frame whose AT-SPI bus reports
    /// `Application.ToolkitName == "Chromium"`; otherwise returns `Ok(())` so
    /// genuinely empty windows in other toolkits stay valid.
    ///
    /// `role_hint` lets callers that already know the role skip a `GetRole`
    /// round-trip.
    fn check_chromium_a11y_enabled(
        &self,
        parent: &AccessibleRef,
        role_hint: Option<Role>,
    ) -> Result<()> {
        if role_hint.is_some_and(|role| role != Role::Window) {
            return Ok(());
        }
        // A successful ToolkitName read is stable for a unique application bus.
        // Reuse the same classification used for geometry and GTK liveness.
        // On a cache miss keep this diagnostic's best-effort property probe.
        let known = self.cached_toolkit(&parent.bus_name);
        match known {
            Some(
                ApplicationToolkit::Gtk3 | ApplicationToolkit::Gtk4 | ApplicationToolkit::Other,
            ) => {
                return Ok(());
            }
            Some(ApplicationToolkit::Chromium) => {}
            None | Some(ApplicationToolkit::MissingApplicationInterface) => {
                let toolkit = self
                    .make_proxy(
                        &parent.bus_name,
                        APP_ROOT_PATH,
                        "org.a11y.atspi.Application",
                    )
                    .ok()
                    .and_then(|proxy| proxy.get_property::<String>("ToolkitName").ok());
                if !toolkit.is_some_and(|name| name.eq_ignore_ascii_case("Chromium")) {
                    return Ok(());
                }
            }
        }
        let role = role_hint.unwrap_or_else(|| self.resolve_role(parent));
        if role != Role::Window {
            return Ok(());
        }
        let app_root = AccessibleRef {
            bus_name: parent.bus_name.clone(),
            path: APP_ROOT_PATH.to_owned(),
        };
        let app_name = self.get_name(&app_root).unwrap_or_default();
        Err(Error::accessibility_not_enabled(
            app_name,
            "Chromium/Electron app exposes an empty accessibility tree on Linux. \
                Relaunch it with `--force-renderer-accessibility`. In a session with no \
                settings daemon (CI, Xvfb, a container), also set `ACCESSIBILITY_ENABLED=1` \
                in its environment: there Chromium needs both before it exposes web content.",
        ))
    }

    /// Get the name of an accessible element.
    fn get_name(&self, aref: &AccessibleRef) -> Result<String> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        proxy
            .get_property::<String>("Name")
            .map_err(|e| Error::platform(-1, format!("Get Name property failed: {}", e)))
    }

    /// Read a registry entry's application name for enumeration.
    ///
    /// `Ok(None)` means the entry has no name to report: the application
    /// left the bus between `GetChildren` and this read, or its root does
    /// not implement `Name`. A peer that does not answer within
    /// [`ATSPI_METHOD_TIMEOUT`] is an [`Error::Timeout`] naming the
    /// application, its pid and its process state, so the caller can see
    /// which app is hung instead of the listing stalling or quietly
    /// omitting it.
    fn read_app_name(&self, aref: &AccessibleRef) -> Result<Option<String>> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        match proxy.get_property::<String>("Name") {
            Ok(name) => Ok(Some(name)),
            Err(e) if is_gone(&proxy, &e) => Ok(None),
            Err(e) if is_timeout(&e) => Err(self.unresponsive_peer(aref, "Accessible.Name")),
            Err(e) => Err(Error::platform(
                -1,
                format!(
                    "reading the name of AT-SPI application {}{}{} failed: {e}",
                    aref.bus_name,
                    aref.path,
                    self.get_dbus_pid(&aref.bus_name)
                        .map(|p| format!(" (pid {p})"))
                        .unwrap_or_default(),
                ),
            )),
        }
    }

    /// `GetChildren` for a registry scan: `Ok(None)` when the peer left the
    /// bus, the object was destroyed, or it does not implement the call;
    /// [`Error::Timeout`] naming the app when it does not answer.
    fn scan_children(&self, aref: &AccessibleRef) -> Result<Option<Vec<AccessibleRef>>> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = match proxy.call_method("GetChildren", &()) {
            Ok(reply) => reply,
            Err(e) if is_gone(&proxy, &e) => return Ok(None),
            Err(e) if is_timeout(&e) => {
                return Err(self.unresponsive_peer(aref, "Accessible.GetChildren"))
            }
            Err(e) => return Err(children_call_error(e, aref)),
        };
        let children: Vec<(String, zbus::zvariant::OwnedObjectPath)> =
            reply.body().deserialize().map_err(|e| {
                Error::platform(-1, format!("GetChildren deserialize failed: {}", e))
            })?;
        Ok(Some(
            children.into_iter().map(AccessibleRef::from).collect(),
        ))
    }

    /// `GetState` as one 64-bit set, for a decision that must not guess (the
    /// registry scans and the `App::windows()` filter, #492). `Ok(None)` when
    /// the object or its peer is gone: GDBus (GTK 4) answers a destroyed
    /// object with `UnknownMethod`, so every absent-member reply counts.
    /// [`Error::Timeout`] naming the app when it does not answer; any other
    /// failure is returned. Contrast [`Self::state_bits`], which the snapshot
    /// path uses to tolerate an unreadable state per field.
    fn scan_state_bits(&self, aref: &AccessibleRef) -> Result<Option<u64>> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = match proxy.call_method("GetState", &()) {
            Ok(reply) => reply,
            Err(e) if is_gone(&proxy, &e) => return Ok(None),
            Err(e) if is_timeout(&e) => {
                return Err(self.unresponsive_peer(aref, "Accessible.GetState"))
            }
            Err(e) => {
                return Err(Error::platform(
                    -1,
                    format!("GetState on {}{} failed: {e}", aref.bus_name, aref.path),
                ))
            }
        };
        let words: Vec<u32> = reply.body().deserialize().map_err(|e| {
            Error::platform(
                -1,
                format!(
                    "GetState deserialize failed for {}{}: {e}",
                    aref.bus_name, aref.path
                ),
            )
        })?;
        Ok(Some(
            words
                .iter()
                .take(2)
                .enumerate()
                .fold(0u64, |acc, (i, w)| acc | ((*w as u64) << (32 * i))),
        ))
    }

    /// The [`Error::Timeout`] for a peer that did not answer `call` within
    /// [`ATSPI_METHOD_TIMEOUT`].
    ///
    /// Built on the failure path only: it costs one bus-daemon round trip
    /// for the pid (the daemon answers even when the application cannot)
    /// and one `/proc` read for the process state.
    ///
    /// When the caller's deadline is what cut the call short (see
    /// `bounded::Proxy`), the error is the deadline's, with the same facts about
    /// the application as its pending call.
    fn unresponsive_peer(&self, aref: &AccessibleRef, call: &str) -> Error {
        let deadline = xa11y_core::Deadline::current().filter(xa11y_core::Deadline::is_expired);
        let pid = match deadline {
            // The pid lookup is a bus round trip; under an expired deadline
            // it would be refused before it was made, so give it the
            // diagnosis' own short bound.
            Some(_) => xa11y_core::Deadline::after(PEER_DIAGNOSIS_TIMEOUT)
                .scope_instead(|| self.get_dbus_pid(&aref.bus_name)),
            None => self.get_dbus_pid(&aref.bus_name),
        };
        let state = pid.and_then(read_process_state);
        match deadline {
            Some(d) => d.expired(Some(pending_peer_call(aref, call, pid, state))),
            None => unresponsive_peer_error(aref, call, pid, state),
        }
    }

    /// Get the description of an accessible element.
    fn get_description(&self, aref: &AccessibleRef) -> Result<String> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        proxy
            .get_property::<String>("Description")
            .map_err(|e| Error::platform(-1, format!("Get Description property failed: {}", e)))
    }

    /// Get children via the GetChildren method.
    /// AT-SPI registryd doesn't always implement standard D-Bus Properties,
    /// so we use GetChildren which is more reliable.
    fn get_atspi_children(&self, aref: &AccessibleRef) -> Result<Vec<AccessibleRef>> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = match proxy.call_method("GetChildren", &()) {
            Ok(reply) => reply,
            Err(e) if is_timeout(&e) => {
                return Err(self.unresponsive_peer(aref, "Accessible.GetChildren"))
            }
            Err(e) if error_named(&e, &[UNKNOWN_METHOD]) => {
                return Err(self.settle_unknown_children(&proxy, aref, e))
            }
            Err(e) => return Err(children_call_error(e, aref)),
        };
        let children: Vec<(String, zbus::zvariant::OwnedObjectPath)> =
            reply.body().deserialize().map_err(|e| {
                Error::platform(-1, format!("GetChildren deserialize failed: {}", e))
            })?;
        Ok(children.into_iter().map(AccessibleRef::from).collect())
    }

    /// What an `UnknownMethod` reply to `GetChildren` means. GDBus (GTK 4)
    /// gives it for a destroyed object, and for a live one without the call.
    /// A live one still has a state.
    fn settle_unknown_children(
        &self,
        proxy: &Proxy<'_>,
        aref: &AccessibleRef,
        err: zbus::Error,
    ) -> Error {
        let stale = |reason| Error::stale(reason, format!("{}{}", aref.bus_name, aref.path));
        match proxy.call_method("GetState", &()) {
            Err(e) if is_absent_member(&e) => stale(xa11y_core::StaleReason::Removed),
            Err(e) if left_bus(proxy, &e) => stale(xa11y_core::StaleReason::ProcessExited),
            Err(e) if is_timeout(&e) => self.unresponsive_peer(aref, "Accessible.GetState"),
            // Alive, or unknown: the failed read is what there is to report.
            Ok(_) | Err(_) => children_call_error(err, aref),
        }
    }

    /// Read a live subtree, distinguishing a destroyed object from an empty
    /// child list. Only a destroyed object is absence; a peer that left the bus
    /// fails as stale (`ProcessExited`), and broken peers still fail.
    fn live_atspi_children(&self, aref: &AccessibleRef) -> Result<Option<Vec<AccessibleRef>>> {
        match self.get_atspi_children(aref) {
            Ok(children) => Ok(Some(children)),
            Err(Error::ElementStale {
                reason: xa11y_core::StaleReason::Removed,
                ..
            }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Get the state set as raw u32 values.
    fn get_state(&self, aref: &AccessibleRef) -> Result<Vec<u32>> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = proxy
            .call_method("GetState", &())
            .map_err(|e| Error::platform(-1, format!("GetState failed: {}", e)))?;
        reply
            .body()
            .deserialize::<Vec<u32>>()
            .map_err(|e| Error::platform(-1, format!("GetState deserialize failed: {}", e)))
    }

    /// `GetRole` for the shell scan, separating "the peer left the bus" from
    /// a genuine failure.
    ///
    /// `Ok(None)` means the owning application exited mid-scan; see
    /// [`PEER_GONE_ERRORS`].
    fn scan_role_number(&self, aref: &AccessibleRef) -> Result<Option<u32>> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = match proxy.call_method("GetRole", &()) {
            Ok(reply) => reply,
            Err(e) if left_bus(&proxy, &e) => return Ok(None),
            Err(e) => return Err(Error::platform(-1, format!("GetRole failed: {}", e))),
        };
        reply
            .body()
            .deserialize::<u32>()
            .map(Some)
            .map_err(|e| Error::platform(-1, format!("GetRole deserialize failed: {}", e)))
    }

    /// `GetAttributes` for the shell scan.
    ///
    /// Three outcomes rather than two: `Ok(None)` is the peer having left the
    /// bus, `Ok(Some(None))` is an object that does not implement
    /// `GetAttributes` (an honest "not a panel"), and `Ok(Some(Some(_)))` is a
    /// reply.
    #[allow(
        clippy::option_option,
        reason = "The two Nones mean different things \
        — peer gone versus member absent — and collapsing them would erase \
        exactly the distinction this function exists to make."
    )]
    fn scan_attributes(
        &self,
        aref: &AccessibleRef,
    ) -> Result<Option<Option<HashMap<String, String>>>> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = match proxy.call_method("GetAttributes", &()) {
            Ok(reply) => reply,
            Err(e) if left_bus(&proxy, &e) => return Ok(None),
            Err(e) if is_absent_member(&e) => return Ok(Some(None)),
            Err(e) if is_timeout(&e) => {
                return Err(self.unresponsive_peer(aref, "Accessible.GetAttributes"))
            }
            Err(e) => {
                return Err(Error::platform(
                    -1,
                    format!(
                        "GetAttributes on {}{} failed: {e}",
                        aref.bus_name, aref.path
                    ),
                ))
            }
        };
        reply
            .body()
            .deserialize::<HashMap<String, String>>()
            .map(|a| Some(Some(a)))
            .map_err(|e| Error::platform(-1, format!("GetAttributes deserialize failed: {}", e)))
    }

    /// Resolve TextField vs TextArea using the MULTI_LINE state, regardless of
    /// the coarse role we started with. Different toolkits expose text inputs
    /// under different AT-SPI roles ("text", "textbox", "entry", "embedded",
    /// numeric 61/78/79), and WebKitGTK has changed mapping between versions
    /// (e.g. 2.50 → 2.52 swapped what role textarea reports). MULTI_LINE is
    /// the cross-toolkit invariant, so we let it decide.
    ///
    /// For any other coarse role, returns it unchanged.
    fn refine_text_role(&self, coarse: Role, aref: &AccessibleRef, reads: &QueryReads) -> Role {
        match coarse {
            Role::TextArea | Role::TextField => {
                // ATSPI_STATE_MULTI_LINE is bit 17.
                if reads.state_bits.get_or_init(|| self.state_bits(aref)).0 & (1 << 17) != 0 {
                    Role::TextArea
                } else {
                    Role::TextField
                }
            }
            other => other,
        }
    }

    /// Bounds via the Component interface: `Ok(None)` for an object without
    /// one or with sentinel extents, `Err` for a read that failed.
    /// Gated on the node reporting Component, to avoid GTK CRITICAL warnings
    /// on objects (e.g. TreeView cell renderers) that don't implement it.
    fn read_extents(&self, aref: &AccessibleRef, ifaces: Interfaces) -> Result<Option<Rect>> {
        if !ifaces.component {
            return Ok(None);
        }
        match self.is_gtk4(&aref.bus_name) {
            Ok(true) => {
                return Ok(self
                    .gtk4_screen_extents(aref)?
                    .map(|r| r.to_logical(crate::scale::coordinate_scale())));
            }
            Ok(false) => {}
            // Unknown toolkit: raw SCREEN extents could be GTK 4's (0, 0),
            // the wrong coordinates issue #487 is about, so report none.
            // The read fails rather than answering `None`: the element then
            // has no bounds, and the hidden-reason climb says `Unknown`
            // instead of drawing a conclusion from extents it never read.
            Err(error) => {
                log::debug!(
                    "no bounds for {}{}: cannot tell whether it is GTK 4: {error}",
                    aref.bus_name,
                    aref.path
                );
                return Err(error);
            }
        }
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Component")?;
        // GetExtents(coord_type: u32) -> (x, y, width, height)
        // coord_type 0 = screen coordinates
        let reply = proxy
            .call_method("GetExtents", &(0u32,))
            .map_err(|e| Error::platform(-1, format!("GetExtents failed: {e}")))?;
        let (x, y, w, h): (i32, i32, i32, i32) = reply
            .body()
            .deserialize()
            .map_err(|e| Error::platform(-1, format!("GetExtents deserialize failed: {e}")))?;
        // AT-SPI screen extents are physical device pixels. Convert to logical
        // coordinates (the cross-platform contract, same space as the
        // screenshot/input layers) using the detected display scale. On the
        // common 1.0 case this is a no-op. See `crate::scale`.
        Ok(extents_to_rect(x, y, w, h).map(|r| r.to_logical(crate::scale::coordinate_scale())))
    }

    /// Whether the application on `bus` is GTK 4 (see
    /// [`application_toolkit`](Self::application_toolkit)).
    fn is_gtk4(&self, bus: &str) -> Result<bool> {
        Ok(self.application_toolkit(bus)? == ApplicationToolkit::Gtk4)
    }

    fn cached_toolkit(&self, bus: &str) -> Option<ApplicationToolkit> {
        self.gtk4
            .toolkits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(bus)
            .copied()
    }

    /// Classify the toolkit of the application on `bus` from
    /// `Application.ToolkitName` / `Version`, cached per bus.
    ///
    /// An unreadable answer is an error, not "neither": treating it as "not
    /// GTK 4" would report GTK 4's raw SCREEN extents, and as "not GTK 3"
    /// would skip GTK 3's liveness check on reads. Errors are not
    /// cached, so a transient failure is retried. Two answers settle it
    /// without the version: a toolkit name other than GTK, and a bus whose
    /// root object has no `Application` interface at all. GTK 4 always
    /// exports one there; WebKitGTK's web process, which serves a Tauri
    /// app's page content, does not.
    fn application_toolkit(&self, bus: &str) -> Result<ApplicationToolkit> {
        if let Some(known) = self.cached_toolkit(bus) {
            return Ok(known);
        }
        let proxy = self.make_proxy(bus, APP_ROOT_PATH, "org.a11y.atspi.Application")?;
        let read = |property: &str| {
            proxy.get_property::<String>(property).map_err(|e| {
                if is_timeout(&e) {
                    self.unresponsive_peer(
                        &AccessibleRef {
                            bus_name: bus.to_owned(),
                            path: APP_ROOT_PATH.to_owned(),
                        },
                        &format!("Application.{property}"),
                    )
                } else {
                    Error::platform(-1, format!("Application.{property} on {bus}: {e}"))
                }
            })
        };
        let toolkit = match read("ToolkitName") {
            Ok(name) if name.eq_ignore_ascii_case("GTK") => {
                // The toolkit's version is the `Version` property (GTK 4 has
                // no `ToolkitVersion`; `AtspiVersion` is the protocol's).
                classify_toolkit(&name, &read("Version")?)
            }
            Ok(name) => classify_toolkit(&name, ""),
            // A peer that does not answer has not said it lacks the
            // interface either; asking it to introspect would wait again.
            Err(error @ Error::Timeout { .. }) => return Err(error),
            Err(error) => {
                if self.root_exports_application(bus)? {
                    return Err(error);
                }
                ApplicationToolkit::MissingApplicationInterface
            }
        };
        self.gtk4
            .toolkits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bus.to_owned(), toolkit);
        Ok(toolkit)
    }

    /// Screen extents (physical pixels) for a GTK 4 object.
    ///
    /// GTK 4 does not know its window's position, and on X11 its
    /// `GetExtents(SCREEN)` reports (0, 0) for every widget (GTK 4.14) or a
    /// window-relative position, wherever the window is (issue #487). The
    /// `WINDOW` extents are right, so the screen position is those plus the
    /// root origin of the top-level's X11 client window, found by pid and
    /// title, plus the shadow GTK draws inside that window.
    ///
    /// `Ok(None)` only for sentinel extents, as on the SCREEN path. A read
    /// that fails, and a window origin that cannot be established (the
    /// Wayland window backend, no single matching X11 window), are errors:
    /// the element then has no bounds, as before, but the hidden-reason
    /// climb answers `Unknown` rather than taking "no bounds" for a widget
    /// that is not drawn, and a timeout stays a timeout.
    fn gtk4_screen_extents(&self, aref: &AccessibleRef) -> Result<Option<Rect>> {
        const ATSPI_COORD_TYPE_WINDOW: u32 = 1;
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Component")?;
        let reply = proxy
            .call_method("GetExtents", &(ATSPI_COORD_TYPE_WINDOW,))
            .map_err(|e| {
                if is_timeout(&e) {
                    self.unresponsive_peer(aref, "Component.GetExtents")
                } else {
                    Error::platform(
                        -1,
                        format!(
                            "GetExtents(WINDOW) on {}{} failed: {e}",
                            aref.bus_name, aref.path
                        ),
                    )
                }
            })?;
        let (x, y, w, h): (i32, i32, i32, i32) = reply.body().deserialize().map_err(|e| {
            Error::platform(
                -1,
                format!(
                    "GetExtents(WINDOW) deserialize failed for {}{}: {e}",
                    aref.bus_name, aref.path
                ),
            )
        })?;
        // Sentinel extents carry no position to offset.
        let Some(window_rect) = extents_to_rect(x, y, w, h) else {
            return Ok(None);
        };
        let origin = self.gtk4_window_origin(aref)?;
        gtk4_window_rect_to_screen(window_rect, origin, crate::scale::coordinate_scale())
            .map(Some)
            .ok_or_else(|| {
                Error::platform(
                    -1,
                    format!(
                        "GTK 4 extents ({x}, {y}) of {}{} overflow when offset by the window \
                     origin {origin:?}",
                        aref.bus_name, aref.path
                    ),
                )
            })
    }

    /// Screen position of the X11 client window holding a GTK 4 object, for
    /// turning its WINDOW coordinates into screen ones. An error, saying
    /// why, when the window cannot be identified uniquely.
    fn gtk4_window_origin(&self, aref: &AccessibleRef) -> Result<(i32, i32)> {
        self.gtk4_window_origin_or_reason(aref).map_err(|reason| {
            Error::platform(
                -1,
                format!(
                    "no screen bounds for GTK 4 object {}{}: its window's screen origin is \
                     unknown: {reason}",
                    aref.bus_name, aref.path
                ),
            )
        })
    }

    /// [`Self::gtk4_window_origin`], saying why when there is none.
    fn gtk4_window_origin_or_reason(
        &self,
        aref: &AccessibleRef,
    ) -> std::result::Result<(i32, i32), String> {
        let toplevel = self
            .toplevel_of(aref)
            .ok_or_else(|| "no top-level window above the object".to_string())?;
        let title = match self.get_name(&toplevel) {
            Ok(t) if !t.is_empty() => t,
            Ok(_) => return Err("its top-level window has no title to match".to_string()),
            Err(e) => return Err(format!("reading its top-level window's title: {e}")),
        };
        let pid = self
            .gtk4_pid(&aref.bus_name)
            .ok_or_else(|| format!("no process id for {}", aref.bus_name))?;
        match self.window_manager.x11_client_origin(pid, &title) {
            Ok(Some(origin)) => Ok(origin),
            Ok(None) => Err(format!(
                "no single X11 client window for pid {pid} titled {title:?}"
            )),
            Err(error) => Err(format!(
                "X11 client origin for pid {pid} titled {title:?}: {error}"
            )),
        }
    }

    /// Whether `bus`'s root object lists `org.a11y.atspi.Application` in
    /// its introspection data. An error when the introspection itself
    /// cannot be read, so "unknown" never reads as "absent".
    fn root_exports_application(&self, bus: &str) -> Result<bool> {
        let proxy = self.make_proxy(bus, APP_ROOT_PATH, "org.freedesktop.DBus.Introspectable")?;
        let reply = proxy.call_method("Introspect", &()).map_err(|e| {
            Error::platform(-1, format!("Introspect {APP_ROOT_PATH} on {bus}: {e}"))
        })?;
        let xml: String = reply.body().deserialize().map_err(|e| {
            Error::platform(-1, format!("Introspect {APP_ROOT_PATH} on {bus}: {e}"))
        })?;
        Ok(introspection_lists_interface(
            &xml,
            "org.a11y.atspi.Application",
        ))
    }

    /// The process id behind a GTK 4 application bus, cached per bus.
    fn gtk4_pid(&self, bus: &str) -> Option<u32> {
        if let Some(pid) = self
            .gtk4
            .pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(bus)
        {
            return Some(*pid);
        }
        let pid = self.get_dbus_pid(bus)?;
        self.gtk4
            .pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bus.to_owned(), pid);
        Some(pid)
    }

    /// The top-level window `aref` belongs to: the ancestor whose parent is
    /// the application object. Every object visited on the way is cached,
    /// so siblings and descendants resolve without walking again.
    fn toplevel_of(&self, aref: &AccessibleRef) -> Option<AccessibleRef> {
        let key = |r: &AccessibleRef| format!("{}{}", r.bus_name, r.path);
        let mut visited = Vec::new();
        let mut current = aref.clone();
        let toplevel = loop {
            if let Some(found) = self
                .gtk4
                .toplevels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key(&current))
            {
                break found.clone();
            }
            if current.path == APP_ROOT_PATH {
                return None;
            }
            let parent = self.get_atspi_parent(&current).ok()?;
            visited.push(current.clone());
            match parent {
                Some(p) if p.path == APP_ROOT_PATH => break current,
                Some(p) => current = p,
                None => break current,
            }
        };
        let mut cache = self
            .gtk4
            .toplevels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() + visited.len() > GTK4_TOPLEVEL_CACHE_LIMIT {
            cache.clear();
        }
        for r in visited {
            cache.insert(key(&r), toplevel.clone());
        }
        Some(toplevel)
    }

    /// Get available actions via Action interface, returning both the action list
    /// and a map of each action name to its AT-SPI2 integer index for direct `DoAction(i)`.
    ///
    /// Probes the interface directly rather than relying on the Interfaces property,
    /// which some AT-SPI adapters (e.g. AccessKit) don't expose.
    fn get_actions(&self, aref: &AccessibleRef) -> Result<(Vec<String>, HashMap<String, i32>)> {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Action")?;
        // NOTE: We do NOT add implicit "focus" based on Component interface existence.
        // On GTK4, GrabFocus() often returns false even when Component interface exists,
        // violating design tenet 3 ("if action is listed, calling it must work").
        // Only report "focus" if it's explicitly in the AT-SPI Action interface with a
        // proper index. This ensures focus() will work when reported.
        // Fixes GitHub issue #98.
        read_actions(&proxy).map_err(|e| {
            if is_timeout(&e) {
                self.unresponsive_peer(aref, "Action.NActions/GetName")
            } else {
                Error::platform(
                    -1,
                    format!(
                        "reading the actions of {}{} failed: {e}",
                        aref.bus_name, aref.path
                    ),
                )
            }
        })
    }

    /// `Application.ToolkitName` of the application on `bus`, read for
    /// `purpose` (named in a failure). `Ok(None)` only when the application
    /// does not expose the property; a peer that does not answer is the
    /// unresponsive-peer [`Error::Timeout`], and any other failure an
    /// [`Error::Platform`] naming the bus and the purpose.
    fn read_toolkit_name(&self, bus: &str, purpose: &str) -> Result<Option<String>> {
        let proxy = self.make_proxy(bus, APP_ROOT_PATH, "org.a11y.atspi.Application")?;
        match proxy.get_property::<String>("ToolkitName") {
            Ok(name) => Ok(Some(name)),
            Err(e) if is_property_absent(&e) => Ok(None),
            Err(e) if is_timeout(&e) => Err(self.unresponsive_peer(
                &AccessibleRef {
                    bus_name: bus.to_owned(),
                    path: APP_ROOT_PATH.to_owned(),
                },
                "Application.ToolkitName",
            )),
            Err(e) => Err(Error::platform(
                -1,
                format!("reading Application.ToolkitName of {bus} to {purpose} failed: {e}"),
            )),
        }
    }

    /// Whether the accessible's application identifies itself as GTK via
    /// `org.a11y.atspi.Application.ToolkitName`. An application without the
    /// property is not GTK; a failed read is returned.
    ///
    /// Used to scope the press-fallback heuristic for the
    /// AdwMenuButton/GtkMenuButton wrapper pattern; other toolkits are
    /// unaffected. Note that WebKitGTK also reports "GTK", so the answer is
    /// not a "GtkWidget app" discriminator.
    fn is_gtk_toolkit(&self, aref: &AccessibleRef) -> Result<bool> {
        Ok(self
            .read_toolkit_name(&aref.bus_name, "scope the GTK menu-button press")?
            .is_some_and(|t| t.eq_ignore_ascii_case("GTK")))
    }

    /// Refuse a text write the element's own state rules out, before
    /// calling into the toolkit.
    ///
    /// GTK 3 and others answer an `EditableText` write on a read-only field
    /// with success and change nothing, so the state is the only honest
    /// signal: `READ_ONLY` set, or `EDITABLE` clear, is
    /// [`Error::ActionNotSupported`] for `action`. A state read that fails
    /// is returned as-is rather than read as "writable".
    fn ensure_text_writable(
        &self,
        target: &AccessibleRef,
        element: &ElementData,
        action: &str,
    ) -> Result<()> {
        let bits = self.get_state(target).map(|words| {
            words
                .iter()
                .take(2)
                .enumerate()
                .fold(0u64, |acc, (i, w)| acc | ((*w as u64) << (32 * i)))
        })?;
        if text_writable(bits) {
            Ok(())
        } else {
            Err(Error::action_not_supported(
                action.to_string(),
                element.role,
            ))
        }
    }

    /// The `length` argument for `EditableText.InsertText`, in the unit the
    /// target's toolkit reads it in.
    ///
    /// libatspi documents it in bytes, which is what at-spi2-atk (GTK 3)
    /// hands to `gtk_editable_insert_text`. Qt's adaptor instead resizes the
    /// `QString` to `length`, i.e. UTF-16 code units: a byte count pads
    /// non-ASCII text with NULs and a character count splits a surrogate
    /// pair (issue #493). The toolkit is read from
    /// `Application.ToolkitName`. Only a toolkit that genuinely does not
    /// expose that property (the reply says the property or interface is
    /// unknown) gets libatspi's documented byte count; any other failure to
    /// read it is returned, because guessing bytes for a Qt app is exactly
    /// the corruption this exists to prevent.
    fn insert_text_length(&self, target: &AccessibleRef, text: &str) -> Result<i32> {
        let toolkit = self.read_toolkit_name(&target.bus_name, "size an InsertText")?;
        Ok(insert_text_length_for(toolkit.as_deref(), text))
    }

    /// GTK press-fallback resolver.
    ///
    /// Walks the accessible's descendants (BFS, depth-capped) looking for a
    /// single activatable child that shares the outer widget's name. Returns
    /// the (ref, action_index) pair when exactly one suitable candidate
    /// exists at the shallowest matching depth. Returns `None` when the
    /// subtree contains nothing suitable or multiple equally plausible
    /// candidates — refusing to guess.
    ///
    /// Empirically fixes the `GtkMenuButton` / `AdwMenuButton` wrappers that
    /// ship in every stock GNOME app (Calculator, Text Editor, Logs, Clocks,
    /// Characters, …).
    ///
    /// Every read the walk makes is propagated: a role, name, state, action
    /// or children read that fails would otherwise skip a candidate (or a
    /// whole subtree) and could leave a different, wrong one as the single
    /// match.
    fn find_gtk_press_fallback(
        &self,
        outer: &AccessibleRef,
        outer_name: &str,
    ) -> Result<Option<(AccessibleRef, i32)>> {
        let mut queue: VecDeque<(AccessibleRef, u32)> = VecDeque::new();
        queue.push_back((outer.clone(), 0));
        let mut visited: usize = 0;
        let mut shallowest_depth: Option<u32> = None;
        let mut hits: Vec<(AccessibleRef, i32)> = Vec::new();

        while let Some((node, depth)) = queue.pop_front() {
            // Once we've found the shallowest level with hits, don't look deeper.
            if let Some(best) = shallowest_depth {
                if depth > best {
                    continue;
                }
            }
            if visited > GTK_FALLBACK_MAX_NODES {
                break;
            }

            let role_name = if depth == 0 {
                String::new()
            } else {
                visited += 1;
                self.get_role_name(&node)?.to_lowercase()
            };

            if depth > 0 && is_actionable_atspi_role(&role_name) {
                if let Some(idx) = self.gtk_fallback_pick(&node, outer_name)? {
                    match shallowest_depth {
                        Some(d) if depth < d => {
                            shallowest_depth = Some(depth);
                            hits.clear();
                            hits.push((node.clone(), idx));
                        }
                        Some(d) if depth == d => hits.push((node.clone(), idx)),
                        Some(_) => {}
                        None => {
                            shallowest_depth = Some(depth);
                            hits.push((node.clone(), idx));
                        }
                    }
                }
            }

            // Do not descend into static/decorative roles. Descend through
            // containers and actionable roles alike (actionable roles may
            // themselves wrap an inner actionable — e.g. an AdwSplitButton's
            // primary button inside a toggle-button shell).
            let stop_descending = depth >= GTK_FALLBACK_MAX_DEPTH
                || (depth > 0 && is_never_descend_atspi_role(&role_name));
            if stop_descending {
                continue;
            }
            let children = self.get_atspi_children(&node).map_err(|e| match e {
                // The caller's element is alive: only it may be called stale.
                Error::ElementStale { .. } if depth > 0 => Error::platform(
                    -1,
                    format!(
                        "a widget inside {}{} went away while looking for the one to \
                         press: {e}",
                        outer.bus_name, outer.path
                    ),
                ),
                e => e,
            })?;
            for c in children {
                queue.push_back((c, depth + 1));
            }
        }

        if hits.len() == 1 {
            Ok(hits.pop())
        } else {
            Ok(None)
        }
    }

    /// Per-node filter for `find_gtk_press_fallback`. Returns the AT-SPI
    /// action index to invoke when `aref` is a valid fallback candidate.
    fn gtk_fallback_pick(&self, aref: &AccessibleRef, outer_name: &str) -> Result<Option<i32>> {
        let (_, index_map) = self.get_actions(aref)?;
        let Some(&idx) = index_map.get("press") else {
            return Ok(None);
        };
        if !self.is_showing_visible_sensitive(aref)? {
            return Ok(None);
        }
        // If the outer has a name, require the candidate to share it. Rules
        // out unrelated suffix widgets (e.g. a switch inside an AdwActionRow
        // that happens to expose `click`).
        if !outer_name.is_empty() {
            let inner_name = self.get_name(aref)?;
            if !inner_name.is_empty() && inner_name != outer_name {
                return Ok(None);
            }
        }
        Ok(Some(idx))
    }

    /// True when the accessible's state has SHOWING, VISIBLE, and SENSITIVE
    /// set. ENABLED is deliberately excluded: in GTK4 it reflects "has an
    /// enabled GAction bound", which is false for the exact widgets we
    /// rescue.
    fn is_showing_visible_sensitive(&self, aref: &AccessibleRef) -> Result<bool> {
        let raw = self.get_state(aref)?;
        let bits: u64 = if raw.len() >= 2 {
            (raw[0] as u64) | ((raw[1] as u64) << 32)
        } else if raw.len() == 1 {
            raw[0] as u64
        } else {
            0
        };
        const SENSITIVE: u64 = 1 << 24;
        const SHOWING: u64 = 1 << 25;
        const VISIBLE: u64 = 1 << 30;
        Ok((bits & (SHOWING | VISIBLE | SENSITIVE)) == (SHOWING | VISIBLE | SENSITIVE))
    }

    /// Get value via the Text or Value interface, asking only for the ones
    /// the node reports (see [`Interfaces`] for why an unreported interface
    /// must not be read).
    fn get_value(
        &self,
        aref: &AccessibleRef,
        ifaces: Interfaces,
        reads: &QueryReads,
    ) -> Option<String> {
        // Try Text interface first for text content (text fields, labels, combo boxes).
        // This must come before Value because some AT-SPI adapters (e.g. AccessKit)
        // may expose both interfaces, and Value.CurrentValue returns 0.0 for text elements.
        if ifaces.text {
            let text_value = self.get_text_content(aref);
            if text_value.is_some() {
                return text_value;
            }
        }
        if ifaces.value {
            return self.current_value(aref, reads).map(|v| v.to_string());
        }
        None
    }

    fn current_value(&self, aref: &AccessibleRef, reads: &QueryReads) -> Option<f64> {
        *reads.current.get_or_init(|| {
            self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Value")
                .ok()?
                .get_property::<f64>("CurrentValue")
                .ok()
        })
    }

    /// Read text content via the AT-SPI Text interface.
    fn get_text_content(&self, aref: &AccessibleRef) -> Option<String> {
        let proxy = self
            .make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Text")
            .ok()?;
        // Chromium takes an end of -1 as the whole text, which saves asking for
        // the length. Other toolkits are not known to agree on that.
        let end = match self.cached_toolkit(&aref.bus_name) {
            Some(ApplicationToolkit::Chromium) => -1,
            _ => {
                let count: i32 = proxy.get_property("CharacterCount").ok()?;
                if count <= 0 {
                    return None;
                }
                count
            }
        };
        let reply = proxy.call_method("GetText", &(0i32, end)).ok()?;
        let text: String = reply.body().deserialize().ok()?;
        (!text.is_empty()).then_some(text)
    }

    /// Cache an AccessibleRef of `role` and return its handle (the one it
    /// already has while resident; see [`HandleTable`]).
    fn cache_element(&self, aref: AccessibleRef, role: Role) -> u64 {
        self.handle_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .intern(aref, role)
    }

    /// A [`HandleRegistrar`] minting handles into this provider's caches,
    /// for an event subscription's worker thread.
    pub(crate) fn handle_registrar(&self) -> HandleRegistrar {
        HandleRegistrar {
            handle_cache: Arc::clone(&self.handle_cache),
            action_indices: Arc::clone(&self.action_indices),
        }
    }

    /// Look up a cached AccessibleRef by handle.
    fn get_cached(&self, handle: u64) -> Result<AccessibleRef> {
        self.handle_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .cloned()
            .ok_or(Error::stale(
                xa11y_core::StaleReason::Evicted,
                format!("handle:{}", handle),
            ))
    }

    /// Build an ElementData from an AccessibleRef, caching the ref for later lookup.
    ///
    /// After resolving the role (1-3 sequential D-Bus calls), all remaining
    /// property fetches are independent and run in parallel via rayon::join.
    fn build_element_data(&self, aref: &AccessibleRef, pid: Option<u32>) -> ElementData {
        self.build_element_data_in(aref, pid, &AncestorMemo::default(), None)
    }

    /// [`build_element_data`](Self::build_element_data) sharing `memo` with
    /// the other elements built in the same call, so siblings settling why
    /// they are hidden read their common ancestors once.
    fn build_element_data_in(
        &self,
        aref: &AccessibleRef,
        pid: Option<u32>,
        memo: &AncestorMemo,
        role_number: Option<u32>,
    ) -> ElementData {
        let reads = QueryReads::default();
        if role_number.is_some() {
            let _ = reads.role_number.set(role_number);
        }
        let snapshot = self.read_element_data_in(aref, pid, memo, &reads);
        self.register_snapshot(aref, snapshot)
    }

    fn read_element_data_in(
        &self,
        aref: &AccessibleRef,
        pid: Option<u32>,
        memo: &AncestorMemo,
        reads: &QueryReads,
    ) -> QuerySnapshot {
        // GetInterfaces runs alongside the role reads so it costs no extra
        // latency, and its result gates every Text / Value / Component read
        // below. A failed read gates them all off: like the other per-field
        // reads in this snapshot, an unreadable object degrades to absent
        // fields, and probing the interfaces anyway is exactly the unguarded
        // read issue #465 removed.
        let ((role_name, role_num), ifaces) = join_carrying_deadline(
            || {
                (
                    reads
                        .role_name
                        .get_or_init(|| self.get_role_name(aref).unwrap_or_default())
                        .clone(),
                    reads.number(self, aref).unwrap_or(0),
                )
            },
            || {
                *reads
                    .interfaces
                    .get_or_init(|| self.get_interfaces(aref).unwrap_or_default())
            },
        );
        let coarse_role = self.refine_text_role(role_from_atspi(role_num, &role_name), aref, reads);
        // GTK 3 overloads AT-SPI's `menu` role: both a popup menu container
        // and the MenuItem that opens a submenu report `menu`. The entry is
        // distinguishable by its native activation action (`click`, normalized
        // to `press`); GtkMenu itself has no Action interface. Fetch once here
        // so role refinement and the advertised action list use the same
        // evidence without a second D-Bus round trip.
        let prefetched_menu_actions = if coarse_role == Role::Menu {
            Some(reads.actions.get_or_init(|| self.get_actions(aref)).clone())
        } else {
            None
        };
        // A failed read refines with no evidence (the role stays `Menu`); the
        // failure itself is logged with the action list below.
        let role = refine_menu_role(
            coarse_role,
            match &prefetched_menu_actions {
                Some(Ok((actions, _))) => actions.as_slice(),
                Some(Err(_)) | None => &[],
            },
        );

        // Decided before anything that could read the contents.
        let content_withheld =
            xa11y_core::withhold_protected_content() && may_be_password_role(&role_name, role_num);

        // Fetch all independent properties in parallel.
        // Left tree: (name+value, (description, table metadata))
        // Right tree: ((states, bounds), (actions, numeric_values))
        let (
            ((mut name, value), (description, meta)),
            (
                ((states, state_bits, state_read_ok), bounds_read),
                (actions_read, (numeric_value, min_value, max_value)),
            ),
        ) = join_carrying_deadline(
            || {
                join_carrying_deadline(
                    || {
                        let name = reads
                            .name
                            .get_or_init(|| self.get_name(aref).ok().filter(|s| !s.is_empty()))
                            .clone();
                        let value = if role_has_value(role) && !content_withheld {
                            self.query_value(aref, reads).map(str::to_owned)
                        } else {
                            None
                        };
                        (name, value)
                    },
                    || {
                        // Table, cell and collection metadata, gated on the
                        // interfaces read above so a node without them costs
                        // nothing (see `rich`). It runs here, beside the
                        // other reads, because a table dump pays it once per
                        // cell (issue #650).
                        (
                            reads
                                .description
                                .get_or_init(|| {
                                    self.get_description(aref).ok().filter(|s| !s.is_empty())
                                })
                                .clone(),
                            self.read_table_metadata(aref, role, role_num, &role_name, ifaces),
                        )
                    },
                )
            },
            || {
                join_carrying_deadline(
                    || {
                        join_carrying_deadline(
                            || {
                                self.parse_states_with_bits(
                                    aref,
                                    reads,
                                    role,
                                    is_password_role(&role_name, role_num),
                                )
                            },
                            || {
                                if role != Role::Application {
                                    self.read_extents(aref, ifaces)
                                } else {
                                    Ok(None)
                                }
                            },
                        )
                    },
                    || {
                        join_carrying_deadline(
                            || {
                                if let Some(actions) = prefetched_menu_actions {
                                    actions
                                } else if role_has_actions(role) {
                                    reads.actions.get_or_init(|| self.get_actions(aref)).clone()
                                } else {
                                    Ok((vec![], HashMap::new()))
                                }
                            },
                            || {
                                if ifaces.value
                                    && matches!(
                                        role,
                                        Role::Slider
                                            | Role::ProgressBar
                                            | Role::ScrollBar
                                            | Role::SpinButton
                                    )
                                {
                                    if let Ok(proxy) = self.make_proxy(
                                        &aref.bus_name,
                                        &aref.path,
                                        "org.a11y.atspi.Value",
                                    ) {
                                        (
                                            self.current_value(aref, reads),
                                            proxy.get_property::<f64>("MinimumValue").ok(),
                                            proxy.get_property::<f64>("MaximumValue").ok(),
                                        )
                                    } else {
                                        (None, None, None)
                                    }
                                } else {
                                    (None, None, None)
                                }
                            },
                        )
                    },
                )
            },
        );

        // Like the other per-field reads, a failed action read leaves the
        // list empty, but it is logged, and the handle's stored `DoAction`
        // indices are left as they were: an empty map stored here would
        // clear them, and a held handle's `press` would fail
        // `ActionNotSupported` because one read failed.
        let (mut actions, action_index_map) = match actions_read {
            Ok((actions, indices)) => (actions, Some(indices)),
            Err(e) => {
                log::debug!("actions of {}{} unread: {e}", aref.bus_name, aref.path);
                (Vec::new(), None)
            }
        };

        // EditableText takes a value, so advertise it without giving it a
        // DoAction index. GTK also exposes the interface on read-only fields.
        if matches!(role, Role::TextField | Role::TextArea)
            && ifaces.editable_text
            && text_writable(state_bits)
            && !actions.iter().any(|a| a == "set_value")
        {
            actions.push("set_value".into());
        }

        // For label/static text elements, AT-SPI may put content in the Text
        // interface (returned as value) rather than the Name property.
        if name.is_none() && role == Role::StaticText {
            if let Some(ref v) = value {
                name = Some(v.clone());
            }
        }

        // `activate` is deliberately not advertised from AT-SPI alone. A real
        // native window backend may add it below after proving identity and
        // checking capabilities. The AT-SPI-only path is Component.GrabFocus
        // on the top-level frame, and Windows/macOS advertise theirs unconditionally,
        // but the AT-SPI adapters disagree about implementing a *frame*
        // GrabFocus: the GTK widget adapter answers true, while Chromium
        // (Electron), WebKitGTK (Tauri — whose bridge reports itself as
        // ToolkitName "GTK", so even a toolkit gate cannot separate it from
        // the GTK widget app) and Qt answer false. No interface or toolkit
        // probe discriminates them, and a snapshot-side GrabFocus probe
        // would activate windows as a side effect. Advertising anyway would
        // promise an action the call then declines — the false-promise shape
        // the integration suites exist to catch (round-4 CI: it failed the
        // activate suites on electron, tauri and qt; only the GTK cell passed).
        // The action stays callable on every toolkit, and the call reports a
        // D-Bus NotSupported error as ActionNotSupported and a `false` reply
        // as the refusal it is, an `Error::Platform` (tenet 3; tenet 1 — no
        // silent fallback — is why there is no substitute mechanism to
        // advertise instead).

        let raw = {
            let raw_role = if role_name.is_empty() {
                format!("role_num:{}", role_num)
            } else {
                role_name
            };
            let mut raw = HashMap::new();
            raw.insert("atspi_role".into(), serde_json::Value::String(raw_role));
            raw.insert(
                "bus_name".into(),
                serde_json::Value::String(aref.bus_name.clone()),
            );
            raw.insert(
                "object_path".into(),
                serde_json::Value::String(aref.path.clone()),
            );
            // Preserve unstripped originals so callers who need bidi marks can
            // recover them after the strip below.
            if let Some(ref n) = name {
                raw.insert("atspi_name".into(), serde_json::Value::String(n.clone()));
            }
            if let Some(ref v) = value {
                raw.insert("atspi_value".into(), serde_json::Value::String(v.clone()));
            }
            if let Some(ref d) = description {
                raw.insert(
                    "atspi_description".into(),
                    serde_json::Value::String(d.clone()),
                );
            }
            if let Some(ref p) = meta.placeholder {
                raw.insert(
                    "atspi_placeholder".into(),
                    serde_json::Value::String(p.clone()),
                );
            }
            // DEFUNCT (bit 6) marks a dead accessible — the object was
            // destroyed provider-side but a reference still resolves. It has
            // no cross-platform StateSet field, but it's the key diagnostic
            // for stale-reference bugs (e.g. a churning WebKit tree), so
            // surface it whenever set.
            if (state_bits & (1 << 6)) != 0 {
                raw.insert("atspi_defunct".into(), serde_json::Value::Bool(true));
            }
            raw
        };

        // Strip Unicode bidi format controls. RTL apps on Linux embed LRM/RLM
        // marks into reported strings; the originals are preserved in `raw`.
        let name = xa11y_core::text::strip_bidi_opt(name);
        let value = xa11y_core::text::strip_bidi_opt(value);
        let description = xa11y_core::text::strip_bidi_opt(description);
        let placeholder = xa11y_core::text::strip_bidi_opt(meta.placeholder.clone());

        let bounds = match &bounds_read {
            Ok(bounds) => *bounds,
            Err(e) => {
                log::debug!("bounds of {}{} unread: {e}", aref.bus_name, aref.path);
                None
            }
        };
        let mut states = states;
        states.content_withheld = content_withheld;
        states.hidden_reason = match states.hidden_reason {
            // The element's own state read failed: nothing to refine.
            reason if !state_read_ok => reason,
            // VISIBLE without SHOWING: the answer is above it.
            Some(HiddenReason::Unknown) => {
                Some(self.ancestor_hidden_reason(aref, &bounds_read, memo))
            }
            // VISIBLE cleared, which is also how a Qt item view reports a
            // row scrolled out of it. Only item cells take this path: a
            // hidden widget (a GTK 3 list box child with a stale
            // allocation, say) is hidden by its toolkit wherever it lies.
            Some(HiddenReason::NotShowing)
                if state_bits & ATSPI_VISIBLE == 0 && is_item_cell_role(role_num) =>
            {
                Some(self.item_view_hidden_reason(aref, &bounds_read, memo))
            }
            reason => reason,
        };

        let data = ElementParts {
            heading_level: meta.semantics.heading_level,
            landmark_type: meta.semantics.landmark_type,
            web_role: meta.semantics.web_role,
            link_url: meta.link_url,
            live_region: meta.semantics.live_region,
            role,
            name,
            value,
            description,
            placeholder,
            bounds,
            actions,
            states,
            numeric_value,
            min_value,
            max_value,
            table: meta.table,
            cell: meta.cell,
            table_row: meta.table_row,
            collection: meta.collection,
            stable_id: Some(aref.path.clone()),
            pid,
            raw,
            handle: 0,
        }
        .into();

        QuerySnapshot {
            data,
            action_indices: action_index_map,
        }
    }

    fn register_snapshot(&self, aref: &AccessibleRef, snapshot: QuerySnapshot) -> ElementData {
        let QuerySnapshot {
            mut data,
            action_indices,
        } = snapshot;
        data.handle = self.cache_element(aref.clone(), data.role);
        if let Some(indices) = action_indices {
            store_action_indices(&self.action_indices, data.handle, indices);
        }
        if matches!(data.role, Role::Window | Role::Dialog) && self.is_top_level_window_ref(aref) {
            let facts = self.window_manager.facts(&data);
            if facts.bounds.is_some() {
                data.bounds = facts.bounds;
            }
            for action in &facts.actions {
                if !data.actions.iter().any(|existing| existing == action) {
                    data.actions.push((*action).to_string());
                }
            }
            if facts.minimized.is_some() {
                data.states.minimized = facts.minimized;
            }
            if facts.maximized.is_some() {
                data.states.maximized = facts.maximized;
            }
            if facts.fullscreen.is_some() {
                data.states.fullscreen = facts.fullscreen;
            }
            if let Some(backend) = facts.backend {
                data.raw.insert(
                    "window_backend".to_string(),
                    serde_json::Value::String(backend.to_string()),
                );
            }
            if let Some(version) = facts.protocol_version {
                data.raw.insert(
                    "window_protocol_version".to_string(),
                    serde_json::Value::Number(version.into()),
                );
            }
            let capabilities = [
                "activate",
                "minimize",
                "maximize",
                "enter_fullscreen",
                "restore",
                "close",
                "move_to",
                "resize_to",
            ]
            .into_iter()
            .map(|action| {
                let status = if facts.backend.is_none() {
                    "unknown"
                } else if facts.actions.contains(&action) {
                    "supported"
                } else {
                    "unsupported"
                };
                (
                    action.to_string(),
                    serde_json::Value::String(status.to_string()),
                )
            })
            .collect();
            data.raw.insert(
                "window_capabilities".to_string(),
                serde_json::Value::Object(capabilities),
            );
        }

        data
    }

    /// Why an object that is `VISIBLE` but not `SHOWING` is not drawn.
    ///
    /// Such an object would be drawn if its ancestors were, so the answer
    /// is above it. Climb to the first ancestor that is drawn (or minimized):
    ///
    /// - a minimized (`ICONIFIED`) frame on the way: `WindowMinimized`;
    /// - a drawn ancestor whose extents the object lies entirely outside,
    ///   with a scrolling container (see [`is_scrolling_container_role`])
    ///   among the ancestors climbed, the drawn one included: `ScrolledOut`.
    ///   That is an item scrolled out of a list or a scrolled window (GTK 3
    ///   tree views clear `SHOWING` on exactly those). Geometry alone is not
    ///   enough: a control laid out beyond a container that only clips it
    ///   is not scrolled anywhere;
    /// - anything else with no read failing: `NotShowing` (a collapsed
    ///   panel, an inactive tab page, no drawn ancestor at all).
    ///
    /// It runs only for hidden objects, so a tree of visible ones pays
    /// nothing. Any read on the way that fails, the object's own bounds
    /// included, returns `Unknown` rather than a guess; an object without a
    /// Component, or with sentinel extents, has no bounds to compare and is
    /// `NotShowing`.
    fn ancestor_hidden_reason(
        &self,
        aref: &AccessibleRef,
        bounds: &Result<Option<Rect>>,
        memo: &AncestorMemo,
    ) -> HiddenReason {
        let mut current = match self.get_atspi_parent(aref) {
            Ok(Some(parent)) => parent,
            Ok(None) => return HiddenReason::NotShowing,
            Err(_) => return HiddenReason::Unknown,
        };
        let mut scrolling = false;
        for _ in 0..HIDDEN_REASON_MAX_WALK {
            let Some(facts) = self.ancestor_facts(&current, memo) else {
                return HiddenReason::Unknown;
            };
            if facts.iconified {
                return HiddenReason::WindowMinimized;
            }
            scrolling |= facts.scrolling;
            if facts.drawn {
                return clipped_reason(bounds, facts.extents.as_ref(), scrolling);
            }
            match facts.parent {
                Some(parent) => current = parent,
                None => return HiddenReason::NotShowing,
            }
        }
        HiddenReason::Unknown
    }

    /// Why an object whose toolkit cleared `VISIBLE` is not drawn.
    ///
    /// Usually because its toolkit hid it (`NotShowing`), but Qt item views
    /// also clear `VISIBLE`, not just `SHOWING`, on a row or cell outside the
    /// view's viewport (`QAccessibleTableCell::state` marks it `invisible`).
    /// So an item cell ([`is_item_cell_role`], checked by the caller) whose
    /// parent is a drawn scrolling container, and which lies entirely
    /// outside that parent's extents, is `ScrolledOut`. Only the parent is
    /// consulted: a cell further down is hidden by its toolkit whatever
    /// scrolls above it. Read failures are `Unknown`, as in
    /// [`ancestor_hidden_reason`](Self::ancestor_hidden_reason).
    fn item_view_hidden_reason(
        &self,
        aref: &AccessibleRef,
        bounds: &Result<Option<Rect>>,
        memo: &AncestorMemo,
    ) -> HiddenReason {
        match bounds {
            // A hidden widget usually reports sentinel extents: nothing to
            // compare, and no reason to read its parent.
            Ok(None) => return HiddenReason::NotShowing,
            Err(_) => return HiddenReason::Unknown,
            Ok(Some(_)) => {}
        }
        let parent = match self.get_atspi_parent(aref) {
            Ok(Some(parent)) => parent,
            Ok(None) => return HiddenReason::NotShowing,
            Err(_) => return HiddenReason::Unknown,
        };
        match self.ancestor_facts(&parent, memo) {
            None => HiddenReason::Unknown,
            Some(facts) if facts.drawn && !facts.iconified => {
                clipped_reason(bounds, facts.extents.as_ref(), facts.scrolling)
            }
            Some(_) => HiddenReason::NotShowing,
        }
    }

    /// What the hidden-reason climb needs from one ancestor, from `memo` when
    /// an element built earlier in the same call already asked. `None` when
    /// a read failed, which the callers answer with `Unknown`: the error
    /// itself is not reported, because an unreadable property in a snapshot
    /// degrades to absent and `Unknown` is the reason's "absent".
    fn ancestor_facts(&self, aref: &AccessibleRef, memo: &AncestorMemo) -> Option<AncestorFacts> {
        // Publish the cell under the map lock, then release it before IPC.
        let cell = memo
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(aref.clone())
            .or_default()
            .clone();
        cell.get_or_init(|| self.read_ancestor_facts(aref).ok())
            .clone()
    }

    fn read_ancestor_facts(&self, aref: &AccessibleRef) -> Result<AncestorFacts> {
        let (bits, read_ok) = self.state_bits(aref);
        if !read_ok {
            return Err(Error::platform(
                -1,
                format!("GetState on {}{} failed", aref.bus_name, aref.path),
            ));
        }
        let iconified = bits & ATSPI_ICONIFIED != 0;
        let drawn = atspi_visible(bits);
        let scrolling = is_scrolling_container_role(self.get_role_number(aref)?);
        let extents = if drawn && !iconified {
            let ifaces = self.get_interfaces(aref)?;
            self.read_extents(aref, ifaces)?
        } else {
            None
        };
        let parent = if drawn || iconified {
            None
        } else {
            self.get_atspi_parent(aref)?
        };
        Ok(AncestorFacts {
            iconified,
            drawn,
            scrolling,
            extents,
            parent,
        })
    }

    /// Get the AT-SPI parent of an accessible ref: `None` for a top-level
    /// object (the null reference, or the registry or application root).
    fn get_atspi_parent(&self, aref: &AccessibleRef) -> Result<Option<AccessibleRef>> {
        let parent = self.read_parent_ref(aref)?;
        if parent.is_null() {
            return Ok(None);
        }
        // If the parent is the registry root, this is a top-level app — no parent
        if parent.path == "/org/a11y/atspi/accessible/root" {
            return Ok(None);
        }
        Ok(Some(parent))
    }

    /// The raw `Parent` reference of an accessible, unmapped: the null
    /// reference and the roots come back as they are, which
    /// [`Self::ensure_attached`] needs to tell apart.
    fn read_parent_ref(&self, aref: &AccessibleRef) -> Result<AccessibleRef> {
        // Read the Parent property via the D-Bus Properties interface.
        let proxy = self.make_proxy(
            &aref.bus_name,
            &aref.path,
            "org.freedesktop.DBus.Properties",
        )?;
        let reply = proxy
            .call_method("Get", &("org.a11y.atspi.Accessible", "Parent"))
            .map_err(|e| {
                // `Parent` is a mandatory property of every AT-SPI accessible,
                // so a reply saying the member is absent is the object being
                // gone, not a bridge that skipped it: zbus answers a destroyed
                // object with `UnknownObject`, and GDBus (GTK 4) with
                // `UnknownMethod` "Object does not exist at path". Stale,
                // like `children_call_error`; every other failure stays one.
                if is_absent_member(&e) {
                    Error::stale(
                        xa11y_core::StaleReason::Removed,
                        format!("{}{}", aref.bus_name, aref.path),
                    )
                } else if is_timeout(&e) {
                    self.unresponsive_peer(aref, "Accessible.Parent")
                } else {
                    Error::platform(
                        -1,
                        format!(
                            "Get Parent property of {}{} failed: {e}",
                            aref.bus_name, aref.path
                        ),
                    )
                }
            })?;
        // The reply is a Variant containing (so) — a struct of (bus_name, object_path)
        let variant: zbus::zvariant::OwnedValue = reply.body().deserialize().map_err(|e| {
            Error::platform(-1, format!("Parent deserialize variant failed: {}", e))
        })?;
        let (bus, path): (String, zbus::zvariant::OwnedObjectPath) =
            zbus::zvariant::Value::from(variant).try_into().map_err(
                |e: zbus::zvariant::Error| {
                    Error::platform(-1, format!("Parent deserialize struct failed: {}", e))
                },
            )?;
        Ok(AccessibleRef {
            bus_name: bus,
            path: path.as_str().to_string(),
        })
    }

    /// Fetch an accessible's AT-SPI2 state bitfield as a single `u64`.
    ///
    /// AT-SPI2 returns states as two `u32`s (low/high words); collapse them
    /// into one mask so callers can test bit positions directly.
    ///
    /// The `bool` reports whether `GetState` itself succeeded. A failed read
    /// is not "all states false": window-state optionals (`minimized`) must
    /// stay unknown rather than guess `false` (tenet 1), just as the rest of
    /// the window contract treats an unread state as `None`.
    fn state_bits(&self, aref: &AccessibleRef) -> (u64, bool) {
        match self.get_state(aref) {
            Ok(state_bits) if state_bits.len() >= 2 => (
                (state_bits[0] as u64) | ((state_bits[1] as u64) << 32),
                true,
            ),
            Ok(state_bits) if state_bits.len() == 1 => (state_bits[0] as u64, true),
            Ok(_) => (0, true),
            Err(_) => (0, false),
        }
    }

    /// Read and decode AT-SPI state, preserving its bits and read status.
    fn parse_states_with_bits(
        &self,
        aref: &AccessibleRef,
        reads: &QueryReads,
        role: Role,
        password: bool,
    ) -> (StateSet, u64, bool) {
        let (bits, state_read_ok) = *reads.state_bits.get_or_init(|| self.state_bits(aref));
        (
            Self::decode_states(bits, state_read_ok, role, password),
            bits,
            state_read_ok,
        )
    }

    fn decode_states(bits: u64, state_read_ok: bool, role: Role, password: bool) -> StateSet {
        // AT-SPI2 state bit positions: each is `1 << ordinal` of the
        // `AtspiStateType` enum in at-spi2-core's `atspi/atspi-constants.h`
        // (ICONIFIED=15, MODAL=16, SELECTED=23, VISIBLE=30, ...). Kept in
        // sync with `states_from_bits` in events.rs.
        const ACTIVE: u64 = 1 << 1;
        const BUSY: u64 = 1 << 3;
        const EDITABLE: u64 = 1 << 7;
        const ENABLED: u64 = 1 << 8;
        const EXPANDABLE: u64 = 1 << 9;
        const EXPANDED: u64 = 1 << 10;
        const FOCUSABLE: u64 = 1 << 11;
        const FOCUSED: u64 = 1 << 12;
        const ICONIFIED: u64 = 1 << 15;
        const MODAL: u64 = 1 << 16;
        const SELECTED: u64 = 1 << 23;
        const SENSITIVE: u64 = 1 << 24;
        const REQUIRED: u64 = 1 << 33;

        let enabled = (bits & ENABLED) != 0 || (bits & SENSITIVE) != 0;
        let visible = atspi_visible(bits);

        let checked = checked_from_bits(bits, role);

        let expanded = if (bits & EXPANDABLE) != 0 {
            Some((bits & EXPANDED) != 0)
        } else {
            None
        };

        StateParts {
            enabled,
            visible,
            // An unread state set is not one read as empty: its zero bits
            // would say not_showing, a guess.
            hidden_reason: if state_read_ok {
                hidden_reason_from_bits(bits)
            } else {
                Some(HiddenReason::Unknown)
            },
            focused: (bits & FOCUSED) != 0,
            // AT-SPI `ACTIVE` marks the foreground window/frame (see
            // `focused_app`, which relies on the same bit).
            active: (bits & ACTIVE) != 0,
            // Core tags the foreground application; no backend sets it.
            foreground: false,
            checked,
            selected: (bits & SELECTED) != 0,
            expanded,
            editable: (bits & EDITABLE) != 0,
            focusable: (bits & FOCUSABLE) != 0,
            modal: (bits & MODAL) != 0,
            required: (bits & REQUIRED) != 0,
            busy: (bits & BUSY) != 0,
            // `ICONIFIED` is AT-SPI's minimized state, reported on window
            // frames. Maximized/fullscreen are not reported by AT-SPI at all
            // (no state bit), so they stay `None` — unknown, not guessed
            // `false` (tenet 1). macOS reads the fullscreen state from
            // AXFullScreen, but no platform can raise a
            // StateChanged{fullscreen} event: the AX API has no fullscreen
            // notification and UIA has no fullscreen state either. A failed
            // `GetState` must likewise leave `minimized` unknown — an unread
            // state is not a state that was read as absent.
            minimized: if matches!(role, Role::Window | Role::Dialog) {
                if state_read_ok {
                    Some((bits & ICONIFIED) != 0)
                } else {
                    None
                }
            } else {
                None
            },
            maximized: None,
            fullscreen: None,
            password,
            // The snapshot sets it, where it decides whether to read the value.
            content_withheld: false,
        }
        .into()
    }

    /// Find an application by PID.
    ///
    /// Used by `subscribe` to resolve the target app's D-Bus sender name so
    /// signal match rules can be scoped to it.
    pub(crate) fn find_apps_by_pid(&self, pid: u32) -> Result<Vec<AccessibleRef>> {
        let mut matches = Vec::new();
        let registry = AccessibleRef {
            bus_name: "org.a11y.atspi.Registry".to_string(),
            path: "/org/a11y/atspi/accessible/root".to_string(),
        };
        let children = self.get_atspi_children(&registry)?;

        for child in &children {
            if child.path == "/org/a11y/atspi/null" {
                continue;
            }
            // Use the same identity as app_by_pid. Application.Id can be
            // a registry index and must never override a known connection PID.
            if self.get_app_pid(child) == Some(pid) {
                matches.push(child.clone());
            }
        }

        Ok(matches)
    }

    /// Get PID via D-Bus GetConnectionUnixProcessID.
    fn get_dbus_pid(&self, bus_name: &str) -> Option<u32> {
        let proxy = self
            .make_proxy(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
            )
            .ok()?;
        let reply = proxy
            .call_method("GetConnectionUnixProcessID", &(bus_name,))
            .ok()?;
        let pid: u32 = reply.body().deserialize().ok()?;
        if pid > 0 {
            Some(pid)
        } else {
            None
        }
    }

    /// Fail with [`Error::ElementStale`] when `aref` is no longer attached to
    /// its parent.
    ///
    /// GTK 3 keeps a destroyed widget's accessible answering D-Bus calls for
    /// roughly 15–20 s, and `DoAction` on it returns `true` without doing
    /// anything (issue #491). Its parent stops counting it at once, so that is
    /// the check, at constant cost whatever the number of siblings:
    /// `GetIndexInParent`, then the parent's `GetChildAtIndex` at that index
    /// must be this object, within a few tries. A parent that `MANAGES_DESCENDANTS` (large tables
    /// and tree views) does not keep its children as live objects, so there
    /// only the object's own `DEFUNCT` state is consulted.
    ///
    /// Where there is nothing to cross-check, the object's own state
    /// decides: `DEFUNCT` or an empty state set is stale, any other state set
    /// is live. That covers two shapes:
    ///
    /// - an index of -1, which Qt reports for live popups;
    /// - a *null* parent. GTK 3 reports one for a destroyed widget, window
    ///   included (issue #586), together with an empty state set, so the
    ///   state read still catches it. It is also the valid AT-SPI shape of a
    ///   top-level object on some adapters (`ensure_top_level_window_target`
    ///   accepts it), so a null parent alone is not removal.
    ///
    /// The application object itself (`APP_ROOT_PATH` on the application's
    /// bus) is never detached from anything, and some adapters answer its
    /// `Parent` with the null reference rather than the registry, so it
    /// passes without a parent read; an application that has gone fails the
    /// call that follows. A top-level object whose parent is a root (a
    /// window under the application root, an application under the registry
    /// root) passes too. An object or parent that is already gone is stale;
    /// any other failure is returned.
    ///
    /// Every Linux path that acts on an element runs this first: `DoAction`,
    /// `GrabFocus` (`focus`, `activate`), `Value` writes, `EditableText`
    /// writes, `Text.SetSelection` and `Component.ScrollTo`.
    ///
    /// A sibling added, removed or moved during the check shifts the index,
    /// and a move changes the parent, so a live object can miss its own slot.
    /// A detached one misses every time, so only repeated misses count: a
    /// caller that holds this one element (`Element::locator`) cannot
    /// re-resolve it after a wrong answer.
    fn ensure_attached(&self, aref: &AccessibleRef) -> Result<()> {
        const ATTACH_ATTEMPTS: usize = 3;
        for _ in 1..ATTACH_ATTEMPTS {
            if self.attachment_miss(aref)?.is_none() {
                return Ok(());
            }
        }
        self.attachment_miss(aref)?.map_or(Ok(()), Err)
    }

    /// One pass of [`Self::ensure_attached`]: `None` when `aref` is attached,
    /// `Some` with the error to report when it missed its slot and another
    /// pass may find it, and `Err` when the answer is already final.
    fn attachment_miss(&self, aref: &AccessibleRef) -> Result<Option<Error>> {
        const DEFUNCT: u64 = 1 << 6;
        const MANAGES_DESCENDANTS: u64 = 1 << 31;
        let stale = || {
            Error::stale(
                xa11y_core::StaleReason::Removed,
                format!("{}{}", aref.bus_name, aref.path),
            )
        };
        // No parent or index to cross-check against: the object's own state
        // decides. A removed object is `DEFUNCT`, or reports the empty state
        // set GTK 3 gives a destroyed widget.
        let own_state_decides = || match self.scan_state_bits(aref)? {
            Some(bits) if bits != 0 && bits & DEFUNCT == 0 => Ok(None),
            _ => Err(stale()),
        };
        if aref.path == APP_ROOT_PATH {
            return Ok(None);
        }
        let parent = match self.read_parent_ref(aref) {
            Ok(parent) => parent,
            Err(Error::ElementStale { .. }) => return Err(stale()),
            Err(e) => return Err(e),
        };
        if parent.is_null() {
            return own_state_decides();
        }
        if parent.path == APP_ROOT_PATH {
            return Ok(None);
        }
        let Some(parent_state) = self.scan_state_bits(&parent)? else {
            return Ok(Some(stale()));
        };
        if parent_state & MANAGES_DESCENDANTS != 0 {
            return match self.scan_state_bits(aref)? {
                Some(bits) if bits & DEFUNCT == 0 => Ok(None),
                _ => Err(stale()),
            };
        }
        let Some(index) = self.attach_call::<i32>(aref, "GetIndexInParent", ())? else {
            return Err(stale());
        };
        if index < 0 {
            // Live objects report -1 on some toolkits (Qt's popup menus and
            // their items), so -1 alone is not removal.
            return own_state_decides();
        }
        match self.attach_call::<(String, zbus::zvariant::OwnedObjectPath)>(
            &parent,
            "GetChildAtIndex",
            (index,),
        ) {
            Ok(Some((bus, path))) if bus == aref.bus_name && path.as_str() == aref.path => Ok(None),
            Ok(_) => Ok(Some(stale())),
            // GTK 4 answers an index past the last child with an error.
            Err(e @ Error::Platform { .. }) => Ok(Some(e)),
            Err(e) => Err(e),
        }
    }

    /// The top-level windows of `app` that report `ACTIVE`, counting every
    /// window read into `examined`. Empty when the application left the bus
    /// mid-scan or its root has no children to give; one that does not
    /// answer is an error naming it, since skipping it would report "nothing
    /// focused" when the hung app may be exactly the one in the foreground.
    fn active_windows(
        &self,
        app: &AccessibleRef,
        examined: &mut usize,
    ) -> Result<Vec<AccessibleRef>> {
        // AtspiStateType::ACTIVE = 1 → bit position 1.
        const ACTIVE: u64 = 1 << 1;
        let Some(windows) = self.scan_children(app)? else {
            return Ok(Vec::new());
        };
        let mut active = Vec::new();
        for w in windows
            .into_iter()
            .filter(|w| w.path != "/org/a11y/atspi/null")
        {
            *examined += 1;
            if self
                .scan_state_bits(&w)?
                .is_some_and(|bits| bits & ACTIVE != 0)
            {
                active.push(w);
            }
        }
        Ok(active)
    }

    /// The foreground application's data, named by its `Name`; `None` when
    /// it left the bus after its windows were read.
    fn foreground_app_data(
        &self,
        app: &AccessibleRef,
        pid: Option<u32>,
    ) -> Result<Option<ElementData>> {
        let Some(name) = self.read_app_name(app)? else {
            return Ok(None);
        };
        let pid = pid.or_else(|| self.get_app_pid(app));
        let mut data = self.build_element_data(app, pid);
        if !name.is_empty() {
            data.name = Some(name);
        }
        Ok(Some(data))
    }

    /// One `org.a11y.atspi.Accessible` call for [`Self::ensure_attached`]:
    /// `Ok(None)` when the object or its peer is gone (the member is
    /// mandatory, so absence means the object is), a `Timeout` naming the app
    /// when it does not answer, and every other failure as an error.
    fn attach_call<R>(
        &self,
        aref: &AccessibleRef,
        method: &str,
        args: impl zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    ) -> Result<Option<R>>
    where
        R: for<'d> zbus::export::serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = match proxy.call_method(method, &args) {
            Ok(reply) => reply,
            Err(e) if is_gone(&proxy, &e) => return Ok(None),
            Err(e) if is_timeout(&e) => {
                return Err(self.unresponsive_peer(aref, &format!("Accessible.{method}")))
            }
            Err(e) => {
                return Err(Error::platform(
                    -1,
                    format!("{method} on {}{} failed: {e}", aref.bus_name, aref.path),
                ))
            }
        };
        reply.body().deserialize::<R>().map(Some).map_err(|e| {
            Error::platform(
                -1,
                format!(
                    "{method} reply from {}{} did not decode: {e}",
                    aref.bus_name, aref.path
                ),
            )
        })
    }

    /// The stale error for an object that stopped answering: its process
    /// exited when its bus name has no owner (a unique name is never reused
    /// within one bus lifetime), otherwise the object was removed.
    fn gone(&self, aref: &AccessibleRef, subject: String) -> Error {
        let has_owner = self
            .make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")
            .and_then(|proxy| {
                proxy.destination_has_owner().map_err(|e| {
                    Error::platform(-1, format!("NameHasOwner({}) failed: {e}", aref.bus_name))
                })
            });
        match has_owner {
            Ok(false) => Error::stale(xa11y_core::StaleReason::ProcessExited, subject),
            Ok(true) => Error::stale(xa11y_core::StaleReason::Removed, subject),
            Err(e) => e,
        }
    }

    /// [`Provider::revalidate`] for AT-SPI: the object answers, is still
    /// attached to its parent (GTK 3 keeps destroyed widgets answering, issue
    /// #491), and reports the role it was captured with.
    fn revalidate_atspi(&self, element: &ElementData) -> Result<()> {
        let aref = self.get_cached(element.handle)?;
        let subject = xa11y_core::error::stale_subject(element);
        // Every AT-SPI object answers GetRole, so it doubles as the
        // existence check.
        let Some(role_num) = self.attach_call::<u32>(&aref, "GetRole", ())? else {
            return Err(self.gone(&aref, subject));
        };
        match self.ensure_attached(&aref) {
            Ok(()) => {}
            Err(Error::ElementStale { .. }) => {
                return Err(Error::stale(xa11y_core::StaleReason::Removed, subject))
            }
            Err(e) => return Err(e),
        }
        // The guard compares the raw role read the same way the snapshot
        // read it (`atspi_role`: the role name, or `role_num:N` when the
        // toolkit has no GetRoleName), so it cannot disagree with a mapping
        // refinement. Partial data with no raw role carries nothing to
        // compare.
        let Some(serde_json::Value::String(captured)) = element.raw.get("atspi_role") else {
            return Ok(());
        };
        let live = match captured.strip_prefix("role_num:") {
            Some(_) => format!("role_num:{role_num}"),
            None => match self.attach_call::<String>(&aref, "GetRoleName", ())? {
                Some(name) if !name.is_empty() => name,
                Some(_) => format!("role_num:{role_num}"),
                None => return Err(self.gone(&aref, subject)),
            },
        };
        if &live == captured {
            Ok(())
        } else {
            Err(Error::stale(
                xa11y_core::StaleReason::IdentityChanged,
                format!(
                    "{subject}; {}{} now reports role {live}",
                    aref.bus_name, aref.path
                ),
            ))
        }
    }

    /// [`Provider::relations`] over `GetRelationSet`, which returns every
    /// relation in one call; the requested kinds are picked out of it.
    fn relations_atspi(
        &self,
        element: &ElementData,
        kinds: &[RelationKind],
    ) -> Result<Vec<(RelationKind, Vec<ElementData>)>> {
        // Refuse an unsupported kind before any IPC, naming it (tenet 6).
        let codes: Vec<(RelationKind, u32)> = kinds
            .iter()
            .map(|k| {
                atspi_relation_code(*k).map(|c| (*k, c)).ok_or_else(|| {
                    Error::unsupported(format!(
                        "relation {k} on AT-SPI: {}",
                        match k {
                            RelationKind::Owns =>
                                "AT-SPI rebuilds the tree for aria-owns, so \
                                                   owned elements are children",
                            _ =>
                                "AT-SPI reports controls and flows-to separately; ask for \
                                  controls or flows_to",
                        }
                    ))
                })
            })
            .collect::<Result<_>>()?;
        let aref = self.get_cached(element.handle)?;
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Accessible")?;
        let reply = proxy.call_method("GetRelationSet", &()).map_err(|e| {
            Error::platform(
                -1,
                format!(
                    "GetRelationSet on {}{} failed: {e}",
                    aref.bus_name, aref.path
                ),
            )
        })?;
        let set: Vec<(u32, Vec<(String, zbus::zvariant::OwnedObjectPath)>)> =
            reply.body().deserialize().map_err(|e| {
                Error::platform(-1, format!("GetRelationSet reply did not decode: {e}"))
            })?;
        Ok(codes
            .into_iter()
            .map(|(kind, code)| {
                let targets = set
                    .iter()
                    .filter(|(c, _)| *c == code)
                    .flat_map(|(_, targets)| targets.iter())
                    .filter(|(_, path)| path.as_str() != "/org/a11y/atspi/null")
                    .map(|(bus, path)| {
                        let target = AccessibleRef {
                            bus_name: bus.clone(),
                            path: path.as_str().to_string(),
                        };
                        self.build_element_data(&target, element.pid)
                    })
                    .collect();
                (kind, targets)
            })
            .collect())
    }

    /// Perform an AT-SPI2 action by its integer index (from discovery).
    ///
    /// Checks first that the object is still attached to the tree
    /// ([`Self::ensure_attached`]): a destroyed GTK 3 widget would otherwise
    /// report the action as performed (issue #491).
    fn do_atspi_action_by_index(&self, aref: &AccessibleRef, index: i32) -> Result<()> {
        self.ensure_attached(aref)?;
        let proxy = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Action")?;
        let reply = proxy
            .call_method("DoAction", &(index,))
            .map_err(|e| Error::platform(-1, format!("DoAction({}) failed: {}", index, e)))?;
        // AT-SPI's DoAction returns a boolean: true means the action ran. A
        // false reply means the provider declined — reporting Ok would let
        // activate()/focus() claim success while the window was never activated.
        let performed: bool = reply.body().deserialize().map_err(|e| {
            Error::platform(
                -1,
                format!("DoAction({}) reply decode failed: {}", index, e),
            )
        })?;
        if !performed {
            return Err(Error::platform(
                -1,
                format!(
                    "DoAction({}) returned false; the accessibility provider declined the action",
                    index
                ),
            ));
        }
        Ok(())
    }

    /// Look up the stored AT-SPI2 action index for the given element and action.
    fn get_action_index(&self, handle: u64, action: &str) -> Result<i32> {
        self.action_indices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .and_then(|map| map.get(action).copied())
            // The caller will provide a better role.
            .ok_or_else(|| Error::action_not_supported(action, Role::Unknown))
    }

    /// Get the process PID for an AT-SPI accessible. Prefers the D-Bus
    /// connection PID over `Application.Id`: the latter is a registry-local
    /// index (1, 2, 3, …) on some bridges (e.g. GTK4), not a real pid, so
    /// reading it first produces apps whose `pid` property doesn't match the
    /// process the user launched.
    fn get_app_pid(&self, aref: &AccessibleRef) -> Option<u32> {
        resolved_app_pid(self.get_dbus_pid(&aref.bus_name), || self.adapter_pid(aref))
    }

    fn adapter_pid(&self, aref: &AccessibleRef) -> Option<u32> {
        // Fall back to Application.Id for adapters that set it to pid.
        // Require that a process with that id actually exists — a registry
        // index from a misbehaving bridge usually names a long-dead or absurd
        // pid. This is only a cheap sanity filter: a low index can still
        // collide with a real process (1 = init), which is why the D-Bus
        // connection pid above is authoritative whenever available.
        if let Ok(proxy) = self.make_proxy(&aref.bus_name, &aref.path, "org.a11y.atspi.Application")
        {
            if let Ok(pid) = proxy.get_property::<i32>("Id") {
                if pid > 0 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    return Some(pid as u32);
                }
            }
        }

        None
    }

    /// Resolve the mapped Role for an accessible ref (1-3 D-Bus calls, plus
    /// an Action probe for AT-SPI `menu`, whose meaning is ambiguous on GTK 3).
    fn resolve_role(&self, aref: &AccessibleRef) -> Role {
        self.resolve_role_with_number(
            aref,
            self.get_role_number(aref).unwrap_or(0),
            &QueryReads::default(),
        )
    }

    fn resolve_role_with_number(
        &self,
        aref: &AccessibleRef,
        role_num: u32,
        reads: &QueryReads,
    ) -> Role {
        // The name is only consulted when the number does not map, so it is
        // not read at all on the common path.
        let coarse = match try_map_atspi_role_number(role_num) {
            Some(role) => role,
            None => role_from_atspi(
                role_num,
                reads
                    .role_name
                    .get_or_init(|| self.get_role_name(aref).unwrap_or_default()),
            ),
        };
        let role = self.refine_text_role(coarse, aref, reads);
        if role == Role::Menu {
            // Like the role reads above, a failed read refines with no
            // evidence, so the role stays `Menu`; the failure is logged.
            match reads.actions.get_or_init(|| self.get_actions(aref)) {
                Ok((actions, _)) => refine_menu_role(role, actions),
                Err(e) => {
                    log::debug!(
                        "actions of {}{} unread while resolving its role: {e}",
                        aref.bus_name,
                        aref.path
                    );
                    role
                }
            }
        } else {
            role
        }
    }

    /// Top-level probe: is `parent` the application node?
    ///
    /// Decided by the `GetRole` *number* alone (`ATSPI_ROLE_APPLICATION`),
    /// never the role name. GTK 4 names its top-level window `application`
    /// while numbering it a frame, so a name check took the window for the
    /// application and its own children for top-level windows (issue #485);
    /// AccessKit reports no role names at all. The number is the AT-SPI
    /// contract and every bridge sets it. A D-Bus failure is the caller's
    /// decision to make (propagated for the runtime guard).
    fn parent_role_is_application(&self, parent: &AccessibleRef) -> Result<bool> {
        Ok(self.get_role_number(parent)? == ATSPI_ROLE_APPLICATION)
    }

    fn ensure_top_level_window_target(&self, element: &ElementData, action: &str) -> Result<()> {
        // AT-SPI window discovery is "direct child of the application node";
        // descendants with role=dialog are document structure, not OS windows.
        //
        // A Parent of the registry root (or the null address) is the AT-SPI
        // top-level shape: some adapters — AccessKit's, per the
        // `app_node_contract` integ test — report a top-level frame's Parent
        // there instead of on the application, and `get_atspi_parent` maps
        // it to `None` (see `get_parent`). `None` is therefore a
        // top-level-window answer, not a rejection: only an explicit
        // non-application parent (an in-page ARIA dialog's document ancestor)
        // means "not a real OS window".
        let target = self.get_cached(element.handle)?;
        let Some(parent) = self.get_atspi_parent(&target)? else {
            return Ok(());
        };
        // Same probe as the advertisement (`is_top_level_window_ref`), so a window
        // the snapshot advertised and the runtime guard can never disagree.
        // Both key on the role number, which GTK 4 and AccessKit report
        // correctly where their role names do not (#485).
        if self.parent_role_is_application(&parent)? {
            Ok(())
        } else {
            Err(Error::action_not_supported(
                action.to_string(),
                element.role,
            ))
        }
    }

    fn is_top_level_window_ref(&self, target: &AccessibleRef) -> bool {
        match self.get_atspi_parent(target) {
            Ok(None) => true,
            Ok(Some(parent)) => self.parent_role_is_application(&parent).unwrap_or(false),
            Err(_) => false,
        }
    }

    /// Read only the fields required by this clause, sharing observations
    /// with the other clauses evaluated at the same visit.
    fn matches_ref(
        &self,
        aref: &AccessibleRef,
        simple: &SimpleSelector,
        pid: Option<u32>,
        reads: &QueryReads,
        memo: &AncestorMemo,
    ) -> bool {
        // These values are already in the reference. Check them before any
        // remote selector reads, regardless of their order in the clause.
        if simple.filters.iter().any(|filter| {
            let value = match filter.attr.as_str() {
                "bus_name" => &aref.bus_name,
                "stable_id" | "object_path" => &aref.path,
                _ => return false,
            };
            !match_op(&filter.op, &filter.value, Some(value))
        }) {
            return false;
        }

        // `checked` depends on the normalized role.
        let needs_role = simple.role.is_some()
            || simple
                .filters
                .iter()
                .any(|f| matches!(f.attr.as_str(), "role" | "checked"));
        let resolve_role = || {
            *reads.role.get_or_init(|| {
                self.resolve_role_with_number(aref, reads.number(self, aref).unwrap_or(0), reads)
            })
        };
        let role = needs_role.then(resolve_role);

        match &simple.role {
            Some(RoleMatch::Normalized(expected)) if role != Some(*expected) => return false,
            Some(RoleMatch::Platform(expected)) => {
                let role_name = reads
                    .role_name
                    .get_or_init(|| self.get_role_name(aref).unwrap_or_default());
                if role_name != expected {
                    return false;
                }
            }
            _ => {}
        }

        let mut states = None;

        for filter in &simple.filters {
            let attr = filter.attr.as_str();
            let matches = |value| match_op(&filter.op, &filter.value, value);
            let matched = match attr {
                "role" => matches(role.map(Role::to_snake_case)),
                "name" => {
                    let name = reads
                        .name
                        .get_or_init(|| self.get_name(aref).ok().filter(|s| !s.is_empty()));
                    // StaticText can carry its name in the Text interface,
                    // whether or not the selector names the role.
                    matches(if name.is_none() && resolve_role() == Role::StaticText {
                        self.query_value(aref, reads)
                    } else {
                        name.as_deref()
                    })
                }
                "value" => matches(self.query_value(aref, reads)),
                "description" => matches(
                    reads
                        .description
                        .get_or_init(|| self.get_description(aref).ok().filter(|s| !s.is_empty()))
                        .as_deref(),
                ),
                "enabled" | "visible" | "focused" | "active" | "focusable" | "selected"
                | "editable" | "modal" | "required" | "busy" | "expanded" | "checked" => {
                    let states = states.get_or_insert_with(|| {
                        let (bits, ok) = *reads.state_bits.get_or_init(|| self.state_bits(aref));
                        Self::decode_states(bits, ok, role.unwrap_or(Role::Unknown), false)
                    });
                    matches(state_attr_to_string(attr, states).as_deref())
                }
                "stable_id" | "object_path" | "bus_name"
                    if simple.role.is_none() && simple.filters.len() == 1 =>
                {
                    return true;
                }
                _ => {
                    // Compound reference filters and other fields that depend
                    // on snapshots retain the shared matcher's semantics.
                    // Never hold an initializing cell across Rayon joins:
                    // a worker may steal a second visit to this same node.
                    if reads.snapshot.get().is_none() {
                        let mut snapshot = self.read_element_data_in(aref, pid, memo, reads);
                        // Window facts bind to a registered handle. Keep it
                        // with the snapshot so we do not register it twice.
                        if !handle_is_reusable(snapshot.data.role) {
                            snapshot = QuerySnapshot {
                                data: self.register_snapshot(aref, snapshot),
                                action_indices: None,
                            };
                        }
                        let _ = reads.snapshot.set(Box::new(snapshot));
                    }
                    return reads
                        .snapshot
                        .get()
                        .is_some_and(|snapshot| matches_simple(&snapshot.data, simple));
                }
            };
            if !matched {
                return false;
            }
        }
        true
    }

    /// [`may_be_password_role`], from what the query has already read. The
    /// name is read only when the number does not settle the role.
    fn may_be_password(&self, aref: &AccessibleRef, reads: &QueryReads) -> bool {
        let number = reads.number(self, aref).unwrap_or(0);
        if try_map_atspi_role_number(number).is_some() && reads.role_name.get().is_none() {
            return may_be_password_role("", number);
        }
        let name = reads
            .role_name
            .get_or_init(|| self.get_role_name(aref).unwrap_or_default());
        may_be_password_role(name, number)
    }

    fn query_value<'a>(&self, aref: &AccessibleRef, reads: &'a QueryReads) -> Option<&'a str> {
        reads
            .value
            .get_or_init(|| {
                if xa11y_core::withhold_protected_content() && self.may_be_password(aref, reads) {
                    return None;
                }
                let ifaces = *reads
                    .interfaces
                    .get_or_init(|| self.get_interfaces(aref).unwrap_or_default());
                self.get_value(aref, ifaces, reads)
            })
            .as_deref()
    }

    fn materialize_query_match(
        &self,
        hit: QueryMatch,
        pid: Option<u32>,
        memo: &AncestorMemo,
    ) -> ElementData {
        let snapshot = match Arc::try_unwrap(hit.reads) {
            Ok(mut reads) => match reads.snapshot.take() {
                Some(snapshot) => *snapshot,
                None => self.read_element_data_in(&hit.aref, pid, memo, &reads),
            },
            // A compound selector can consume the same candidate in several
            // clauses, processed one clause at a time.
            Err(reads) => {
                if let Some(snapshot) = reads.snapshot.get() {
                    snapshot.as_ref().clone()
                } else {
                    let snapshot = self.read_element_data_in(&hit.aref, pid, memo, &reads);
                    let _ = reads.snapshot.set(Box::new(snapshot.clone()));
                    snapshot
                }
            }
        };
        if snapshot.data.handle != 0 {
            return snapshot.data;
        }
        self.register_snapshot(&hit.aref, snapshot)
    }

    /// Select flat matches in document order before building snapshots.
    /// Each clause applies its ordinal before the union deduplicates identities.
    fn flat_query_matches(
        &self,
        root: &ElementData,
        group: &xa11y_core::SelectorGroup,
        limit: Option<usize>,
        max_depth: u32,
        first_stage_limit: Option<usize>,
        output: QueryOutput,
    ) -> Result<Vec<QueryMatch>> {
        let clauses: Vec<_> = group
            .clauses
            .iter()
            .map(|c| &c.segments[0].simple)
            .collect();
        let start = self.get_cached(root.handle)?;
        let mut walk = QueryWalk {
            path: xa11y_core::query_plan::Descendant::compile(group, max_depth),
            ancestors: Arc::default(),
            cache: Arc::default(),
            clauses: &clauses,
            max_depth,
            limit: first_stage_limit,
            pid: root.pid,
            output,
            probe: None,
        };
        if walk.path.is_none()
            && limit == Some(1)
            && clauses.iter().all(|simple| simple.nth.is_none())
        {
            return Ok(self
                .first_or_pushed_match(&start, &mut walk)?
                .into_iter()
                .collect());
        }
        walk.cache = Arc::new(self.query_prefetch(&start, &walk));
        self.select_flat_hits(&start, &walk, limit)
    }

    fn select_flat_hits(
        &self,
        start: &AccessibleRef,
        walk: &QueryWalk<'_>,
        limit: Option<usize>,
    ) -> Result<Vec<QueryMatch>> {
        let clauses = walk.clauses;
        let hits = self.collect_matching_refs_group(start, 0, walk, walk.path)?;
        let mut positions = vec![0; clauses.len()];
        let mut seen = HashSet::new();
        Ok(hits
            .into_iter()
            .filter_map(|(clause, node)| {
                positions[clause] += 1;
                if clauses[clause]
                    .nth
                    .is_some_and(|nth| nth != positions[clause])
                    || !seen.insert((node.aref.bus_name.clone(), node.aref.path.clone()))
                {
                    return None;
                }
                Some(node)
            })
            .take(limit.unwrap_or(usize::MAX))
            .collect())
    }

    fn read_children_in(
        &self,
        element_data: &ElementData,
        budget: usize,
        memo: Arc<AncestorMemo>,
    ) -> Result<(usize, Box<dyn Iterator<Item = ElementData> + '_>)> {
        let refs = self.element_child_refs(element_data, None)?;
        let total = refs.len();
        let refs = refs.into_iter();
        let pid = element_data.pid;
        let prefix = self.build_child_snapshots(&refs.as_slice()[..budget.min(total)], pid, &memo);
        // The tail is demanded only if cycle detection frees a prefix slot.
        let tail = refs.skip(budget.min(total));
        Ok((
            total,
            Box::new(prefix.into_iter().chain(
                tail.map(move |(r, role)| self.build_element_data_in(&r, pid, &memo, role)),
            )),
        ))
    }

    fn build_child_snapshots(
        &self,
        refs: &[(AccessibleRef, Option<u32>)],
        pid: Option<u32>,
        memo: &AncestorMemo,
    ) -> Vec<ElementData> {
        refs.par_iter()
            .map(carry_deadline(
                |(r, role): &(AccessibleRef, Option<u32>)| {
                    self.build_element_data_in(r, pid, memo, *role)
                },
            ))
            .collect()
    }

    fn element_child_refs(
        &self,
        element_data: &ElementData,
        cache: Option<&QueryCache>,
    ) -> Result<Vec<(AccessibleRef, Option<u32>)>> {
        let children_of = |node: &AccessibleRef| match cache {
            Some(cache) => cache.children(self, node),
            None => self.live_atspi_children(node),
        };
        let number = |node: &AccessibleRef| match cache {
            Some(cache) => cache.reads(node).number(self, node),
            None => self.get_role_number(node).ok(),
        };
        let aref = self.get_cached(element_data.handle)?;
        // A node destroyed after its snapshot has no live descendants.
        // Keep genuine D-Bus failures visible; do not run the Chromium
        // empty-tree diagnostic on a vanished window.
        //
        // A destroyed node is stale, not childless: core's tree
        // walks drop a child that went stale mid-walk, and a caller
        // holding the node learns it is gone.
        let Some(children) = children_of(&aref)? else {
            return Err(Error::stale(
                xa11y_core::StaleReason::Removed,
                xa11y_core::error::stale_subject(element_data),
            ));
        };

        // Pre-filter invalid refs and flatten nested application nodes,
        // collecting the concrete refs to build in parallel.
        let mut to_build = Vec::new();
        let roles = children
            .par_iter()
            .map(carry_deadline(|child: &AccessibleRef| {
                if child.is_null() {
                    None
                } else {
                    number(child)
                }
            }))
            .collect::<Vec<_>>();
        for (child_ref, role_number) in children.iter().zip(roles) {
            if child_ref.is_null() {
                continue;
            }
            if role_number == Some(ATSPI_ROLE_APPLICATION) {
                // Nested application objects can also disappear between
                // enumeration and this read. Prune only confirmed absence.
                let grandchildren = match children_of(child_ref) {
                    Ok(Some(grandchildren)) => grandchildren,
                    Ok(None) | Err(Error::ElementStale { .. }) => continue,
                    Err(err) => return Err(err),
                };
                for gc_ref in grandchildren {
                    if gc_ref.path == "/org/a11y/atspi/null"
                        || gc_ref.bus_name.is_empty()
                        || gc_ref.path.is_empty()
                    {
                        continue;
                    }
                    let gc_role = number(&gc_ref);
                    if gc_role == Some(ATSPI_ROLE_APPLICATION) {
                        continue;
                    }
                    to_build.push((gc_ref, gc_role));
                }
                continue;
            }
            to_build.push((child_ref.clone(), role_number));
        }

        if to_build.is_empty() {
            self.check_chromium_a11y_enabled(&aref, Some(element_data.role))?;
        }

        Ok(to_build)
    }

    // Flatten redundant application nodes everywhere except at the registry.
    // Visit each concrete ref with its already observed role.
    fn visit_query_child<T>(
        &self,
        child: AccessibleRef,
        registry: bool,
        cache: &QueryCache,
        mut visit: impl FnMut(AccessibleRef, Arc<QueryReads>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        if child.is_null() {
            return Ok(None);
        }
        let reads = cache.reads(&child);
        if registry || reads.number(self, &child) != Some(ATSPI_ROLE_APPLICATION) {
            return visit(child, reads);
        }
        // As in the live walk, a nested application with unreadable children
        // contributes no grandchildren.
        let Ok(Some(grandchildren)) = cache.children(self, &child) else {
            return Ok(None);
        };
        for grandchild in grandchildren {
            if !grandchild.is_null() {
                let reads = cache.reads(&grandchild);
                if reads.number(self, &grandchild) != Some(ATSPI_ROLE_APPLICATION) {
                    if let Some(hit) = visit(grandchild, reads)? {
                        return Ok(Some(hit));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Favor the first sibling; search later branches in parallel in document
    /// order. A late hit or miss can still overlap native round trips.
    fn first_query_match(
        &self,
        parent: &AccessibleRef,
        depth: u32,
        walk: &QueryWalk<'_>,
        later: Option<&Later<'_>>,
    ) -> Result<Option<QueryMatch>> {
        if depth > walk.max_depth || later.is_some_and(Later::than_a_hit) {
            return Ok(None);
        }
        let Some(children) = walk.cache.children(self, parent)? else {
            return Ok(None);
        };
        let registry = parent.bus_name == "org.a11y.atspi.Registry";
        let saw_child = std::sync::atomic::AtomicBool::new(false);
        let earliest = AtomicUsize::new(usize::MAX);
        let search = |index: usize, child: &AccessibleRef| {
            let later = Later {
                earliest: &earliest,
                index,
                outer: later,
            };
            if later.than_a_hit() {
                // Unread too, and the earlier hit is the answer.
                saw_child.store(true, Ordering::Relaxed);
                return Ok(None);
            }
            if walk
                .probe
                .as_ref()
                .is_some_and(|left| left.fetch_sub(1, Ordering::Relaxed) <= 0)
            {
                // Unread, which is not the same as childless.
                saw_child.store(true, Ordering::Relaxed);
                return Ok(None);
            }
            let hit =
                self.visit_query_child(child.clone(), registry, &walk.cache, |child, reads| {
                    saw_child.store(true, Ordering::Relaxed);
                    if walk.clauses.iter().any(|simple| {
                        self.matches_ref(&child, simple, walk.pid, &reads, &walk.ancestors)
                    }) {
                        return Ok(Some(QueryMatch { aref: child, reads }));
                    }
                    match self.first_query_match(&child, depth + 1, walk, Some(&later)) {
                        hit @ (Ok(_) | Err(Error::AccessibilityNotEnabled { .. })) => hit,
                        Err(_) => Ok(None),
                    }
                });
            if !matches!(hit, Ok(None)) {
                earliest.fetch_min(index, Ordering::Relaxed);
            }
            hit
        };
        let search_parallel = carry_deadline(|(index, child): (usize, &AccessibleRef)| {
            search(index, child).transpose()
        });
        // Selective existence probes often miss. Keep siblings concurrent so a
        // large first branch cannot serialize those misses. For broad predicates
        // or returned elements, favor an early stop on the common first child.
        let selective_count = walk.output == QueryOutput::Count
            && walk.clauses.iter().all(|clause| !clause.filters.is_empty());
        let hit =
            if selective_count {
                children
                    .par_iter()
                    .enumerate()
                    .find_map_first(search_parallel)
            } else if let Some((first, rest)) = children.split_first() {
                if let Some(hit) = search(0, first)? {
                    return Ok(Some(hit));
                }
                // Siblings searched beside the one that holds the hit are wasted
                // calls the application answers first, so begin narrow and widen
                // as the hit proves to be far.
                let (mut from, mut width) = (0, FIRST_SIBLINGS);
                loop {
                    let to = (from + width).min(rest.len());
                    let hit = (from..to).into_par_iter().find_map_first(carry_deadline(
                        |index: usize| search(index + 1, &rest[index]).transpose(),
                    ));
                    if hit.is_some() || to == rest.len() {
                        break hit;
                    }
                    (from, width) = (to, width * 2);
                }
            } else {
                None
            };
        if let Some(hit) = hit {
            return hit.map(Some);
        }
        if !saw_child.load(Ordering::Relaxed) {
            self.check_chromium_a11y_enabled(parent, walk.cache.role_hint(parent))?;
        }
        Ok(None)
    }

    /// The children a query visits below `parent`, in document order, with
    /// nested application objects flattened.
    fn query_children(
        &self,
        parent: &AccessibleRef,
        walk: &QueryWalk<'_>,
    ) -> Result<Vec<(AccessibleRef, Arc<QueryReads>)>> {
        let Some(children) = walk.cache.children(self, parent)? else {
            return Ok(Vec::new());
        };
        let registry = parent.bus_name == "org.a11y.atspi.Registry";
        // Overlap independent GetRole calls on wide containers. Indexed
        // collection retains document order, including flattened children.
        let to_search = children
            .into_par_iter()
            .map(carry_deadline(|child| {
                let mut refs = Vec::new();
                self.visit_query_child(child, registry, &walk.cache, |child, reads| {
                    refs.push((child, reads));
                    Ok(None::<()>)
                })?;
                Ok(refs)
            }))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        if to_search.is_empty() {
            self.check_chromium_a11y_enabled(parent, walk.cache.role_hint(parent))?;
        }
        Ok(to_search)
    }

    /// Resolve any selector in one walk. See [`PathQuery`].
    fn path_query_matches(
        &self,
        root: &ElementData,
        group: &xa11y_core::SelectorGroup,
        limit: Option<usize>,
        max_depth: u32,
    ) -> Result<Vec<QueryMatch>> {
        let query = PathQuery::compile(group, max_depth);
        let start = self.get_cached(root.handle)?;
        let simples = query.simples();
        let mut walk = QueryWalk {
            path: None,
            ancestors: Arc::default(),
            cache: Arc::default(),
            clauses: &simples,
            max_depth,
            limit: None,
            pid: root.pid,
            output: QueryOutput::Elements,
            probe: None,
        };
        walk.cache = Arc::new(self.query_prefetch(&start, &walk));
        let found = self.collect_path_hits(&start, &walk, &query, &query.root())?;
        let (hits, nodes): (Vec<_>, Vec<_>) = found.into_iter().unzip();
        let mut nodes: Vec<_> = nodes.into_iter().map(Some).collect();
        let mut seen = HashSet::new();
        Ok(query
            .select(&hits)
            .into_iter()
            .filter_map(|i| nodes[i].take())
            .filter(|node| seen.insert((node.aref.bus_name.clone(), node.aref.path.clone())))
            .take(limit.unwrap_or(usize::MAX))
            .collect())
    }

    fn collect_path_hits(
        &self,
        parent: &AccessibleRef,
        walk: &QueryWalk<'_>,
        query: &PathQuery<'_>,
        branch: &Branch,
    ) -> Result<Vec<(Hit, QueryMatch)>> {
        if !query.is_open(branch) {
            return Ok(Vec::new());
        }
        let batches = self
            .query_children(parent, walk)?
            .par_iter()
            .enumerate()
            .map(carry_deadline(
                |(index, (child, reads)): (usize, &(AccessibleRef, Arc<QueryReads>))| {
                    let (next, hits) = query.visit(branch, index, |simple| {
                        self.matches_ref(child, simple, walk.pid, reads, &walk.ancestors)
                    });
                    let mut found: Vec<_> = hits
                        .into_iter()
                        .map(|hit| {
                            let (aref, reads) = (child.clone(), Arc::clone(reads));
                            (hit, QueryMatch { aref, reads })
                        })
                        .collect();
                    // The same errors are tolerated, for the same reasons, as
                    // in `collect_matching_refs_group`.
                    match self.collect_path_hits(child, walk, query, &next) {
                        Ok(below) => found.extend(below),
                        Err(e @ Error::AccessibilityNotEnabled { .. }) => return Err(e),
                        Err(_) => {}
                    }
                    Ok(found)
                },
            ))
            .collect::<Result<Vec<_>>>()?;
        Ok(batches.into_iter().flatten().collect())
    }

    /// ONE DFS over the subtree, evaluating each clause's first SimpleSelector
    /// against every visited node. Emits `(clause_idx, QueryMatch)` pairs
    /// in document order; a node that matches multiple clauses is emitted
    /// once per matching clause (the merge step in `find_elements_group`
    /// collapses these by `(bus_name, path)` identity).
    ///
    /// This is the "push-down to the platform query per group" core: a
    /// selector group like `button, text_field` traverses the AT-SPI tree
    /// exactly once regardless of clause count, instead of N separate walks.
    fn collect_matching_refs_group(
        &self,
        parent: &AccessibleRef,
        depth: u32,
        walk: &QueryWalk<'_>,
        path: Option<xa11y_core::query_plan::Descendant<'_>>,
    ) -> Result<Vec<(usize, QueryMatch)>> {
        if depth > walk.max_depth && path.and_then(|p| p.target(depth)).is_none() {
            return Ok(vec![]);
        }

        let to_search = self.query_children(parent, walk)?;

        // Process each child subtree in parallel: check match against every
        // clause + recurse. Tagging each match with `clause_idx` lets the
        // caller route phase-2 narrowing to the right clause without
        // re-running the first-segment match.
        //
        // We deliberately swallow transient sibling errors here — a single
        // flaky D-Bus call on one child shouldn't fail the whole locator
        // query (the rest of this file is similarly tolerant via
        // `unwrap_or_default()`). But `AccessibilityNotEnabled` is *not* a
        // transient error: it's the signal that a Chromium renderer bridge
        // isn't initialised, and callers need to see it. So we propagate
        // that variant specifically and keep tolerating everything else.
        // Per-child batches: matches collected during that child's subtree
        // walk, plus the first AccessibilityNotEnabled error (if any).
        type ChildBatch = (Vec<(usize, QueryMatch)>, Option<Error>);
        let per_child: Vec<ChildBatch> = to_search
            .par_iter()
            .map(carry_deadline(
                |(child, reads): &(AccessibleRef, Arc<QueryReads>)| {
                    let mut child_results = Vec::new();
                    let mut next = path;
                    for (idx, simple) in walk.clauses.iter().enumerate() {
                        let matches = |selector| {
                            self.matches_ref(child, selector, walk.pid, reads, &walk.ancestors)
                        };
                        let head = depth <= walk.max_depth && matches(simple);
                        let emit = if let Some(p) = path {
                            if head {
                                next = Some(p.anchored(depth));
                            }
                            p.target(depth).is_some_and(matches)
                        } else {
                            head
                        };
                        if emit {
                            let idx = path.and_then(|p| p.anchor(depth)).unwrap_or(idx);
                            child_results.push((
                                idx,
                                QueryMatch {
                                    aref: child.clone(),
                                    reads: Arc::clone(reads),
                                },
                            ));
                        }
                    }
                    match self.collect_matching_refs_group(child, depth + 1, walk, next) {
                        Ok(sub) => {
                            child_results.extend(sub);
                            (child_results, None)
                        }
                        Err(e @ Error::AccessibilityNotEnabled { .. }) => (Vec::new(), Some(e)),
                        Err(_) => (child_results, None),
                    }
                },
            ))
            .collect();

        // Merge results, respecting limit. The first AccessibilityNotEnabled
        // error seen wins — any child subtree raising it means the whole
        // query is untrustworthy, so surface it rather than return partial
        // data.
        //
        // Note: `limit` is the *caller's* outer limit; for a multi-clause
        // group it must not be applied per-clause (a low-priority clause's
        // hit could come before a high-priority clause's in doc order, so
        // truncating mid-walk would drop legitimate matches). Callers pass
        // `None` for multi-clause queries and apply the limit after the
        // cross-clause merge.
        let mut results = Vec::new();
        for (batch, maybe_err) in per_child {
            if let Some(err) = maybe_err {
                return Err(err);
            }
            for r in batch {
                results.push(r);
                if let Some(limit) = walk.limit {
                    if results.len() >= limit {
                        return Ok(results);
                    }
                }
            }
        }
        if path.is_some() {
            xa11y_core::query_plan::Descendant::merge(depth, &mut results);
        }
        Ok(results)
    }
}

impl Provider for LinuxProvider {
    fn capabilities(&self) -> Result<xa11y_core::Capabilities> {
        xa11y_core::Capabilities::current()
    }

    fn identity(&self, element: &ElementData) -> Result<xa11y_core::NodeIdentity> {
        let aref = self.get_cached(element.handle)?;
        // A unique bus name is never reused within one bus lifetime, and the
        // handle table is cleared when the bus restarts, so the name is the
        // process key and the object path the node key.
        Ok(xa11y_core::NodeIdentity::from_key(
            "atspi",
            aref.bus_name,
            aref.path,
        ))
    }

    fn revalidate(&self, element: &ElementData) -> Result<()> {
        self.revalidate_atspi(element)
    }

    fn relations(
        &self,
        element: &ElementData,
        kinds: &[RelationKind],
    ) -> Result<Vec<(RelationKind, Vec<ElementData>)>> {
        self.relations_atspi(element, kinds)
    }

    fn get_children(&self, element: Option<&ElementData>) -> Result<Vec<ElementData>> {
        let Some(element) = element else {
            return self.list_apps();
        };
        if off_pool() {
            return overlapped(|| self.get_children(Some(element)));
        }
        let refs = self.element_child_refs(element, None)?;
        Ok(self.build_child_snapshots(&refs, element.pid, &AncestorMemo::default()))
    }

    fn tree_reader(&self) -> Option<xa11y_core::provider::TraversalReader<'_>> {
        Some(self.tree_ahead())
    }

    fn traversal_reader(&self) -> Option<xa11y_core::provider::TraversalReader<'_>> {
        Some(self.capture_ahead())
    }

    fn capture_children(
        &self,
        element_data: &ElementData,
        budget: usize,
    ) -> Result<(usize, Box<dyn Iterator<Item = ElementData> + '_>)> {
        self.read_children_in(element_data, budget, Arc::new(AncestorMemo::default()))
    }

    fn find_elements_prefix(
        &self,
        root: &ElementData,
        group: &xa11y_core::SelectorGroup,
        prefix: usize,
    ) -> Result<(Vec<ElementData>, usize)> {
        if off_pool() {
            return overlapped(|| self.find_elements_prefix(root, group, prefix));
        }
        group.validate()?;
        let query = Query::new(group, QueryOutput::Elements, None);
        if !query.covered_by(|_| true, true) {
            let mut matches = self.find_elements_group(root, group, None, None)?;
            let total = matches.len();
            matches.truncate(prefix);
            return Ok((matches, total));
        }
        let plan = plan_query(query, []);
        let mut hits = self.flat_query_matches(
            root,
            group,
            None,
            xa11y_core::MAX_TREE_DEPTH,
            plan.first_stage_limit,
            QueryOutput::Elements,
        )?;
        let total = hits.len();
        hits.truncate(prefix);
        let memo = AncestorMemo::default();
        let elements = hits
            .into_par_iter()
            .map(carry_deadline(|hit| {
                self.materialize_query_match(hit, root.pid, &memo)
            }))
            .collect();
        Ok((elements, total))
    }

    fn count_elements_group(
        &self,
        root: &ElementData,
        group: &xa11y_core::SelectorGroup,
        limit: Option<usize>,
        max_depth: Option<u32>,
    ) -> Result<usize> {
        if off_pool() {
            return overlapped(|| self.count_elements_group(root, group, limit, max_depth));
        }
        group.validate()?;
        let query = Query::new(group, QueryOutput::Count, limit);
        // The matcher resolves any required field on demand. The ref-only
        // executor can evaluate flat unions, including per-clause ordinals.
        let plan = plan_query(
            query,
            query
                .covered_by(|_| true, true)
                .then_some(ReadStrategy::Projected),
        );
        match plan.strategy {
            ReadStrategy::ResolveElements => Ok(self
                .find_elements_group(root, group, limit, max_depth)?
                .len()),
            ReadStrategy::Projected => Ok(self
                .flat_query_matches(
                    root,
                    group,
                    limit,
                    max_depth.unwrap_or(xa11y_core::MAX_TREE_DEPTH),
                    plan.first_stage_limit,
                    QueryOutput::Count,
                )?
                .len()),
        }
    }

    fn find_elements_group(
        &self,
        root: &ElementData,
        group: &xa11y_core::selector::SelectorGroup,
        limit: Option<usize>,
        max_depth: Option<u32>,
    ) -> Result<Vec<ElementData>> {
        if off_pool() {
            return overlapped(|| self.find_elements_group(root, group, limit, max_depth));
        }
        // The AST's fields are public, so a hand-built group can break the
        // invariants the walk below indexes on (`clause.segments[0]`, Root
        // only first, 1-based `:nth`). Reject it before traversal.
        group.validate()?;

        let max_depth_val = max_depth.unwrap_or(xa11y_core::MAX_TREE_DEPTH);
        let query = Query::new(group, QueryOutput::Elements, limit);
        let plan = plan_query(query, []);
        let flat = query.covered_by(|_| true, true)
            || xa11y_core::query_plan::Descendant::compile(group, max_depth_val).is_some();
        let refs = if flat {
            self.flat_query_matches(
                root,
                group,
                limit,
                max_depth_val,
                plan.first_stage_limit,
                QueryOutput::Elements,
            )?
        } else {
            self.path_query_matches(root, group, limit, max_depth_val)?
        };
        let memo = AncestorMemo::default();
        Ok(refs
            .into_par_iter()
            .map(carry_deadline(|node| {
                self.materialize_query_match(node, root.pid, &memo)
            }))
            .collect())
    }

    fn get_parent(&self, element: &ElementData) -> Result<Option<ElementData>> {
        let aref = self.get_cached(element.handle)?;
        match self.get_atspi_parent(&aref)? {
            Some(parent_ref) => {
                let data = self.build_element_data(&parent_ref, element.pid);
                Ok(Some(data))
            }
            None => Ok(None),
        }
    }

    // The switch is a launch flag on Linux, not something a client can ask
    // a running app for, so there is nothing to request.
    fn enable_web_accessibility(&self, _app: &ElementData) -> Result<()> {
        Err(Error::unsupported(
            "enable_web_accessibility on Linux: Chromium and Electron build \
                their web accessibility tree only when launched for it. Relaunch the app \
                with `--force-renderer-accessibility`, and in a session with no settings \
                daemon (CI, Xvfb, a container) also set `ACCESSIBILITY_ENABLED=1` in its \
                environment.",
        ))
    }

    /// Enumerate desktop panels and docks.
    ///
    /// A Linux shell surface is a top-level AT-SPI frame whose attribute set
    /// carries `window-type:dock` — how panels self-identify, from
    /// xfce4-panel's panel and dock rows to GNOME's and KDE's shells. One
    /// surface per such frame, so a panel process that owns two rows yields
    /// two [`ShellSurfaceKind::Panel`] entries, each with the panel process's
    /// pid. Panels are commonly unnamed; the frame's `name` is then `None` and
    /// the core falls back to the kind.
    ///
    /// `Panel` is the only kind Linux vends: the desktop has no menu bar,
    /// taskbar, or dock object of its own, and StatusNotifierItem *menus* live
    /// on `com.canonical.dbusmenu`, a different subsystem from AT-SPI. Their
    /// absence from the listing is honest scope, not failure.
    ///
    /// The scan runs over [`list_apps`](Self::list_apps) rather than its own
    /// registry walk, so it inherits that enumeration's empty-name filter: a
    /// panel that registers on the bus without a name is invisible here for
    /// the same reason it is invisible to `App::list`.
    ///
    /// # Errors
    ///
    /// A top-level that was just enumerated but will not answer `GetRole` or
    /// `GetAttributes` fails the listing (tenet 1). Those two calls are how a
    /// frame is classified, and `Panel` is the only kind Linux vends — so
    /// treating a D-Bus failure as "not a panel" turns one broken process into
    /// an empty listing that reads exactly like a desktop with no panels. The
    /// error names the app and object path that would not answer.
    ///
    /// An object that answers `GetAttributes` with `UnknownMethod` is the one
    /// exception, and it is absence rather than failure — see the call site.
    ///
    /// Enumerating one app's top-levels is the one step that still skips:
    /// [`get_atspi_children`](Self::get_atspi_children) failing is how a
    /// process that has left the bus presents, and `focused_app` already
    /// treats it that way.
    fn list_shell_surfaces(&self) -> Result<Vec<(ShellSurfaceKind, ElementData)>> {
        let mut surfaces = Vec::new();
        'apps: for app in self.list_apps()? {
            let app_ref = self.get_cached(app.handle)?;
            let top_levels = match self.get_atspi_children(&app_ref) {
                Ok(t) => t,
                // Same policy as `focused_app`: a single app failing to
                // enumerate its windows shouldn't abort the whole scan — skip
                // it and keep going.
                Err(_) => continue,
            };
            for top in top_levels
                .iter()
                .filter(|t| t.path != "/org/a11y/atspi/null")
            {
                // Both answer for a child the app has *just* enumerated, so a
                // D-Bus failure here is a failure, not absence — and "not a
                // panel" is the wrong reading of it (tenet 1). Say which
                // top-level of which app would not answer (tenet 6).
                //
                // `GetRole` rather than `GetRoleName` because every AT-SPI
                // object implements the numeric one, while AccessKit's bridge
                // (egui, and the other AccessKit-backed toolkits) implements
                // no `GetRoleName` at all — propagating that reply failed the
                // whole listing for a desktop running one such app.
                let Some(role_number) = self
                    .scan_role_number(top)
                    .map_err(|e| classify_failure(&app, top, e))?
                else {
                    // The application exited between `list_apps()` and this
                    // read. Its remaining top-levels are gone too, so move to
                    // the next application rather than re-asking a bus name
                    // that no longer has an owner.
                    continue 'apps;
                };
                // The same absence/failure split on the second read: an object
                // that does not implement `GetAttributes` cannot advertise
                // `window-type`, which is an honest "not a panel" — the answer
                // is in the reply, not missing from it. (AccessKit does serve
                // this one; the bridges that skip it are the reason the split
                // is here rather than only on the role.) Every other D-Bus
                // outcome — `NoReply` from an application still on the bus, a
                // timeout, a dropped connection — still fails the listing.
                let Some(attributes) = self
                    .scan_attributes(top)
                    .map_err(|e| classify_failure(&app, top, e))?
                else {
                    continue 'apps;
                };
                let Some(attributes) = attributes else {
                    continue;
                };
                if is_dock_frame(role_number, &attributes) {
                    surfaces.push((
                        ShellSurfaceKind::Panel,
                        self.build_element_data(top, app.pid),
                    ));
                }
            }
        }
        Ok(surfaces)
    }

    /// The application's top-level children, minus windows that are not on
    /// screen in any sense.
    ///
    /// Qt keeps a hidden top-level dialog alive in the AT-SPI tree after
    /// `hide()`, with no native window behind it, so it was listed as a window
    /// the user cannot see (issue #492). A top-level window or dialog is
    /// dropped when its state set has neither `VISIBLE` nor `ICONIFIED`. A
    /// minimized window keeps `ICONIFIED`, and an unmapped one (minimized,
    /// or on another workspace) keeps `VISIBLE` without `SHOWING`; both stay
    /// listed. A window destroyed since the children read is gone and
    /// skipped; any other state-read failure fails the listing rather than
    /// guessing either way.
    fn app_windows(&self, app: &ElementData) -> Result<Vec<ElementData>> {
        let children = self.get_children(Some(app))?;
        let mut windows = Vec::with_capacity(children.len());
        for child in children {
            if matches!(child.role, Role::Window | Role::Dialog) {
                let aref = self.get_cached(child.handle)?;
                match self.scan_state_bits(&aref)? {
                    Some(bits) if is_listable_top_level(bits) => {}
                    // Hidden toolkit object, or destroyed since enumeration.
                    _ => continue,
                }
            }
            windows.push(child);
        }
        Ok(windows)
    }

    /// A single process can register several AT-SPI Application entries
    /// (per-process instance plus per-event-loop pieces), so `App::windows`
    /// must merge their window children by pid. The same-pid merge and the
    /// stable identities it deduplicates by live in `xa11y-core`.
    fn splits_app_across_entries(&self) -> bool {
        true
    }

    fn app_roots(&self, app: &ElementData) -> Result<Vec<ElementData>> {
        let Some(pid) = app.pid else {
            return Ok(vec![app.clone()]);
        };
        let mut roots: Vec<_> = self
            .list_apps()?
            .into_iter()
            .filter(|candidate| candidate.pid == Some(pid))
            .collect();
        if roots.is_empty() {
            roots.push(app.clone());
        }
        Ok(roots)
    }

    /// Enumerate top-level applications by listing direct children of the
    /// AT-SPI registry root — every running accessibility-enabled app
    /// registers a child accessible there. Apps with empty names are
    /// filtered out (toolkits sometimes register transient/system
    /// accessibles before the real app appears). PID resolution uses the
    /// AT-SPI `Application` interface, falling back to the D-Bus owner.
    fn list_apps(&self) -> Result<Vec<ElementData>> {
        let registry = AccessibleRef {
            bus_name: "org.a11y.atspi.Registry".to_string(),
            path: "/org/a11y/atspi/accessible/root".to_string(),
        };
        let children = self.get_atspi_children(&registry)?;

        // Read every application's name in parallel: each is a round trip to
        // a different process, and an unresponsive one costs a full
        // `ATSPI_METHOD_TIMEOUT`. An application that does not answer fails
        // the listing with an error naming it, rather than being dropped from
        // the list as if it were not running (tenet 1).
        let entries: Vec<&AccessibleRef> = children
            .iter()
            .filter(|c| c.path != "/org/a11y/atspi/null")
            .collect();
        let names: Vec<Option<String>> = entries
            .par_iter()
            .map(carry_deadline(|c: &&AccessibleRef| self.read_app_name(c)))
            .collect::<Result<_>>()?;
        let valid: Vec<(&AccessibleRef, String)> = entries
            .into_iter()
            .zip(names)
            .filter_map(|(c, name)| name.filter(|n| !n.is_empty()).map(|n| (c, n)))
            .collect();

        let results: Vec<ElementData> = valid
            .par_iter()
            .map(carry_deadline(
                |(child, app_name): &(&AccessibleRef, String)| {
                    let pid = self.get_app_pid(child);
                    let mut data = self.build_element_data(child, pid);
                    data.name = Some(app_name.clone());
                    data
                },
            ))
            .collect();

        Ok(results)
    }

    /// Find an application by pid directly against the AT-SPI registry.
    ///
    /// Differs from filtering `list_apps()` in two ways that matter for a
    /// freshly launched process:
    ///
    /// * No empty-name filter — toolkits can register on the bus before the
    ///   app name is set, and a pid match is precise enough on its own.
    /// * The not-matched error reports how many registry entries were
    ///   examined and how many had no resolvable pid (the misreported-pid
    ///   bridge quirk `get_app_pid` documents), so a timeout on CI says why
    ///   the app was invisible instead of just "not found".
    fn app_by_pid(&self, pid: u32) -> Result<ElementData> {
        let registry = AccessibleRef {
            bus_name: "org.a11y.atspi.Registry".to_string(),
            path: "/org/a11y/atspi/accessible/root".to_string(),
        };
        let children = self.get_atspi_children(&registry)?;

        let mut total = 0usize;
        let mut unresolved = 0usize;
        for child in children.iter().filter(|c| c.path != "/org/a11y/atspi/null") {
            total += 1;
            match self.get_app_pid(child) {
                Some(p) if p == pid => {
                    // Read the name before building: it is the one read that
                    // fails fast on a hung app. `build_element_data` tolerates
                    // per-field failures, so on an unresponsive peer it would
                    // wait out a method timeout for every field instead.
                    let name = self.read_app_name(child)?;
                    let mut data = self.build_element_data(child, Some(p));
                    // Mirror list_apps: prefer the registry-reported name.
                    if let Some(name) = name.filter(|n| !n.is_empty()) {
                        data.name = Some(name);
                    }
                    return Ok(data);
                }
                Some(_) => {}
                None => unresolved += 1,
            }
        }
        Err(
            Error::selector_not_matched(format!("application[pid={pid}]")).diagnose(
                xa11y_core::Diagnosis::new().last_observed(format!(
                    "{total} AT-SPI registry entries examined, {unresolved} without a \
                     resolvable pid"
                )),
            ),
        )
    }

    /// Identify the foreground application via the active top-level window.
    ///
    /// AT-SPI has no registry-level "focused application" call, and the
    /// `Application` accessibles themselves don't carry an active/focused
    /// state across toolkits. The portable signal is the `ACTIVE` state
    /// (`AtspiStateType::ACTIVE`) set on the foreground *window* (frame): we
    /// enumerate each registered application's top-level children and return
    /// an application that owns a window reporting `ACTIVE`.
    ///
    /// More than one application can report an `ACTIVE` window: xfwm4 keeps
    /// one on an off-screen 5x5 window (#680). So when the window manager
    /// names an active window (`_NET_ACTIVE_WINDOW` on X11), the answer is
    /// the application that owns *that* window, identified by one rule,
    /// in this order:
    ///
    /// 1. **By pid.** When the window's `_NET_WM_PID` is the bus-connection
    ///    pid of one or more AT-SPI applications, only those are candidates,
    ///    and the answer is the one with an `ACTIVE` window, or none.
    ///    Another application's `ACTIVE` window is never the answer.
    /// 2. **By title, only when no application has the pid.** The two pids
    ///    describe different processes for a Flatpak app (its bus connection
    ///    is `xdg-dbus-proxy`'s) and an `ssh -X` client (`_NET_WM_PID` is a
    ///    pid on the remote host), and a window may set no `_NET_WM_PID` at
    ///    all. Then the owner is the application with an `ACTIVE` top-level
    ///    window whose name is exactly the window's non-empty
    ///    `_NET_WM_NAME`, provided exactly one application has one. Zero or
    ///    several is no answer: a guess between two same-titled windows is
    ///    the #680 bug again.
    ///
    /// Rule 2 never overrides rule 1: when an application has the pid, a
    /// same-titled `ACTIVE` window elsewhere is not consulted.
    ///
    /// A `_NET_ACTIVE_WINDOW` naming a destroyed window (the focused window
    /// just closed) is no foreground yet. Without a window-manager answer
    /// (Wayland, no EWMH, window 0), every application is a candidate.
    ///
    /// Returns [`Error::SelectorNotMatched`] when no application is
    /// identified (no app has the foreground — e.g. focus is on the shell or
    /// a non-AT-SPI surface); its diagnosis says which rule applied and what
    /// it saw, the pids included when they do not line up. The core reads
    /// that as "nothing focused", not a failure.
    fn focused_app(&self) -> Result<ElementData> {
        let registry = AccessibleRef {
            bus_name: "org.a11y.atspi.Registry".to_string(),
            path: "/org/a11y/atspi/accessible/root".to_string(),
        };
        let apps: Vec<AccessibleRef> = self
            .get_atspi_children(&registry)?
            .into_iter()
            .filter(|c| c.path != "/org/a11y/atspi/null")
            .collect();
        identify_foreground(self, &apps, self.window_manager.active_window()?)
    }

    fn press(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // Fast path: the widget exposes `press` on its own Action interface.
        if let Ok(index) = self.get_action_index(element.handle, "press") {
            return self.do_atspi_action_by_index(&target, index);
        }
        // TENET-BREAK(1): substitute target. Human approval granted for this
        // break (see batch B6 / PR #125 / commit daeaf59). Justification: GTK4
        // menu-button widgets (GtkMenuButton, AdwMenuButton, AdwSplitButton)
        // expose their AT-SPI Action interface on an *inner* toggle-button
        // child, not the outer push-button accessible the app author addresses
        // by name. Without this workaround, `press()` silently does nothing on
        // every GtkMenuButton in every stock GNOME app (Calculator, Text
        // Editor, Logs, …). Alternatives considered and rejected:
        //   1. Expose the inner widget in the tree — breaks AT-SPI tree
        //      fidelity and leaks a GTK implementation detail into every
        //      consumer.
        //   2. Return ActionNotSupported — every GTK consumer would have to
        //      reimplement the same subtree search to work around it.
        // The break is narrowly scoped: gated on (a) the owning toolkit being
        // GTK and (b) the outer role being Role::Button (push-button, which is
        // what all three menu-button variants present as). Non-GtkMenuButton
        // roles and non-GTK toolkits continue to fail-fast with
        // ActionNotSupported.
        // Every read here is propagated rather than defaulted: an unread
        // outer name would switch the name filter off, and the walk could
        // then settle on an unrelated actionable descendant.
        if element.role == Role::Button && self.is_gtk_toolkit(&target)? {
            let outer_name = self.get_name(&target)?;
            if let Some((inner, index)) = self.find_gtk_press_fallback(&target, &outer_name)? {
                return self.do_atspi_action_by_index(&inner, index);
            }
        }
        Err(Error::action_not_supported("press", element.role))
    }

    fn focus(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // A destroyed GTK 3 widget still answers GrabFocus (#586).
        self.ensure_attached(&target)?;
        // The only mechanism is Component.GrabFocus, which returns a boolean
        // indicating success — we must check it. Fixes GitHub issue #98.
        //
        // There is deliberately no stored-action-index fallback: one cannot
        // fire. `action_indices` is populated only for roles in
        // `role_has_actions` (Window/Dialog excluded) from names
        // `map_atspi_action_name` produces, and no mapping yields "focus" (see
        // `get_actions`'s note: "focus" is only ever reported when explicitly
        // in the AT-SPI Action interface). Keeping the dead lookup here would
        // pretend to a second mechanism that never succeeds — the same
        // decision `activate` documents above (tenet 1).
        let proxy = self
            .make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Component")
            .map_err(|e| {
                Error::platform(-1, format!("Component proxy while focusing failed: {}", e))
            })?;
        let reply = grab_focus_result(
            proxy.call_method("GrabFocus", &()),
            "focusing",
            "focus",
            element.role,
        )?;
        let grabbed: bool = reply.body().deserialize().map_err(|e| {
            Error::platform(
                -1,
                format!("Component.GrabFocus reply while focusing failed: {}", e),
            )
        })?;
        if grabbed {
            return Ok(());
        }
        // GrabFocus(false) is an honest "cannot focus this element" — the
        // AT-SPI adapter declined, not a platform failure.
        Err(Error::action_not_supported("focus", element.role))
    }

    fn blur(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // Blur acts on the parent, so without this check a destroyed GTK 3
        // widget (whose zombie accessible still answers) would report
        // ActionNotSupported or grab focus elsewhere instead of failing as
        // stale (#586).
        self.ensure_attached(&target)?;
        // Grab focus on parent element to blur the current one. We propagate
        // every failure — no silent fallbacks (tenet 1): callers need to see
        // when blur can't do anything useful.
        if let Some(parent_ref) = self.get_atspi_parent(&target)? {
            if parent_ref.path != "/org/a11y/atspi/null" {
                let p = self.make_proxy(
                    &parent_ref.bus_name,
                    &parent_ref.path,
                    "org.a11y.atspi.Component",
                )?;
                p.call_method("GrabFocus", &()).map_err(|e| {
                    Error::platform(-1, format!("Component.GrabFocus on parent failed: {}", e))
                })?;
                return Ok(());
            }
        }
        Err(Error::action_not_supported("blur", element.role))
    }

    fn toggle(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // Fast path: the widget exposes the literal AT-SPI action name "toggle"
        // (or one of its toolkit aliases — "check" / "uncheck" — both
        // canonicalised to "toggle" by map_atspi_action_name during cache
        // population).
        if let Ok(index) = self.get_action_index(element.handle, "toggle") {
            return self.do_atspi_action_by_index(&target, index);
        }
        // Fallback for AccessKit-backed apps. accesskit_unix's AT-SPI bridge
        // hard-codes the action name as "click" for every clickable node
        // regardless of role — see platforms/atspi-common/src/node.rs in
        // AccessKit. That means egui, eframe, winit-based apps, Bevy, Tauri
        // (when using AccessKit) and any other AccessKit consumer never
        // advertise "toggle" for CheckBox/RadioButton/Switch, even though
        // activating those widgets via "click" is functionally a toggle on
        // every platform. Without this fallback, xa11y.toggle() is
        // unreachable on every AccessKit-on-Linux widget.
        //
        // This is tenet-3-consistent: the semantic verb `toggle` on a
        // toggleable role means "activate this toggleable element," and on
        // Linux the canonical AccessKit implementation of that is the same
        // action node entry we'd dispatch for press(). It's the mirror image
        // of the Windows `press` dispatch (uia.rs) which fans out to Invoke,
        // Toggle, SelectionItem.Select, or ExpandCollapse depending on the
        // element's primary-activation pattern.
        //
        // Narrowly scoped: only fires for toggleable primary-activation
        // roles. Other roles still fail-fast with ActionNotSupported so a
        // misuse of toggle() on, e.g., a Button does not silently dispatch
        // press().
        if matches!(
            element.role,
            Role::CheckBox | Role::RadioButton | Role::Switch
        ) {
            if let Ok(index) = self.get_action_index(element.handle, "press") {
                return self.do_atspi_action_by_index(&target, index);
            }
        }
        Err(Error::action_not_supported("toggle", element.role))
    }

    fn select(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        let index = self
            .get_action_index(element.handle, "select")
            .map_err(|_| Error::action_not_supported("select", element.role))?;
        self.do_atspi_action_by_index(&target, index)
    }

    fn expand(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        let index = self
            .get_action_index(element.handle, "expand")
            .map_err(|_| Error::action_not_supported("expand", element.role))?;
        self.do_atspi_action_by_index(&target, index)
    }

    fn collapse(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        let index = self
            .get_action_index(element.handle, "collapse")
            .map_err(|_| Error::action_not_supported("collapse", element.role))?;
        self.do_atspi_action_by_index(&target, index)
    }

    fn show_menu(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        let index = self
            .get_action_index(element.handle, "show_menu")
            .map_err(|_| Error::action_not_supported("show_menu", element.role))?;
        self.do_atspi_action_by_index(&target, index)
    }

    fn increment(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // Try stored AT-SPI2 action index first, fall back to Value interface
        if let Ok(index) = self.get_action_index(element.handle, "increment") {
            return self.do_atspi_action_by_index(&target, index);
        }
        // The action-index path checks attachment itself; this one writes
        // Value.CurrentValue, which a destroyed GTK 3 widget accepts (#586).
        self.ensure_attached(&target)?;
        let proxy = self.make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Value")?;
        let current: f64 = proxy
            .get_property("CurrentValue")
            .map_err(|e| Error::platform(-1, format!("Value.CurrentValue failed: {}", e)))?;
        let step: f64 = proxy.get_property("MinimumIncrement").unwrap_or(1.0);
        let step = if step <= 0.0 { 1.0 } else { step };
        proxy
            .set_property("CurrentValue", current + step)
            .map_err(|e| Error::platform(-1, format!("Value.SetCurrentValue failed: {}", e)))
    }

    fn decrement(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        if let Ok(index) = self.get_action_index(element.handle, "decrement") {
            return self.do_atspi_action_by_index(&target, index);
        }
        // The action-index path checks attachment itself; this one writes
        // Value.CurrentValue, which a destroyed GTK 3 widget accepts (#586).
        self.ensure_attached(&target)?;
        let proxy = self.make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Value")?;
        let current: f64 = proxy
            .get_property("CurrentValue")
            .map_err(|e| Error::platform(-1, format!("Value.CurrentValue failed: {}", e)))?;
        let step: f64 = proxy.get_property("MinimumIncrement").unwrap_or(1.0);
        let step = if step <= 0.0 { 1.0 } else { step };
        proxy
            .set_property("CurrentValue", current - step)
            .map_err(|e| Error::platform(-1, format!("Value.SetCurrentValue failed: {}", e)))
    }

    fn scroll_into_view(&self, element: &ElementData) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // A destroyed GTK 3 widget still answers ScrollTo (#586).
        self.ensure_attached(&target)?;
        let proxy = self.make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Component")?;
        let not_supported = || Error::action_not_supported("scroll_into_view", element.role);
        let reply = match proxy.call_method("ScrollTo", &(0u32,)) {
            Ok(reply) => reply,
            // An absent member is ambiguous here. Qt implements no
            // Component.ScrollTo and answers UnknownObject ("No such object
            // path") for an object it is serving, while GDBus answers a
            // destroyed object with UnknownMethod. One GetState read on the
            // same path says which: an object that still answers it is alive
            // and simply cannot be scrolled; one that does not is gone.
            //
            // A probe that itself fails names the ScrollTo reply too, so the
            // error says what was being disambiguated (tenet 6).
            Err(e) if is_absent_member(&e) => {
                return match self.scan_state_bits(&target) {
                    Ok(Some(_)) => Err(not_supported()),
                    Ok(None) => Err(Error::stale(
                        xa11y_core::StaleReason::Removed,
                        format!("{}{}", target.bus_name, target.path),
                    )),
                    Err(Error::Timeout { .. }) => Err(self.unresponsive_peer(
                        &target,
                        &format!(
                            "Accessible.GetState (probing after Component.ScrollTo answered: {e})"
                        ),
                    )),
                    Err(probe) => Err(Error::platform(
                        -1,
                        format!(
                            "Component.ScrollTo answered {e}; probing GetState to tell a live \
                             object from a destroyed one then failed: {probe}"
                        ),
                    )),
                };
            }
            Err(e) if is_timeout(&e) => {
                return Err(self.unresponsive_peer(&target, "Component.ScrollTo"))
            }
            Err(e) if is_peer_gone(&e) => {
                return Err(Error::stale(
                    xa11y_core::StaleReason::ProcessExited,
                    format!("{}{}", target.bus_name, target.path),
                ))
            }
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.DBus.Error.NotSupported" =>
            {
                return Err(not_supported())
            }
            Err(e) => {
                return Err(Error::platform(
                    -1,
                    format!("Component.ScrollTo failed: {e}"),
                ))
            }
        };
        let scrolled: bool = reply
            .body()
            .deserialize()
            .map_err(|e| Error::platform(-1, format!("Component.ScrollTo reply failed: {e}")))?;
        // ScrollTo answers false when the adapter declines (ATK's default
        // `scroll_to` does, for a component that does not implement it).
        // Reporting that as success would tell an auto-wait the element was
        // scrolled when nothing moved.
        if scrolled {
            Ok(())
        } else {
            Err(not_supported())
        }
    }

    // ── Window management ──────────────────────────────────────────
    //
    // Native X11/Sway window-manager requests handle the verbs they advertise.
    // On Wayland compositors without a native provider, AT-SPI still exposes
    // `activate` (Component.GrabFocus on the frame) and two geometry setters:
    // SetPosition and SetSize. There is no simulated-shortcut path.
    //
    // Window discovery is `App::windows` — `get_children(app)` filtered to
    // Window|Dialog — as on every platform.

    fn activate(&self, element: &ElementData) -> Result<()> {
        // The AT-SPI implementation of "activate this window" is the same
        // Component.GrabFocus path `focus` uses: the frame that receives
        // focus becomes the active window. No separate activate API exists.
        //
        // Implemented here rather than delegating to `focus` so a failure
        // reports the verb the caller requested — `activate` — not `focus`'s
        // name (the two share a mechanism, not an identity).
        //
        // A GrabFocus(false) reply is the toolkit declining to activate this
        // window. That is a refusal, not a missing capability, so it is an
        // `Error::Platform` saying so (the provider contract keeps refused
        // and unsupported distinct, as macOS and Windows report them); a
        // D-Bus `NotSupported` error is what stays ActionNotSupported
        // (`grab_focus_error`). There is no fallback either way: the
        // action-index fallback that
        // `focus` carries cannot fire for window-like roles, because
        // `action_indices` is populated only for roles in `role_has_actions`
        // (Window/Dialog excluded) and `map_atspi_action_name` maps no
        // "focus" action name. Unlike Windows/macOS, `activate` is deliberately
        // NOT advertised on AT-SPI — the adapters disagree about a frame
        // GrabFocus and no interface probe discriminates them (see the
        // reasons in `build_element_data`); advertised or not, the call here
        // and the `focus` call use the same mechanism, which is why the
        // deleted `focus` lookup would only ever pretend to a second path
        // (tenet 1). If GTK4's GrabFocus(false) is ever reproduced with an
        // actual focus-named Action interface entry (issue #98), the right
        // fix is a direct Action probe on this failure path, not a cache
        // lookup the role/name mapping rules can never fill.
        self.ensure_top_level_window_target(element, "activate")?;
        // A destroyed GTK 3 window's accessible keeps answering for a while
        // (#586). Checked before either mechanism, so a dead handle is stale
        // whichever one would have run.
        let target = self.get_cached(element.handle)?;
        self.ensure_attached(&target)?;
        if self.window_manager.uses_native() {
            return self.window_manager.activate(element);
        }
        let proxy = self
            .make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Component")
            .map_err(|e| {
                Error::platform(
                    -1,
                    format!("Component proxy while activating failed: {}", e),
                )
            })?;
        let reply = grab_focus_result(
            proxy.call_method("GrabFocus", &()),
            "activating",
            "activate",
            element.role,
        )?;
        let grabbed: bool = reply.body().deserialize().map_err(|e| {
            Error::platform(
                -1,
                format!("Component.GrabFocus reply while activating failed: {}", e),
            )
        })?;
        if grabbed {
            return Ok(());
        }
        Err(Error::platform(
            -1,
            format!(
                "activate: Component.GrabFocus on window {}{} returned false; the toolkit \
                 declined to activate it",
                target.bus_name, target.path
            ),
        ))
    }

    fn minimize(&self, element: &ElementData) -> Result<()> {
        self.ensure_top_level_window_target(element, "minimize")?;
        self.window_manager.minimize(element)
    }

    fn maximize(&self, element: &ElementData) -> Result<()> {
        self.ensure_top_level_window_target(element, "maximize")?;
        self.window_manager.maximize(element)
    }

    fn enter_fullscreen(&self, element: &ElementData) -> Result<()> {
        self.ensure_top_level_window_target(element, "enter_fullscreen")?;
        self.window_manager.enter_fullscreen(element)
    }

    fn restore(&self, element: &ElementData) -> Result<()> {
        self.ensure_top_level_window_target(element, "restore")?;
        self.window_manager.restore(element)
    }

    fn close(&self, element: &ElementData) -> Result<()> {
        self.ensure_top_level_window_target(element, "close")?;
        self.window_manager.close(element)
    }

    fn move_to(&self, element: &ElementData, x: i32, y: i32) -> Result<()> {
        self.ensure_top_level_window_target(element, "move_to")?;
        if self.window_manager.uses_native() {
            return self.window_manager.move_to(element, x, y);
        }
        let target = self.get_cached(element.handle)?;
        let proxy = self.make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Component")?;
        let scale = crate::scale::coordinate_scale();
        let point = xa11y_core::Point::new(x, y).to_physical(scale);
        // coord_type 0 is screen coordinates, matching GetExtents above.
        let reply = proxy
            .call_method("SetPosition", &(point.x, point.y, 0u32))
            .map_err(|e| {
                if is_absent_member(&e) {
                    Error::action_not_supported("move_to", element.role)
                } else {
                    Error::platform(
                        -1,
                        format!("Component.SetPosition while moving window failed: {e}"),
                    )
                }
            })?;
        let moved: bool = reply.body().deserialize().map_err(|e| {
            Error::platform(
                -1,
                format!("Component.SetPosition reply while moving window failed: {e}"),
            )
        })?;
        if moved {
            Ok(())
        } else {
            Err(Error::action_not_supported("move_to", element.role))
        }
    }

    fn resize_to(&self, element: &ElementData, w: u32, h: u32) -> Result<()> {
        self.ensure_top_level_window_target(element, "resize_to")?;
        if self.window_manager.uses_native() {
            return self.window_manager.resize_to(element, w, h);
        }
        let target = self.get_cached(element.handle)?;
        let proxy = self.make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Component")?;
        let physical = Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        }
        .to_physical(crate::scale::coordinate_scale());
        let width = i32::try_from(physical.width).map_err(|_| {
            Error::invalid_action_data(format!("resize width {w} is too large for AT-SPI"))
        })?;
        let height = i32::try_from(physical.height).map_err(|_| {
            Error::invalid_action_data(format!("resize height {h} is too large for AT-SPI"))
        })?;
        let reply = proxy
            .call_method("SetSize", &(width, height))
            .map_err(|e| {
                if is_absent_member(&e) {
                    Error::action_not_supported("resize_to", element.role)
                } else {
                    Error::platform(
                        -1,
                        format!("Component.SetSize while resizing window failed: {e}"),
                    )
                }
            })?;
        let resized: bool = reply.body().deserialize().map_err(|e| {
            Error::platform(
                -1,
                format!("Component.SetSize reply while resizing window failed: {e}"),
            )
        })?;
        if resized {
            Ok(())
        } else {
            Err(Error::action_not_supported("resize_to", element.role))
        }
    }

    fn set_value(&self, element: &ElementData, value: &str) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // A destroyed GTK 3 widget still accepts EditableText writes (#586).
        self.ensure_attached(&target)?;
        self.ensure_text_writable(&target, element, "set_value")?;
        let proxy = self
            .make_proxy(
                &target.bus_name,
                &target.path,
                "org.a11y.atspi.EditableText",
            )
            .map_err(|_| Error::text_value_not_supported())?;
        // SetTextContents is the one-call replace. A bridge whose
        // EditableText lacks just that method answers UnknownMethod — an
        // answer about the object, not a failure — and only then is the value
        // written as DeleteText + InsertText. An absent interface
        // (UnknownInterface) is TextValueNotSupported straight away. Every other outcome of SetTextContents,
        // including a FALSE reply, is the result of the write (tenet 1).
        match proxy.call_method("SetTextContents", &(value,)) {
            Ok(reply) => {
                return atspi_bool_reply(reply, "EditableText.SetTextContents", &target, element);
            }
            Err(zbus::Error::MethodError(name, ..))
                if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod" => {}
            Err(e) => return Err(editable_text_call_error("SetTextContents", e, &target)),
        }
        let reply = proxy
            .call_method("DeleteText", &(0i32, i32::MAX))
            .map_err(|e| editable_text_call_error("DeleteText", e, &target))?;
        atspi_bool_reply(reply, "EditableText.DeleteText", &target, element)?;
        // Not atomic: if InsertText fails after DeleteText succeeded, the
        // field is left empty, and the error says which call failed.
        // DeleteText has already changed the field, so no failure from here on
        // may read as "never delivered" (see `unknown_after_mutation`).
        let insert = || -> Result<()> {
            let length = self.insert_text_length(&target, value)?;
            let reply = proxy
                .call_method("InsertText", &(0i32, value, length))
                .map_err(|e| editable_text_call_error("InsertText", e, &target))?;
            atspi_bool_reply(reply, "EditableText.InsertText", &target, element)
        };
        insert().map_err(|e| unknown_after_mutation(e, "DeleteText"))
    }

    fn set_numeric_value(&self, element: &ElementData, value: f64) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // A destroyed GTK 3 widget still accepts Value writes (#586).
        self.ensure_attached(&target)?;
        let proxy = self.make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Value")?;
        proxy.set_property("CurrentValue", value).map_err(|e| {
            if is_timeout(&e) {
                self.unresponsive_peer(&target, "Value.CurrentValue (set)")
            } else {
                Error::platform(
                    -1,
                    format!(
                        "setting Value.CurrentValue to {value} on {} ({}{}) failed: {e}",
                        xa11y_core::error::stale_subject(element),
                        target.bus_name,
                        target.path
                    ),
                )
            }
        })
    }

    fn type_text(&self, element: &ElementData, text: &str) -> Result<()> {
        let target = self.get_cached(element.handle)?;
        // A destroyed GTK 3 widget still accepts EditableText writes (#586).
        self.ensure_attached(&target)?;
        self.ensure_text_writable(&target, element, "type_text")?;
        // Insert text via EditableText interface (accessibility API, not input simulation).
        // Get cursor position from Text interface, then insert at that position.
        // The caret offset comes back in the toolkit's own offset unit and
        // goes straight back into InsertText, so it needs no conversion.
        let text_proxy = self.make_proxy(&target.bus_name, &target.path, "org.a11y.atspi.Text")?;
        let caret = match text_proxy.get_property::<i32>("CaretOffset") {
            Ok(offset) => Some(offset),
            // An object with no Text interface (or one that does not report
            // CaretOffset) has no caret to insert at: append at the end,
            // which is what AT-SPI's own `-1` caret means too.
            Err(e) if is_property_absent(&e) => None,
            // Anything else (the peer hanging or a deadline cutting the read,
            // the application leaving the bus) is a failure. Treating it as
            // "no caret" would insert at the wrong place and report success.
            Err(e) if is_timeout(&e) => {
                return Err(self.unresponsive_peer(&target, "Text.CaretOffset"))
            }
            Err(e) if is_peer_gone(&e) => {
                return Err(self.gone(&target, xa11y_core::error::stale_subject(element)))
            }
            Err(e) => {
                return Err(Error::platform(
                    -1,
                    format!(
                        "reading Text.CaretOffset of {}{} to place type_text failed: {e}",
                        target.bus_name, target.path
                    ),
                ))
            }
        };
        // `make_proxy` only builds a local handle and never asks the object
        // what it implements, so its failures are connection failures, not
        // a missing interface. A missing EditableText surfaces from the
        // InsertText call below, which `editable_text_call_error` maps to
        // TextValueNotSupported.
        let proxy = self.make_proxy(
            &target.bus_name,
            &target.path,
            "org.a11y.atspi.EditableText",
        )?;
        // A negative caret (AT-SPI's "none") or no Text interface at all
        // appends at the end.
        let pos = match caret {
            Some(offset) if offset >= 0 => offset,
            _ => i32::MAX,
        };
        let length = self.insert_text_length(&target, text)?;
        let reply = proxy
            .call_method("InsertText", &(pos, text, length))
            .map_err(|e| editable_text_call_error("InsertText", e, &target))?;
        atspi_bool_reply(reply, "EditableText.InsertText", &target, element)
    }

    fn set_text_selection(&self, element: &ElementData, start: u32, end: u32) -> Result<()> {
        // UTF-16 offsets, converted to the toolkit's unit (see `rich`). A
        // FALSE reply is still an error, not success. A destroyed GTK 3
        // widget still answers Text.SetSelection, so attachment is checked
        // first (#586).
        self.ensure_attached(&self.get_cached(element.handle)?)?;
        self.rich_set_text_selection(element, start, end)
    }

    fn table_cell_at(
        &self,
        table: &ElementData,
        row: u32,
        column: u32,
    ) -> Result<Option<ElementData>> {
        self.rich_table_cell_at(table, row, column)
    }

    fn table_headers(
        &self,
        table: &ElementData,
        kind: xa11y_core::HeaderKind,
    ) -> Result<Vec<ElementData>> {
        self.rich_table_headers(table, kind)
    }

    fn cell_headers(
        &self,
        cell: &ElementData,
        kind: xa11y_core::HeaderKind,
    ) -> Result<Vec<ElementData>> {
        self.rich_cell_headers(cell, kind)
    }

    fn selected_items(&self, container: &ElementData) -> Result<Vec<ElementData>> {
        self.rich_selected_items(container)
    }

    fn text_length(&self, element: &ElementData) -> Result<u32> {
        self.rich_text_length(element)
    }

    fn text_caret(&self, element: &ElementData) -> Result<Option<u32>> {
        self.rich_text_caret(element)
    }

    fn text_selections(&self, element: &ElementData) -> Result<Vec<xa11y_core::TextRange>> {
        self.rich_text_selections(element)
    }

    fn text_read(&self, element: &ElementData, range: xa11y_core::TextRange) -> Result<String> {
        self.rich_text_read(element, range)
    }

    fn text_range_at(
        &self,
        element: &ElementData,
        offset: u32,
        unit: xa11y_core::TextUnit,
    ) -> Result<xa11y_core::TextRange> {
        self.rich_text_range_at(element, offset, unit)
    }

    fn text_range_bounds(
        &self,
        element: &ElementData,
        range: xa11y_core::TextRange,
    ) -> Result<Option<Rect>> {
        self.rich_text_range_bounds(element, range)
    }

    fn text_attributes_at(
        &self,
        element: &ElementData,
        offset: u32,
    ) -> Result<xa11y_core::TextRun> {
        self.rich_text_attributes_at(element, offset)
    }

    fn perform_action(&self, element: &ElementData, action: &str) -> Result<()> {
        match action {
            "press" => self.press(element),
            "focus" => self.focus(element),
            "blur" => self.blur(element),
            "toggle" => self.toggle(element),
            "select" => self.select(element),
            "expand" => self.expand(element),
            "collapse" => self.collapse(element),
            "show_menu" => self.show_menu(element),
            "increment" => self.increment(element),
            "decrement" => self.decrement(element),
            "scroll_into_view" => self.scroll_into_view(element),
            "activate" => self.activate(element),
            "minimize" => self.minimize(element),
            "maximize" => self.maximize(element),
            "enter_fullscreen" => self.enter_fullscreen(element),
            "restore" => self.restore(element),
            "close" => self.close(element),
            // Payload verbs have no arguments on the generic escape hatch;
            // fail surfaceably with how to call them instead of guessing
            // (tenet 1: no silent fallback).
            "move_to" => Err(Error::invalid_action_data(
                "perform_action(\"move_to\") requires coordinates; call move_to(x, y)",
            )),
            "resize_to" => Err(Error::invalid_action_data(
                "perform_action(\"resize_to\") requires dimensions; call \
                           resize_to(width, height)",
            )),
            _ => Err(Error::action_not_supported(
                action.to_string(),
                element.role,
            )),
        }
    }

    fn subscribe(&self, element: &ElementData) -> Result<Subscription> {
        self.subscribe_kinds(element, None)
    }

    fn subscribe_kinds(
        &self,
        element: &ElementData,
        kinds: Option<&[&str]>,
    ) -> Result<Subscription> {
        let pid = element
            .pid
            .ok_or(Error::platform(-1, "Element has no PID for subscribe"))?;
        let app_name = element.name.clone().unwrap_or_default();
        crate::events::subscribe_for_pid(self, pid, app_name, kinds)
    }
}

/// Whether a role typically has text or Value interface content.
/// Container/structural roles are skipped to save D-Bus round-trips.
fn role_has_value(role: Role) -> bool {
    !matches!(
        role,
        Role::Application
            | Role::Window
            | Role::Dialog
            | Role::Group
            | Role::MenuBar
            | Role::Toolbar
            | Role::TabGroup
            | Role::SplitGroup
            | Role::Table
            | Role::TableRow
            | Role::Separator
    )
}

/// Decode the toggle state of a toggleable role; `None` for any other role.
///
/// A toggle button (`Role::Switch`) that is on sets `PRESSED`, not `CHECKED`,
/// in AccessKit, GTK and Chromium, while `Gtk.Switch` and the AT-SPI `Switch`
/// role set `CHECKED`, so either bit means on. `PRESSED` is read for no other
/// role: there it can mean that the pointer is holding the widget down.
pub(crate) fn checked_from_bits(bits: u64, role: Role) -> Option<Toggled> {
    const CHECKED: u64 = 1 << 4;
    const PRESSED: u64 = 1 << 20;
    const INDETERMINATE: u64 = 1 << 32;

    let on = match role {
        Role::CheckBox | Role::RadioButton | Role::MenuItem => CHECKED,
        Role::Switch => CHECKED | PRESSED,
        _ => return None,
    };
    Some(if (bits & INDETERMINATE) != 0 {
        Toggled::Mixed
    } else if (bits & on) != 0 {
        Toggled::On
    } else {
        Toggled::Off
    })
}

/// Whether a role typically supports actions via the Action interface.
/// Container and display-only roles are skipped to save D-Bus round-trips.
///
/// Window and Dialog are deliberately excluded: their semantic verbs do not
/// come from the Action interface. `activate` (the one Linux supports) is also
/// deliberately NOT advertised — see the note in `build_element_data` on why
/// (the AT-SPI adapters disagree about implementing a frame GrabFocus, so
/// advertising it would promise an action the call then declines); it stays
/// callable, and the state-mutating verbs are `Unsupported` on AT-SPI — so
/// admitting them here would only earn a pointless GetActions probe
/// returning no usable entries.
pub(crate) fn role_has_actions(role: Role) -> bool {
    matches!(
        role,
        Role::Button
            | Role::CheckBox
            | Role::RadioButton
            | Role::Switch
            | Role::MenuItem
            | Role::Link
            | Role::ComboBox
            | Role::TextField
            | Role::TextArea
            | Role::SpinButton
            | Role::Tab
            | Role::TreeItem
            | Role::ListItem
            | Role::ScrollBar
            | Role::Slider
            | Role::Menu
            | Role::Image
            | Role::Unknown
    )
}

/// Classify a `Component.GrabFocus` call result, used by
/// [`focus`](LinuxProvider::focus) and [`activate`](LinuxProvider::activate).
///
/// The two verbs share the AT-SPI mechanism (there is no separate activate API),
/// and an adapter signals "this element cannot take focus" in one of two
/// honest shapes: a `false` reply (checked by both callers) or the D-Bus
/// `NotSupported` error, which is what the GTK4 adapter raises for
/// non-focusable controls instead of answering false (issue #98). Both mean
/// the adapter declined — `ActionNotSupported`, the documented contract that
/// the python/JS suites treat as xfail — and every other failure stays a
/// `Platform` error (tenet 1: no silent swallowing of unexpected failures).
fn grab_focus_result(
    call: std::result::Result<zbus::Message, zbus::Error>,
    verb: &str,
    action: &str,
    role: Role,
) -> Result<zbus::Message> {
    call.map_err(|e| match e {
        zbus::Error::MethodError(name, _, _) => {
            grab_focus_error(name.as_str().to_string(), verb, action, role)
        }
        other => Error::platform(
            -1,
            format!("Component.GrabFocus while {verb} failed: {other}"),
        ),
    })
}

/// Pure classification half of `grab_focus_result`, unit-testable without
/// constructing zbus internals.
fn grab_focus_error(name: String, verb: &str, action: &str, role: Role) -> Error {
    if name == "org.freedesktop.DBus.Error.NotSupported" {
        Error::action_not_supported(action.to_string(), role)
    } else {
        Error::platform(
            -1,
            format!("Component.GrabFocus while {verb} failed: {name}"),
        )
    }
}

/// Map an accessible's AT-SPI role to an xa11y [`Role`], keyed on the
/// `GetRole` *number*.
///
/// The number is the AT-SPI contract; the name is a display string, and
/// toolkits disagree with themselves there: GTK 4 names its window
/// `application`, containers `generic` and entries `text box` while
/// numbering them frame, filler/panel and text. Reading the name first made
/// GTK 4 windows nested applications that were then flattened out of the
/// tree (issue #485). The name is consulted only when the number does not
/// map — AccessKit reports no names at all, and a few bridges report a
/// number this table does not know — and both unmapped is
/// [`xa11y_core::unknown_role`] naming both. Refinements that need more than
/// the role (GTK 3 `menu` vs menu item, text field vs area) run after this.
pub(crate) fn role_from_atspi(role_num: u32, role_name: &str) -> Role {
    if let Some(role) = try_map_atspi_role_number(role_num) {
        return role;
    }
    if !role_name.is_empty() {
        if let Some(role) = try_map_atspi_role(role_name) {
            return role;
        }
    }
    // `AtspiRole::Unknown` with nothing better in the name is the platform
    // answering "unknown", not a role this table has yet to map.
    if role_num == ATSPI_ROLE_UNKNOWN {
        return Role::Unknown;
    }
    // Number 0 with no name is what a failed role read defaults to. When the
    // caller's deadline cut that read short, there is no answer to map: the
    // cut is recorded and core discards the snapshot as the deadline's
    // expiry, so naming it unmapped would only trip `strict-roles` (#531).
    if role_num == 0 && role_name.is_empty() && deadline_cut() {
        return Role::Unknown;
    }
    xa11y_core::unknown_role(&format!(
        "AT-SPI role number {role_num}, role name {role_name:?}"
    ))
}

/// Whether this thread's deadline has passed and cut a call short.
fn deadline_cut() -> bool {
    xa11y_core::Deadline::current().is_some_and(|d| d.is_expired() && d.cut_short().is_some())
}

/// Map AT-SPI2 role name to xa11y Role.
/// Test-only: production code goes through [`role_from_atspi`].
#[cfg(test)]
pub(crate) fn map_atspi_role(role_name: &str) -> Role {
    try_map_atspi_role(role_name).unwrap_or_else(|| xa11y_core::unknown_role(role_name))
}

/// [`map_atspi_role`] without the unknown-role arm: `None` for a name the
/// table does not know.
fn try_map_atspi_role(role_name: &str) -> Option<Role> {
    Some(match role_name.to_lowercase().as_str() {
        "application" => Role::Application,
        "window" | "frame" => Role::Window,
        "dialog" | "file chooser" => Role::Dialog,
        "alert" | "notification" | "info bar" => Role::Alert,
        "push button" | "push button menu" => Role::Button,
        "toggle button" | "switch" => Role::Switch,
        "check box" | "check menu item" => Role::CheckBox,
        "radio button" | "radio menu item" => Role::RadioButton,
        "entry" | "password text" => Role::TextField,
        "spin button" | "spinbutton" => Role::SpinButton,
        // "textbox" is the ARIA role name returned by WebKit2GTK for both
        // <input type="text"> and <textarea>.  Map to TextArea here so the
        // multi-line refinement below can downgrade single-line ones to TextField.
        // "embedded" is WebKit2GTK's numeric-path equivalent (role 78);
        // "terminal" is VTE — text is reachable via the Text interface.
        "text" | "textbox" | "embedded" | "terminal" => Role::TextArea,
        "label" | "static" | "caption" => Role::StaticText,
        "combo box" | "combobox" => Role::ComboBox,
        // "listbox" is the ARIA role name returned by WebKit2GTK for role="listbox".
        "list" | "list box" | "listbox" => Role::List,
        "list item" => Role::ListItem,
        "menu" | "popup menu" => Role::Menu,
        "menu item" | "tearoff menu item" => Role::MenuItem,
        "menu bar" => Role::MenuBar,
        "page tab" => Role::Tab,
        "page tab list" => Role::TabGroup,
        "table" | "tree table" => Role::Table,
        "table row" => Role::TableRow,
        // Bare "column header"/"row header" are WebKit's <th> and GTK
        // column-view headers; the "table …" pair is the classic toolkit one.
        "table cell"
        | "table column header"
        | "table row header"
        | "column header"
        | "row header" => Role::TableCell,
        "tool bar" => Role::Toolbar,
        "scroll bar" => Role::ScrollBar,
        "slider" => Role::Slider,
        "image" | "icon" | "desktop icon" => Role::Image,
        "link" => Role::Link,
        "panel" | "section" | "form" | "filler" | "viewport" | "scroll pane" | "paragraph"
        | "header" | "footer" | "grouping" | "block quote" | "redundant object" | "tree"
        | "comment" | "title bar" | "calendar" => Role::Group,
        "progress bar" | "level bar" => Role::ProgressBar,
        "tree item" => Role::TreeItem,
        "document web"
        | "document frame"
        | "document spreadsheet"
        | "document presentation"
        | "document text"
        | "document email" => Role::WebArea,
        "heading" => Role::Heading,
        "separator" => Role::Separator,
        "split pane" => Role::SplitGroup,
        "tooltip" | "tool tip" => Role::Tooltip,
        "status bar" | "statusbar" => Role::Status,
        "landmark" | "navigation" => Role::Landmark,
        _ => return None,
    })
}

/// `AtspiRole::PasswordText` — the numeric role of a password entry.
const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;

/// Whether an AT-SPI role, by name or number, is `PasswordText`.
///
/// Both forms are accepted because bridges disagree on which they fill in:
/// AccessKit reports an empty role name and only the number, GTK both. The
/// mapped `Role` cannot answer this, since `PasswordText` maps to
/// `TextField` so `text_field` selectors keep matching password entries.
pub(crate) fn is_password_role(role_name: &str, role_num: u32) -> bool {
    role_num == ATSPI_ROLE_PASSWORD_TEXT || role_name.eq_ignore_ascii_case("password text")
}

/// Whether an object is a password entry or gave no role at all, by number
/// (0 when unread) or by name. An object that could be one keeps its contents
/// unread while protected content reads are off.
pub(crate) fn may_be_password_role(role_name: &str, role_num: u32) -> bool {
    is_password_role(role_name, role_num) || (role_num == 0 && role_name.is_empty())
}

/// `AtspiRole::Frame` — the numeric role a top-level window frame reports.
///
/// Named because `is_dock_frame` needs the number itself: the table below
/// folds `Frame` and `Window` (69) into the same `Role::Window`, and a panel
/// registers only as the former. `test_frame_role_number_is_the_atspi_frame_role`
/// pins it against the AtspiRole enum the tests carry.
const ATSPI_ROLE_FRAME: u32 = 23;

/// `AtspiRole::Application`.
const ATSPI_ROLE_APPLICATION: u32 = 75;

/// `AtspiRole::Unknown`.
const ATSPI_ROLE_UNKNOWN: u32 = 67;

/// Map AT-SPI2 numeric role (AtspiRole enum) to xa11y Role.
/// Values from atspi-common Role enum (repr(u32)).
/// Test-only: production code goes through [`role_from_atspi`].
#[cfg(test)]
pub(crate) fn map_atspi_role_number(role: u32) -> Role {
    try_map_atspi_role_number(role)
        .unwrap_or_else(|| xa11y_core::unknown_role(&format!("AT-SPI role number {role}")))
}

/// [`map_atspi_role_number`] without the unknown-role arm: `None` for a
/// number the table does not map, including `Invalid` (0, also what an
/// unreadable role defaults to) and `Unknown` (67), so the caller can fall
/// back to the name.
pub(crate) fn try_map_atspi_role_number(role: u32) -> Option<Role> {
    Some(match role {
        2 => Role::Alert,    // Alert
        5 => Role::Group,    // Calendar (mirrors UIA CalendarControlType)
        7 => Role::CheckBox, // CheckBox
        8 => Role::CheckBox, // CheckMenuItem
        // Bare ColumnHeader/RowHeader (10/47): WebKit and GTK emit these for
        // <th> / column-view header cells, distinct from the
        // TableColumnHeader/TableRowHeader pair (57/58) below.
        10 => Role::TableCell,                       // ColumnHeader
        11 => Role::ComboBox,                        // ComboBox
        13 => Role::Image,                           // DesktopIcon
        16 => Role::Dialog,                          // Dialog
        19 => Role::Dialog,                          // FileChooser
        20 => Role::Group,                           // Filler
        23 => Role::Window,                          // Frame
        26 => Role::Image,                           // Icon
        27 => Role::Image,                           // Image
        29 => Role::StaticText,                      // Label
        31 => Role::List,                            // List
        32 => Role::ListItem,                        // ListItem
        33 => Role::Menu,                            // Menu
        34 => Role::MenuBar,                         // MenuBar
        35 => Role::MenuItem,                        // MenuItem
        37 => Role::Tab,                             // PageTab
        38 => Role::TabGroup,                        // PageTabList
        39 => Role::Group,                           // Panel
        ATSPI_ROLE_PASSWORD_TEXT => Role::TextField, // PasswordText; see `is_password_role`
        41 => Role::Menu,                            // PopupMenu
        42 => Role::ProgressBar,                     // ProgressBar
        43 => Role::Button,                          // Button (push button)
        44 => Role::RadioButton,                     // RadioButton
        45 => Role::RadioButton,                     // RadioMenuItem
        47 => Role::TableCell,                       // RowHeader
        48 => Role::ScrollBar,                       // ScrollBar
        49 => Role::Group,                           // ScrollPane
        50 => Role::Separator,                       // Separator
        51 => Role::Slider,                          // Slider
        52 => Role::SpinButton,                      // SpinButton
        53 => Role::SplitGroup,                      // SplitPane
        54 => Role::Status,                          // StatusBar
        55 => Role::Table,                           // Table
        56 => Role::TableCell,                       // TableCell
        57 => Role::TableCell,                       // TableColumnHeader
        58 => Role::TableCell,                       // TableRowHeader
        59 => Role::MenuItem,                        // TearoffMenuItem
        60 => Role::TextArea, // Terminal (VTE and friends — text via the Text interface)
        61 => Role::TextArea, // Text
        62 => Role::Switch,   // ToggleButton
        63 => Role::Toolbar,  // ToolBar
        64 => Role::Tooltip,  // ToolTip
        65 => Role::Group,    // Tree
        66 => Role::Table,    // TreeTable
        68 => Role::Group,    // Viewport
        69 => Role::Window,   // Window
        // Text-document containers WebKit emits for plain markup: a bare
        // <p> (no ARIA naming) is Paragraph; header/footer/caption/block
        // quote come from the matching HTML elements. Containers normalize
        // to Group, caption to StaticText, mirroring the by-name map.
        71 => Role::Group,       // Header
        72 => Role::Group,       // Footer
        73 => Role::Group,       // Paragraph
        75 => Role::Application, // Application
        78 => Role::TextArea, // Embedded — WebKit2GTK uses this for <input type="text"> and <textarea>;
        // multi-line refinement below downgrades single-line ones to TextField
        79 => Role::TextField,  // Entry
        81 => Role::StaticText, // Caption
        82 => Role::WebArea,    // DocumentFrame
        83 => Role::Heading,    // Heading
        85 => Role::Group,      // Section
        86 => Role::Group,      // RedundantObject
        87 => Role::Group,      // Form
        88 => Role::Link,       // Link
        90 => Role::TableRow,   // TableRow
        91 => Role::TreeItem,   // TreeItem
        // Document roots (92-96): LibreOffice exposes spreadsheet /
        // presentation / text / email documents with these; all normalize to
        // WebArea alongside DocumentFrame/DocumentWeb above.
        92 => Role::WebArea,      // DocumentSpreadsheet
        93 => Role::WebArea,      // DocumentPresentation
        94 => Role::WebArea,      // DocumentText
        95 => Role::WebArea,      // DocumentWeb
        96 => Role::WebArea,      // DocumentEmail
        97 => Role::Group,        // Comment (ARIA comment container)
        98 => Role::List,         // ListBox — WebKit2GTK emits this for <ul role="listbox">
        99 => Role::Group,        // Grouping
        101 => Role::Alert,       // Notification
        102 => Role::Alert,       // InfoBar (GtkInfoBar message strip)
        103 => Role::ProgressBar, // LevelBar (GtkLevelBar)
        104 => Role::Group,       // TitleBar (mirrors UIA TitleBar)
        105 => Role::Group,       // BlockQuote
        110 => Role::Landmark,
        116 => Role::StaticText, // Static
        129 => Role::Button,     // PushButtonMenu
        130 => Role::Switch,     // Switch (AT-SPI 2.56+)
        _ => return None,
    })
}

/// Depth cap for the GTK press-fallback BFS. Wrapper patterns nest at most
/// two levels (e.g. `AdwSplitButton` → inner toggle-button → inner label);
/// depth 3 covers them with headroom without letting the walk wander.
const GTK_FALLBACK_MAX_DEPTH: u32 = 3;

/// Hard cap on visited accessibles per fallback resolution. Defensive — the
/// depth cap already bounds typical cases to ≤ 20 nodes.
const GTK_FALLBACK_MAX_NODES: usize = 200;

/// Whether an AT-SPI2 role name represents an activatable widget we are
/// willing to invoke via the fallback path. Deliberately narrow: roles that
/// could carry destructive or misleading semantics (e.g. `label` with the
/// synthesised clipboard/selection actions) are excluded.
fn is_actionable_atspi_role(role: &str) -> bool {
    matches!(
        role,
        "push button"
            | "toggle button"
            | "check box"
            | "radio button"
            | "menu item"
            | "check menu item"
            | "radio menu item"
            | "link"
            | "page tab"
            | "tab"
            | "list item"
            | "tree item"
    )
}

/// Roles the BFS refuses to descend into. Static and decorative roles never
/// lead anywhere useful, and `label` in particular carries a fan-out of
/// text-editing actions (`clipboard.copy`, `selection.delete`, …) that we
/// must never reach via a press heuristic.
fn is_never_descend_atspi_role(role: &str) -> bool {
    matches!(
        role,
        "label" | "separator" | "image" | "icon" | "static" | "caption"
    )
}

/// Whether a top-level accessible is a desktop panel or dock: an AT-SPI2
/// `frame` (numeric role [`ATSPI_ROLE_FRAME`]) whose attribute set carries
/// `window-type:dock`.
///
/// The role arrives as the number `GetRole` reports rather than the
/// `GetRoleName` string: the numeric method is the one every AT-SPI object
/// implements. `map_atspi_role_number` is no help here — `Frame` (23) and
/// `Window` (69) both map to `Role::Window`, and only the former is what a
/// panel registers as.
///
/// `window-type` mirrors the window manager's `_NET_WM_WINDOW_TYPE` hint, so
/// it is set by the panel itself rather than inferred — an ordinary
/// application window carries `normal`, or no `window-type` at all.
fn is_dock_frame(role_number: u32, attributes: &HashMap<String, String>) -> bool {
    role_number == ATSPI_ROLE_FRAME && attributes.get("window-type").is_some_and(|t| t == "dock")
}

/// Whether an AT-SPI state set means "on screen".
///
/// `VISIBLE` only says the object *would* be shown if its ancestors were —
/// a widget in a hidden dialog, a collapsed panel or a minimised window keeps
/// it. `SHOWING` is the state that means it is actually drawn, so `visible`
/// requires it (issue #489). `VISIBLE` is still required alongside it: an
/// object a toolkit has explicitly hidden is not visible even if a stale
/// `SHOWING` lingers. Shared by the tree read and the event decoder so the
/// two never disagree.
pub(crate) fn atspi_visible(bits: u64) -> bool {
    bits & ATSPI_SHOWING != 0 && bits & ATSPI_VISIBLE != 0
}

const ATSPI_ICONIFIED: u64 = 1 << 15;
const ATSPI_SHOWING: u64 = 1 << 25;
const ATSPI_VISIBLE: u64 = 1 << 30;

/// Why a state set means "not on screen", as far as the bits alone say, or
/// `None` when it is on screen.
///
/// `ICONIFIED` (a minimized frame) and a cleared `VISIBLE` (an object its
/// toolkit hid) answer it. `VISIBLE` without `SHOWING` does not: the object
/// would be drawn if its ancestors were, so the answer is above it, and this
/// returns [`HiddenReason::Unknown`] for the tree read to settle with
/// [`LinuxProvider::ancestor_hidden_reason`]. The event decoder leaves it
/// `Unknown`, because a signal handler does not walk ancestors.
pub(crate) fn hidden_reason_from_bits(bits: u64) -> Option<HiddenReason> {
    if atspi_visible(bits) {
        None
    } else if bits & ATSPI_ICONIFIED != 0 {
        Some(HiddenReason::WindowMinimized)
    } else if bits & ATSPI_VISIBLE != 0 {
        Some(HiddenReason::Unknown)
    } else {
        Some(HiddenReason::NotShowing)
    }
}

/// How many ancestors [`LinuxProvider::ancestor_hidden_reason`] climbs
/// looking for a drawn one before it gives up and says `Unknown`.
const HIDDEN_REASON_MAX_WALK: usize = 32;

/// One ancestor's answers to what the hidden-reason climb asks of it.
#[derive(Clone)]
struct AncestorFacts {
    iconified: bool,
    /// `VISIBLE` and `SHOWING`.
    drawn: bool,
    /// Its role is a scrolling container ([`is_scrolling_container_role`]).
    scrolling: bool,
    /// Read only for a drawn ancestor. `None` without a Component or with
    /// sentinel extents.
    extents: Option<Rect>,
    /// Read only for an ancestor the climb passes through (neither drawn nor
    /// minimized). `None` at the root.
    parent: Option<AccessibleRef>,
}

/// [`AncestorFacts`] keyed by `(bus_name, path)`, shared by the elements
/// built in one provider call: every row of a long list climbs through the
/// same ancestors, which then cost one read each instead of one per row.
/// `None` records a failed read. Scoped to the call, so it never serves an
/// answer older than the snapshot it is part of.
#[derive(Default)]
struct AncestorMemo(Mutex<HashMap<AccessibleRef, Arc<OnceLock<Option<AncestorFacts>>>>>);

/// AT-SPI roles that scroll their content: `List` (31), `ScrollPane` (49),
/// `Table` (55), `Tree` (65), `TreeTable` (66), `Viewport` (68) and
/// `ListBox` (98). Several map to [`Role::Group`], so the raw number is what
/// says it.
fn is_scrolling_container_role(role: u32) -> bool {
    matches!(role, 31 | 49 | 55 | 65 | 66 | 68 | 98)
}

/// AT-SPI roles of the cells an item view lays out, and hides once they are
/// scrolled out: `ListItem` (32), `TableCell` (56), `TableRow` (90) and
/// `TreeItem` (91).
fn is_item_cell_role(role: u32) -> bool {
    matches!(role, 32 | 56 | 90 | 91)
}

/// `ScrolledOut` when the object lies entirely outside a drawn ancestor's
/// extents and a scrolling container was on the way to it; `NotShowing`
/// when either is missing; `Unknown` when the object's own bounds could not
/// be read.
fn clipped_reason(
    bounds: &Result<Option<Rect>>,
    viewport: Option<&Rect>,
    scrolling: bool,
) -> HiddenReason {
    match (bounds, viewport) {
        (Err(_), _) => HiddenReason::Unknown,
        (Ok(Some(bounds)), Some(viewport)) if scrolling && !shows_within(bounds, viewport) => {
            HiddenReason::ScrolledOut
        }
        _ => HiddenReason::NotShowing,
    }
}

/// Whether `inner` shows through `outer` at all: some area in common, or, for
/// a zero-width or zero-height `inner` (a separator), lying on or within
/// `outer`'s edges. The same rule as the Windows provider's scroll clip.
fn shows_within(inner: &Rect, outer: &Rect) -> bool {
    let (il, it) = (inner.x as i64, inner.y as i64);
    let (ir, ib) = (il + inner.width as i64, it + inner.height as i64);
    let (ol, ot) = (outer.x as i64, outer.y as i64);
    let (or, ob) = (ol + outer.width as i64, ot + outer.height as i64);
    if inner.width > 0 && inner.height > 0 {
        il < or && ol < ir && it < ob && ot < ib
    } else {
        il <= or && ol <= ir && it <= ob && ot <= ib
    }
}

/// The application object's path on every AT-SPI application connection.
const APP_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

/// Whether introspection `xml` declares `interface` on its node.
fn introspection_lists_interface(xml: &str, interface: &str) -> bool {
    xml.contains(&format!("<interface name=\"{interface}\""))
}

/// Application identity used by geometry, GTK liveness and Chromium bridge diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplicationToolkit {
    Gtk3,
    Gtk4,
    Chromium,
    Other,
    MissingApplicationInterface,
}

/// The [`ApplicationToolkit`] `Application.ToolkitName` / `Version` name.
fn classify_toolkit(name: &str, version: &str) -> ApplicationToolkit {
    if name.eq_ignore_ascii_case("Chromium") {
        return ApplicationToolkit::Chromium;
    }
    if !name.eq_ignore_ascii_case("GTK") {
        return ApplicationToolkit::Other;
    }
    match version.trim().split('.').next() {
        Some("3") => ApplicationToolkit::Gtk3,
        Some("4") => ApplicationToolkit::Gtk4,
        _ => ApplicationToolkit::Other,
    }
}

/// Turn a `Component.GetExtents` reply into bounds, or `None` when the reply
/// is a sentinel rather than a position.
///
/// Toolkits report an unrealised or off-screen widget as `INT32_MIN`
/// coordinates (GTK 3), a negative size (`-1,-1,-1,-1`) or `0x0`. Accepting
/// those as bounds put click targets and screenshot crops at -2147483648, so
/// they are "no bounds" (issue #489). A zero width *or* height alone (a
/// separator line) is a real, if thin, rectangle and is kept — the same rule
/// the Windows backend applies.
/// GTK 4 `WINDOW` extents, `rect`, as screen extents in physical pixels,
/// given the screen `origin` of the window's frame (physical pixels, from
/// [`WindowManager::x11_client_origin`]: the X11 client window's root
/// position plus the `_GTK_FRAME_EXTENTS` shadow, both of which X11 and GTK
/// report in device pixels). GTK 4 computes `WINDOW` extents from widget
/// bounds, which are logical (application) pixels, so they are scaled to
/// device pixels before the origin is added; the caller then converts the
/// sum to logical once, as it does SCREEN extents. Adding the two as they
/// come would mix units on a scaled (HiDPI) X11 session. `None` on
/// overflow.
fn gtk4_window_rect_to_screen(rect: Rect, origin: (i32, i32), scale: f64) -> Option<Rect> {
    let physical = rect.to_physical(scale);
    Some(Rect {
        x: physical.x.checked_add(origin.0)?,
        y: physical.y.checked_add(origin.1)?,
        ..physical
    })
}

fn extents_to_rect(x: i32, y: i32, w: i32, h: i32) -> Option<Rect> {
    if x == i32::MIN || y == i32::MIN || w < 0 || h < 0 || (w == 0 && h == 0) {
        return None;
    }
    Some(Rect {
        x,
        y,
        width: w as u32,
        height: h as u32,
    })
}

/// Whether a top-level window's AT-SPI state set means it exists for the
/// user: `VISIBLE` (mapped, or unmapped but not hidden: minimized or on
/// another workspace, where `SHOWING` is clear) or `ICONIFIED` (minimized).
/// A window with neither is a hidden toolkit object, not a window (issue
/// #492). `SHOWING` alone does not count, matching the provider's own
/// definition of a hidden element.
pub(crate) fn is_listable_top_level(bits: u64) -> bool {
    const ICONIFIED: u64 = 1 << 15;
    const VISIBLE: u64 = 1 << 30;
    bits & (VISIBLE | ICONIFIED) != 0
}

/// The `AtspiRelationType` number for a relation kind, or `None` for a kind
/// AT-SPI does not report (see the capability table).
fn atspi_relation_code(kind: RelationKind) -> Option<u32> {
    Some(match kind {
        RelationKind::LabelFor => 1,
        RelationKind::LabelledBy => 2,
        RelationKind::Controls => 3,
        RelationKind::ControlledBy => 4,
        RelationKind::MemberOf => 5,
        RelationKind::FlowsTo => 10,
        RelationKind::FlowsFrom => 11,
        RelationKind::DescriptionFor => 17,
        RelationKind::DescribedBy => 18,
        RelationKind::Details => 19,
        RelationKind::DetailsFor => 20,
        RelationKind::ErrorMessage => 21,
        RelationKind::ErrorFor => 22,
        RelationKind::Owns | RelationKind::Linked => return None,
        // `[[types.variant_coverage]]` holds this map to naming every kind.
        _ => return None,
    })
}

/// The D-Bus error a peer answers for an object path it no longer serves.
const UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";
/// The D-Bus error for a call the object does not serve. GDBus also answers
/// it for a path that is gone.
const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";

/// Classify the structured reply before rendering it. `UnknownObject` means
/// this exact accessible was destroyed, not that the peer timed out or that
/// `GetChildren` is unimplemented; `settle_unknown_children` decides an ambiguous
/// `UnknownMethod` first. A departed peer means its process exited.
/// Direct reads retain the stale-element error; live traversals prune a
/// destroyed object through `live_atspi_children`.
fn children_call_error(err: zbus::Error, aref: &AccessibleRef) -> Error {
    match &err {
        zbus::Error::MethodError(name, ..) if name.as_str() == UNKNOWN_OBJECT => Error::stale(
            xa11y_core::StaleReason::Removed,
            format!("{}{}", aref.bus_name, aref.path),
        ),
        _ if is_peer_gone(&err) => Error::stale(
            xa11y_core::StaleReason::ProcessExited,
            format!("{}{}", aref.bus_name, aref.path),
        ),
        _ => Error::platform(-1, format!("GetChildren failed: {err}")),
    }
}

/// AT-SPI `READ_ONLY` (`AtspiStateType` 43) and `EDITABLE` (7).
const STATE_READ_ONLY: u64 = 1 << 43;
const STATE_EDITABLE: u64 = 1 << 7;

/// Whether an element's state bits allow a text write: `EDITABLE` set and
/// `READ_ONLY` clear.
fn text_writable(bits: u64) -> bool {
    bits & STATE_EDITABLE != 0 && bits & STATE_READ_ONLY == 0
}

/// `InsertText`'s `length` for `text` under `toolkit` (see
/// `LinuxProvider::insert_text_length`). Saturates rather than wrapping for
/// text longer than `i32::MAX` units.
fn insert_text_length_for(toolkit: Option<&str>, text: &str) -> i32 {
    let units = match toolkit {
        Some(t) if t.eq_ignore_ascii_case("Qt") => text.encode_utf16().count(),
        _ => text.len(),
    };
    i32::try_from(units).unwrap_or(i32::MAX)
}

/// Decode the boolean reply of an AT-SPI write (`EditableText.*`,
/// `Text.SetSelection`). `FALSE` is the toolkit refusing the request, so it
/// is an error naming the call and the element, never `Ok` (issue #486).
/// `call` is the qualified member, e.g. `"EditableText.InsertText"`.
fn atspi_bool_reply(
    reply: zbus::Message,
    call: &str,
    target: &AccessibleRef,
    element: &ElementData,
) -> Result<()> {
    let applied: bool = reply
        .body()
        .deserialize()
        .map_err(|e| Error::platform(-1, format!("{call} reply decode failed: {e}")))?;
    if applied {
        Ok(())
    } else {
        Err(Error::platform(
            -1,
            format!(
                "{call} on {} {}{} returned FALSE: the toolkit refused it",
                element.role, target.bus_name, target.path
            ),
        ))
    }
}

/// Re-classify an error raised by a step that ran after `done` had already
/// mutated the application.
///
/// A pre-dispatch-class error (`TextValueNotSupported`, `ActionNotSupported`,
/// ...) describes the later step, but the earlier one went through, so
/// reporting `NotDelivered` would invite a retry on top of a changed field.
/// Such an error becomes a `Platform` error, which reads as `Unknown`, and the
/// message keeps the original reason. Errors that are already `Unknown` pass
/// through untouched.
pub(crate) fn unknown_after_mutation(e: Error, done: &str) -> Error {
    if e.delivery() == xa11y_core::Delivery::Unknown {
        return e;
    }
    Error::platform(
        -1,
        format!("{e}, after {done} had already changed the element"),
    )
}

/// Map a failed `EditableText` call. A missing member or interface is
/// [`Error::TextValueNotSupported`] (common on Chromium, whose URL bar only
/// exposes read-only `Text`; issue #101); anything else, including no reply,
/// is a platform error naming the method and the object — the write may or
/// may not have landed, and that is not success.
fn editable_text_call_error(method: &str, e: zbus::Error, target: &AccessibleRef) -> Error {
    if is_unimplemented(&e) {
        Error::text_value_not_supported()
    } else {
        Error::platform(
            -1,
            format!(
                "EditableText.{method} on {}{} failed: {e}",
                target.bus_name, target.path
            ),
        )
    }
}

/// Whether a property read failed because the property (or its interface)
/// does not exist on the object — an answer, not a failure. Property reads
/// go through `org.freedesktop.DBus.Properties`, whose error replies zbus
/// surfaces as a structured `fdo::Error`.
fn is_property_absent(err: &zbus::Error) -> bool {
    const ABSENT: [&str; 3] = [
        "org.freedesktop.DBus.Error.UnknownProperty",
        "org.freedesktop.DBus.Error.UnknownInterface",
        "org.freedesktop.DBus.Error.UnknownMethod",
    ];
    match err {
        zbus::Error::FDO(e) => ABSENT.contains(&zbus::DBusError::name(e.as_ref()).as_str()),
        zbus::Error::MethodError(name, ..) => ABSENT.contains(&name.as_str()),
        _ => false,
    }
}

/// `UnknownMethod` / `UnknownInterface`: the object exists but does not
/// implement the call. Narrower than [`is_absent_member`], which also counts
/// `UnknownObject` — for a write, a destroyed target is a stale element, not
/// an element that cannot take text.
fn is_unimplemented(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, ..) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
        ),
        _ => false,
    }
}

/// `rayon::join`, with the caller's open [`Deadline`](xa11y_core::Deadline)
/// carried into both halves. Either half may run on a pool thread, where no
/// deadline is open, and its D-Bus reads would then wait their full
/// [`ATSPI_METHOD_TIMEOUT`] past the caller's timeout.
fn join_carrying_deadline<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    let left = xa11y_core::Deadline::current();
    let right = left.clone();
    rayon::join(
        move || xa11y_core::Deadline::scope_opt(left, a),
        move || xa11y_core::Deadline::scope_opt(right, b),
    )
}

/// Wrap a `par_iter` closure so each item runs under the caller's open
/// deadline, for the reason [`join_carrying_deadline`] gives.
fn carry_deadline<T, R>(f: impl Fn(T) -> R + Sync + Send) -> impl Fn(T) -> R + Sync + Send {
    let deadline = xa11y_core::Deadline::current();
    move |item| xa11y_core::Deadline::scope_opt(deadline.clone(), || f(item))
}

/// A Flatpak proxy can own the AT-SPI connection. Its PID takes
/// precedence even when the adapter reports another live process.
fn resolved_app_pid(connection: Option<u32>, adapter: impl FnOnce() -> Option<u32>) -> Option<u32> {
    connection.or_else(adapter)
}

/// The reads [`identify_foreground`] makes, so its rule can be tested
/// without a bus or a window manager.
trait ForegroundReads {
    /// A registered application.
    type App;
    /// One of its top-level windows.
    type Window;
    /// The application's bus-connection pid.
    fn app_pid(&self, app: &Self::App) -> Option<u32>;
    /// Its top-level windows that report `ACTIVE`, counting every window
    /// read into `examined`.
    fn active_windows(&self, app: &Self::App, examined: &mut usize) -> Result<Vec<Self::Window>>;
    /// A window's accessible name; `None` when it is gone.
    fn window_name(&self, window: &Self::Window) -> Result<Option<String>>;
    /// The application's data; `None` when it left the bus.
    fn app_data(&self, app: &Self::App, pid: Option<u32>) -> Result<Option<ElementData>>;
    /// The application, for a diagnosis.
    fn describe(&self, app: &Self::App) -> String;
}

impl ForegroundReads for LinuxProvider {
    type App = AccessibleRef;
    type Window = AccessibleRef;

    fn app_pid(&self, app: &AccessibleRef) -> Option<u32> {
        self.get_app_pid(app)
    }

    fn active_windows(
        &self,
        app: &AccessibleRef,
        examined: &mut usize,
    ) -> Result<Vec<AccessibleRef>> {
        LinuxProvider::active_windows(self, app, examined)
    }

    fn window_name(&self, window: &AccessibleRef) -> Result<Option<String>> {
        self.read_app_name(window)
    }

    fn app_data(&self, app: &AccessibleRef, pid: Option<u32>) -> Result<Option<ElementData>> {
        self.foreground_app_data(app, pid)
    }

    fn describe(&self, app: &AccessibleRef) -> String {
        format!("{}{}", app.bus_name, app.path)
    }
}

/// The foreground application among `apps`, given what the window manager
/// reports as the active window. The rule is documented on
/// `focused_app` in the `Provider` impl.
fn identify_foreground<R: ForegroundReads>(
    reads: &R,
    apps: &[R::App],
    active: ActiveWindow,
) -> Result<ElementData> {
    let mut windows_examined = 0usize;
    let not_matched = |observed: String| {
        Err(Error::selector_not_matched("focused application")
            .diagnose(xa11y_core::Diagnosis::new().last_observed(observed)))
    };

    let (window, wm_pid, title) = match active {
        ActiveWindow::NotReported => {
            for app in apps {
                if reads.active_windows(app, &mut windows_examined)?.is_empty() {
                    continue;
                }
                if let Some(data) = reads.app_data(app, None)? {
                    return Ok(data);
                }
            }
            return not_matched(format!(
                "no window-manager active window; none of the {windows_examined} top-level \
                 windows of {} AT-SPI applications reports ACTIVE",
                apps.len()
            ));
        }
        ActiveWindow::Destroyed { window } => {
            return not_matched(format!(
                "_NET_ACTIVE_WINDOW names window {window:#x}, which no longer exists (the \
                 focused window closed and the window manager has not named another yet)"
            ));
        }
        ActiveWindow::Window { window, pid, title } => (window, pid, title),
    };

    // Rule 1: by pid.
    let pids: Vec<(&R::App, Option<u32>)> =
        apps.iter().map(|app| (app, reads.app_pid(app))).collect();
    if let Some(wm_pid) = wm_pid {
        let owners: Vec<_> = pids.iter().filter(|(_, p)| *p == Some(wm_pid)).collect();
        if !owners.is_empty() {
            for &&(app, pid) in &owners {
                if reads.active_windows(app, &mut windows_examined)?.is_empty() {
                    continue;
                }
                if let Some(data) = reads.app_data(app, pid)? {
                    return Ok(data);
                }
            }
            return not_matched(format!(
                "_NET_ACTIVE_WINDOW names window {window:#x} of pid {wm_pid}; {} of {} \
                 AT-SPI applications have that pid, and none of their {windows_examined} \
                 top-level windows reports ACTIVE (an ACTIVE window of another application \
                 is not the foreground)",
                owners.len(),
                apps.len()
            ));
        }
    }

    // Rule 2: no application has the window's pid, so match by title.
    let pid_mismatch = format!(
        "_NET_ACTIVE_WINDOW names window {window:#x} {}, and no AT-SPI application has \
         that pid (their bus-connection pids: {}). A Flatpak app's bus connection is \
         xdg-dbus-proxy's and an ssh -X client's _NET_WM_PID is a remote pid, so the pids \
         need not line up",
        match wm_pid {
            Some(pid) => format!("with _NET_WM_PID {pid}"),
            None => "without a _NET_WM_PID".to_string(),
        },
        describe_pids(pids.iter().map(|(_, p)| *p)),
    );
    let Some(title) = title else {
        return not_matched(format!(
            "{pid_mismatch}; the window has no _NET_WM_NAME to identify its application by \
             instead"
        ));
    };
    let mut owners = Vec::new();
    for &(app, pid) in &pids {
        for w in reads.active_windows(app, &mut windows_examined)? {
            if reads.window_name(&w)?.as_deref() == Some(title.as_str()) {
                owners.push((app, pid));
                break;
            }
        }
    }
    match owners.as_slice() {
        [(app, pid)] => {
            log::debug!(
                "foreground app identified by title {title:?}: window {window:#x}'s pid \
                 ({wm_pid:?}) matches no AT-SPI application"
            );
            match reads.app_data(app, *pid)? {
                Some(data) => Ok(data),
                None => not_matched(format!(
                    "{pid_mismatch}; the one application with an ACTIVE window titled \
                     {title:?} ({}) left the bus before it could be read",
                    reads.describe(app)
                )),
            }
        }
        [] => not_matched(format!(
            "{pid_mismatch}; none of the {windows_examined} top-level windows of {} AT-SPI \
             applications is ACTIVE and titled {title:?}",
            apps.len()
        )),
        several => not_matched(format!(
            "{pid_mismatch}; {} applications have an ACTIVE window titled {title:?} \
             (bus-connection pids: {}), so the window's owner is ambiguous",
            several.len(),
            describe_pids(several.iter().map(|(_, p)| *p)),
        )),
    }
}

/// The pids of AT-SPI applications for a diagnosis: sorted, deduplicated,
/// at most 16 listed with a count of the rest, and how many had none.
fn describe_pids(pids: impl Iterator<Item = Option<u32>>) -> String {
    const LISTED: usize = 16;
    let mut known = Vec::new();
    let mut unknown = 0usize;
    for pid in pids {
        match pid {
            Some(pid) => known.push(pid),
            None => unknown += 1,
        }
    }
    known.sort_unstable();
    known.dedup();
    let mut out = known
        .iter()
        .take(LISTED)
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if known.len() > LISTED {
        out.push_str(&format!(" and {} more", known.len() - LISTED));
    }
    if out.is_empty() {
        out.push_str("none");
    }
    if unknown > 0 {
        out.push_str(&format!("; {unknown} without a resolvable pid"));
    }
    out
}

/// Whether a failed D-Bus call is the connection's method timeout expiring
/// (see [`ATSPI_METHOD_TIMEOUT`]): zbus reports it as an I/O error of kind
/// `TimedOut`, distinct from a peer's own `org.freedesktop.DBus.Error.*` reply.
///
/// A property *write* reports its failure wrapped in an `fdo::Error`
/// (`bounded::Proxy::set_property`), so the wrapped error is checked too.
fn is_timeout(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::InputOutput(io) => io.kind() == std::io::ErrorKind::TimedOut,
        zbus::Error::FDO(fdo) => {
            matches!(&**fdo, zbus::fdo::Error::ZBus(inner) if is_timeout(inner))
        }
        _ => false,
    }
}

/// The scheduler state of a process, read from the third field of
/// `/proc/<pid>/stat`. `None` when the process is gone or the file is not
/// readable.
fn read_process_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_process_state(&stat)
}

/// Parse the state field out of a `/proc/<pid>/stat` line. The command name
/// in field two is parenthesised and may itself contain spaces or `)`, so the
/// state is the first token after the *last* `)`.
fn parse_process_state(stat: &str) -> Option<char> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().next()?.chars().next()
}

/// Render a `/proc` state letter as the reason a process might not answer.
fn describe_process_state(state: char) -> &'static str {
    match state {
        'T' => "stopped (SIGSTOP or job control); it cannot answer until it receives SIGCONT",
        't' => "stopped by a debugger (tracing stop)",
        'D' => "in uninterruptible sleep (blocked on I/O)",
        'Z' => "a zombie (exited but not yet reaped)",
        'R' | 'S' => {
            "running, so its event loop is busy or deadlocked rather than the process being \
             stopped"
        }
        _ => "in an unrecognised scheduler state",
    }
}

/// How long the pid lookup for a deadline expiry's diagnosis may take. The
/// bus daemon answers it even when the application cannot.
const PEER_DIAGNOSIS_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// The pending call of a deadline expiry: what was called, on which object
/// of which application, and what `/proc` says about the process.
fn pending_peer_call(
    aref: &AccessibleRef,
    call: &str,
    pid: Option<u32>,
    state: Option<char>,
) -> String {
    let call = format!("{call} on {} ({})", aref.path, aref.bus_name);
    match (pid, state) {
        (Some(pid), Some(state)) => {
            format!("{call}; process {pid} is {}", describe_process_state(state))
        }
        (Some(pid), None) => format!("{call}; process {pid} has no readable /proc entry"),
        (None, _) => call,
    }
}

/// Build the timeout error for an application that did not answer `call`.
///
/// Kept free of D-Bus so its wording is unit-testable: the diagnosis names
/// the call, the bus name and object, the pid and what `/proc` says about the
/// process — everything a caller needs to decide whether to skip, retry, or
/// `SIGCONT` the app without re-running under logging (tenet 6).
pub(crate) fn unresponsive_peer_error(
    aref: &AccessibleRef,
    call: &str,
    pid: Option<u32>,
    state: Option<char>,
) -> Error {
    let who = match pid {
        Some(pid) => format!("AT-SPI application {} (pid {pid})", aref.bus_name),
        None => format!("AT-SPI application {} (pid unknown)", aref.bus_name),
    };
    let observed = match (pid, state) {
        (Some(pid), Some(state)) => format!(
            "no reply to {call} on {} within {:?}; process {pid} is {}",
            aref.path,
            ATSPI_METHOD_TIMEOUT,
            describe_process_state(state)
        ),
        (Some(pid), None) => format!(
            "no reply to {call} on {} within {:?}; process {pid} has no readable /proc entry",
            aref.path, ATSPI_METHOD_TIMEOUT
        ),
        (None, _) => format!(
            "no reply to {call} on {} within {:?}",
            aref.path, ATSPI_METHOD_TIMEOUT
        ),
    };
    Error::timeout(ATSPI_METHOD_TIMEOUT).diagnose(
        xa11y_core::Diagnosis::new()
            .condition(format!("{who} to answer {call}"))
            .last_observed(observed),
    )
}

/// D-Bus error names that mean the member was never there, as opposed to the
/// call having failed.
///
/// A reply of `UnknownMethod` / `UnknownInterface` / `UnknownObject` is the
/// bus answering the question: this object does not implement that. AT-SPI
/// bridges implement the interface partially — AccessKit's serves `GetRole`
/// and `GetLocalizedRoleName` but no `GetRoleName` at all — so a caller that
/// reads absence as failure fails on a perfectly healthy desktop.
const ABSENT_MEMBER_ERRORS: [&str; 3] = [
    "org.freedesktop.DBus.Error.UnknownMethod",
    "org.freedesktop.DBus.Error.UnknownInterface",
    "org.freedesktop.DBus.Error.UnknownObject",
];

/// D-Bus error names that mean the *peer* is gone, as opposed to the call
/// having failed.
///
/// The shell scan reads every top-level of every application on the bus, and an
/// application that quits between `list_apps()` and those reads answers with
/// one of these. That is genuine absence — the process and its surfaces are
/// gone — not a failure to hide (tenet 1): there is nothing left to report and
/// nothing a caller could do about it. An application that quits while a call
/// to it is pending gets `NoReply` instead, which [`left_bus`] tells apart from
/// a hung or broken application; those stay failures.
///
/// Kept separate from [`ABSENT_MEMBER_ERRORS`] because the two are different
/// axes — "this object does not implement that member" versus "this bus name
/// has no owner any more".
const PEER_GONE_ERRORS: [&str; 2] = [
    "org.freedesktop.DBus.Error.ServiceUnknown",
    "org.freedesktop.DBus.Error.NameHasNoOwner",
];

const NO_REPLY: &str = "org.freedesktop.DBus.Error.NoReply";

/// Whether a failed D-Bus call carries one of `names` as its structured error
/// name, never a substring of a formatted message.
fn error_named(err: &zbus::Error, names: &[&str]) -> bool {
    match err {
        zbus::Error::MethodError(name, ..) => names.contains(&name.as_str()),
        // Property reads go through `org.freedesktop.DBus.Properties`, whose
        // error replies zbus surfaces as a structured `fdo::Error` instead.
        zbus::Error::FDO(e) => names.contains(&e.name().as_str()),
        _ => false,
    }
}

/// Whether a failed D-Bus call means the peer left the bus before the call
/// was delivered (see [`PEER_GONE_ERRORS`]).
fn is_peer_gone(err: &zbus::Error) -> bool {
    error_named(err, &PEER_GONE_ERRORS)
}

/// Whether `err`, from a read made through `proxy`, means the application
/// left the bus.
///
/// `NoReply` alone does not say: the bus daemon sends it when the peer
/// disconnects with the call pending and when its own reply timeout expires,
/// and a peer can return it itself. A unique name is never reused, so after a
/// `NoReply` the bus's answer to `NameHasOwner` decides. Only for reads: a
/// write that got `NoReply` may have run before the application left.
pub(crate) fn left_bus(proxy: &Proxy<'_>, err: &zbus::Error) -> bool {
    is_peer_gone(err)
        // A failed owner query leaves `err` to be reported as it is.
        || (error_named(err, &[NO_REPLY]) && matches!(proxy.destination_has_owner(), Ok(false)))
}

/// Whether a failed read through `proxy` means the object or its application
/// is gone: an absent member (see [`is_absent_member`]; GDBus answers a
/// destroyed object with `UnknownMethod`) or a departed peer (see
/// [`left_bus`]). Only for members every accessible implements, where
/// absence can mean nothing else.
pub(crate) fn is_gone(proxy: &Proxy<'_>, err: &zbus::Error) -> bool {
    is_absent_member(err) || left_bus(proxy, err)
}

/// Whether a failed D-Bus call means the member is absent (see
/// [`ABSENT_MEMBER_ERRORS`]) rather than that the call failed.
///
/// `Proxy::call_method` surfaces an error *reply* as
/// `zbus::Error::MethodError`, which keeps the error name structured — so
/// this matches the name itself, never a substring of a formatted message.
/// Every other `zbus::Error` (no reply, a timeout, a service that left the
/// bus, a broken connection) is a genuine failure and stays one.
fn is_absent_member(err: &zbus::Error) -> bool {
    error_named(err, &ABSENT_MEMBER_ERRORS)
}

/// Re-word a classification failure so it names the top-level that would not
/// answer and the application that had just listed it.
///
/// The shell scan classifies a frame by two D-Bus reads, and either failing
/// aborts the listing rather than being read as "not a panel" (tenet 1). What
/// the raw `GetRole failed: …` does not say is *whose* window it was — which
/// is the whole of what a consumer needs to know to go look (tenet 6).
fn classify_failure(app: &ElementData, top: &AccessibleRef, err: Error) -> Error {
    let name = app.name.as_deref().unwrap_or("<unnamed>");
    let pid = app.pid.map(|p| format!(" pid={p}")).unwrap_or_default();
    Error::platform(
        match &err {
            Error::Platform { code, .. } => *code,
            _ => -1,
        },
        format!(
            "could not classify top-level {} of application \"{name}\"{pid} as a shell \
             surface: {err}",
            top.path
        ),
    )
}

/// Map an AT-SPI2 action name to its canonical `snake_case` xa11y action name.
///
/// Toolkit-specific aliases are normalised to the single canonical name:
///   "click" / "activate" / "press" / "invoke" / "dodefault" → "press"
///   "toggle" / "check" / "uncheck"            → "toggle"
///   "expand" / "open"                          → "expand"
///   "collapse" / "close"                       → "collapse"
///   "menu" / "showmenu" / "showcontextmenu" / "popup" / "show menu" → "show_menu"
///   "select"                                    → "select"
///   "increment"                                 → "increment"
///   "decrement"                                 → "decrement"
///
/// Returns `None` for unrecognised names.
fn map_atspi_action_name(action_name: &str) -> Option<String> {
    // Normalise by lowercasing and stripping underscores/spaces so that
    // "show_menu", "show menu", "showMenu" and "showContextMenu" all collapse
    // to the same canonical form. Chromium is the main motivator: it uses
    // `doDefault` as the default activation action on ~190 elements per
    // window (Back/Forward buttons, toolbar icons, menu items, sliders,
    // notifications) and `showContextMenu` as the context-menu action. The
    // previous table dropped both, leaving those elements with no `press`
    // mapping at all. See issue #101.
    let lower = action_name.to_lowercase();
    let collapsed: String = lower.chars().filter(|c| !matches!(c, '_' | ' ')).collect();
    let canonical = match collapsed.as_str() {
        "click" | "activate" | "press" | "invoke" | "dodefault" => "press",
        "toggle" | "check" | "uncheck" => "toggle",
        "expand" | "open" => "expand",
        "collapse" | "close" => "collapse",
        "select" => "select",
        "menu" | "showmenu" | "showcontextmenu" | "contextmenu" | "popup" => "show_menu",
        "increment" => "increment",
        "decrement" => "decrement",
        _ => return None,
    };
    Some(canonical.to_string())
}

/// Resolve AT-SPI's overloaded `menu` role using positive activation evidence.
///
/// GTK 3 reports both popup menu containers and submenu-bearing entries as
/// `menu`. Its entries implement Action with `click`, while the GtkMenu
/// container does not implement Action. Parentage and children cannot separate
/// the two: GTK reparents the popup under its owning entry and exposes submenu
/// items directly as children of that same entry.
pub(crate) fn refine_menu_role(role: Role, actions: &[String]) -> Role {
    if role == Role::Menu && actions.iter().any(|action| action == "press") {
        Role::MenuItem
    } else {
        role
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── focused_app: which application owns the active window ────────────

    /// One registered application: its name, bus-connection pid, and the
    /// names of its ACTIVE top-level windows.
    struct FakeApp {
        name: &'static str,
        pid: Option<u32>,
        active: Vec<&'static str>,
    }

    struct FakeRegistry(Vec<FakeApp>);

    impl ForegroundReads for FakeRegistry {
        type App = usize;
        type Window = &'static str;

        fn app_pid(&self, app: &usize) -> Option<u32> {
            self.0[*app].pid
        }

        fn active_windows(&self, app: &usize, examined: &mut usize) -> Result<Vec<&'static str>> {
            *examined += self.0[*app].active.len();
            Ok(self.0[*app].active.clone())
        }

        fn window_name(&self, window: &&'static str) -> Result<Option<String>> {
            Ok(Some((*window).to_string()))
        }

        fn app_data(&self, app: &usize, pid: Option<u32>) -> Result<Option<ElementData>> {
            let mut data = ElementData::for_role(Role::Application);
            data.name = Some(self.0[*app].name.to_string());
            data.pid = pid;
            Ok(Some(data))
        }

        fn describe(&self, app: &usize) -> String {
            self.0[*app].name.to_string()
        }
    }

    fn foreground(registry: &FakeRegistry, active: ActiveWindow) -> Result<ElementData> {
        let apps: Vec<usize> = (0..registry.0.len()).collect();
        identify_foreground(registry, &apps, active)
    }

    #[test]
    fn proxy_pid_takes_precedence_over_a_colliding_adapter_id() {
        let compositor = 4242;
        let proxy = resolved_app_pid(Some(10), || Some(compositor));
        assert_eq!(proxy, Some(10));
        assert_eq!(resolved_app_pid(None, || Some(30)), Some(30));
        assert_eq!(resolved_app_pid(None, || None), None);

        let registry = FakeRegistry(vec![
            FakeApp {
                name: "proxied",
                pid: proxy,
                active: vec!["Untitled"],
            },
            FakeApp {
                name: "other",
                pid: Some(30),
                active: vec!["Untitled"],
            },
        ]);
        let error = foreground(&registry, active_x11(Some(compositor), Some("Untitled")))
            .expect_err("neither same-title window proves ownership");
        assert!(observed(&error).contains("ambiguous"));
    }

    fn active_x11(pid: Option<u32>, title: Option<&str>) -> ActiveWindow {
        ActiveWindow::Window {
            window: 0x1a00003,
            pid,
            title: title.map(str::to_string),
        }
    }

    fn observed(err: &Error) -> String {
        assert!(matches!(err, Error::SelectorNotMatched { .. }), "{err:?}");
        err.diagnosis()
            .and_then(|d| d.last_observed.clone())
            .unwrap_or_default()
    }

    /// #680: xfwm4's off-screen window keeps another application ACTIVE.
    /// When an application has the active window's pid, only it can be the
    /// answer, and a same-titled ACTIVE window elsewhere is not consulted.
    #[test]
    fn foreground_by_pid_ignores_other_applications_active_windows() {
        let registry = FakeRegistry(vec![
            FakeApp {
                name: "xfwm4",
                pid: Some(10),
                active: vec!["Editor"],
            },
            FakeApp {
                name: "editor",
                pid: Some(20),
                active: vec!["Editor"],
            },
        ]);
        let app = foreground(&registry, active_x11(Some(20), Some("Editor"))).expect("by pid");
        assert_eq!(app.name.as_deref(), Some("editor"));
        assert_eq!(app.pid, Some(20));

        let idle = FakeRegistry(vec![
            FakeApp {
                name: "xfwm4",
                pid: Some(10),
                active: vec!["Editor"],
            },
            FakeApp {
                name: "editor",
                pid: Some(20),
                active: vec![],
            },
        ]);
        let err = foreground(&idle, active_x11(Some(20), Some("Editor")))
            .expect_err("the pid's owner has no ACTIVE window");
        assert!(observed(&err).contains("of pid 20"), "{err:?}");
    }

    /// A Flatpak app (bus pid is xdg-dbus-proxy's) or an ssh -X client: no
    /// application has the window's pid, so the ACTIVE window titled like
    /// the X window identifies the owner.
    #[test]
    fn foreground_by_title_when_no_application_has_the_pid() {
        let registry = FakeRegistry(vec![
            FakeApp {
                name: "stray",
                pid: Some(10),
                active: vec!["xfwm4 helper"],
            },
            FakeApp {
                name: "flatpak app",
                pid: Some(30),
                active: vec!["Notes"],
            },
        ]);
        let app = foreground(&registry, active_x11(Some(4242), Some("Notes"))).expect("by title");
        assert_eq!(app.name.as_deref(), Some("flatpak app"));
        // A window without _NET_WM_PID is matched the same way.
        let app = foreground(&registry, active_x11(None, Some("Notes"))).expect("no pid");
        assert_eq!(app.name.as_deref(), Some("flatpak app"));
    }

    /// When the pids do not line up and the title does not single out one
    /// application, nothing is guessed, and the diagnosis says why with the
    /// pids involved.
    #[test]
    fn foreground_mismatched_pid_without_a_unique_title_is_explained() {
        let registry = FakeRegistry(vec![
            FakeApp {
                name: "a",
                pid: Some(10),
                active: vec!["Untitled"],
            },
            FakeApp {
                name: "b",
                pid: Some(30),
                active: vec!["Untitled"],
            },
            FakeApp {
                name: "c",
                pid: None,
                active: vec![],
            },
        ]);
        let ambiguous = observed(
            &foreground(&registry, active_x11(Some(4242), Some("Untitled")))
                .expect_err("two same-titled windows"),
        );
        for needle in [
            "_NET_WM_PID 4242",
            "10, 30",
            "1 without a resolvable pid",
            "ambiguous",
        ] {
            assert!(ambiguous.contains(needle), "{needle}: {ambiguous}");
        }
        let unmatched = observed(
            &foreground(&registry, active_x11(Some(4242), Some("Terminal")))
                .expect_err("no ACTIVE window has the title"),
        );
        assert!(
            unmatched.contains("_NET_WM_PID 4242") && unmatched.contains("\"Terminal\""),
            "{unmatched}"
        );
        let untitled =
            observed(&foreground(&registry, active_x11(Some(4242), None)).expect_err("no title"));
        assert!(untitled.contains("no _NET_WM_NAME"), "{untitled}");
    }

    /// A destroyed active window is no foreground yet; without a window
    /// manager answer any application's ACTIVE window is.
    #[test]
    fn foreground_without_a_usable_active_window() {
        let registry = FakeRegistry(vec![
            FakeApp {
                name: "idle",
                pid: Some(10),
                active: vec![],
            },
            FakeApp {
                name: "busy",
                pid: Some(20),
                active: vec!["Main"],
            },
        ]);
        let gone = observed(
            &foreground(&registry, ActiveWindow::Destroyed { window: 0x1a00003 })
                .expect_err("destroyed"),
        );
        assert!(
            gone.contains("0x1a00003") && gone.contains("no longer exists"),
            "{gone}"
        );
        let app = foreground(&registry, ActiveWindow::NotReported).expect("any ACTIVE window");
        assert_eq!(app.name.as_deref(), Some("busy"));
    }

    #[test]
    fn describe_pids_is_sorted_bounded_and_counts_unknowns() {
        assert_eq!(
            describe_pids([None].into_iter()),
            "none; 1 without a resolvable pid"
        );
        assert_eq!(
            describe_pids([Some(3), Some(1), Some(3)].into_iter()),
            "1, 3"
        );
        let many = describe_pids((0..20).map(Some));
        assert!(many.ends_with("15 and 4 more"), "{many}");
    }

    // ── #486 / #493: EditableText writes ─────────────────────────────────

    fn bool_reply(value: bool) -> zbus::Message {
        let call = zbus::Message::method_call("/org/a11y/atspi/accessible/9", "InsertText")
            .expect("method-call builder")
            .serial(std::num::NonZeroU32::new(1).expect("nonzero"))
            .build(&())
            .expect("build method call");
        zbus::Message::method_return(&call.header())
            .expect("reply builder")
            .serial(std::num::NonZeroU32::new(2).expect("nonzero"))
            .build(&value)
            .expect("build reply")
    }

    fn text_target() -> (AccessibleRef, ElementData) {
        (
            AccessibleRef {
                bus_name: ":1.9".into(),
                path: "/org/a11y/atspi/accessible/9".into(),
            },
            ElementData::for_role(Role::TextField),
        )
    }

    #[test]
    fn false_editable_text_reply_is_an_error_naming_method_and_element() {
        let (target, element) = text_target();
        assert!(atspi_bool_reply(
            bool_reply(true),
            "EditableText.InsertText",
            &target,
            &element
        )
        .is_ok());
        let err = atspi_bool_reply(
            bool_reply(false),
            "EditableText.InsertText",
            &target,
            &element,
        )
        .expect_err("FALSE is the toolkit refusing the write");
        let msg = err.to_string();
        assert!(msg.contains("EditableText.InsertText"), "{msg}");
        assert!(msg.contains(":1.9/org/a11y/atspi/accessible/9"), "{msg}");
        assert!(msg.contains("FALSE"), "{msg}");
    }

    #[test]
    fn editable_text_call_errors_keep_the_reason() {
        let (target, _) = text_target();
        let unimplemented = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.UnknownInterface")
                .expect("error name"),
            None,
            bool_reply(true),
        );
        assert!(matches!(
            editable_text_call_error("InsertText", unimplemented, &target),
            Error::TextValueNotSupported { .. }
        ));
        // A destroyed object or an unanswered call is not "cannot take text".
        for name in [
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.NotSupported",
        ] {
            let e = zbus::Error::MethodError(
                zbus::names::OwnedErrorName::try_from(name).expect("error name"),
                None,
                bool_reply(true),
            );
            assert!(
                matches!(editable_text_call_error("InsertText", e, &target),
                    Error::Platform { message, .. } if message.contains(name)),
                "{name}"
            );
        }
    }

    #[test]
    fn a_failure_after_a_completed_step_is_never_not_delivered() {
        // set_value: DeleteText emptied the field, then InsertText answered
        // UnknownInterface. TextValueNotSupported alone would say "retry safe".
        assert_eq!(
            Error::text_value_not_supported().delivery(),
            xa11y_core::Delivery::NotDelivered
        );
        let e = unknown_after_mutation(Error::text_value_not_supported(), "DeleteText");
        assert_eq!(e.delivery(), xa11y_core::Delivery::Unknown);
        assert!(
            matches!(&e, Error::Platform { message, .. } if message.contains("DeleteText")),
            "{e:?}"
        );
        // Already-unknown errors are untouched.
        let platform = Error::platform(7, "x");
        assert!(matches!(
            unknown_after_mutation(platform, "DeleteText"),
            Error::Platform { code: 7, .. }
        ));
    }

    #[test]
    fn false_set_selection_reply_is_an_error() {
        let (target, element) = text_target();
        let err = atspi_bool_reply(
            bool_reply(false),
            "Text.SetSelection(2, 5)",
            &target,
            &element,
        )
        .expect_err("a refused selection is not success");
        assert!(err.to_string().contains("Text.SetSelection(2, 5)"), "{err}");
    }

    #[test]
    fn only_an_absent_toolkit_name_defaults_to_bytes() {
        let absent = zbus::Error::from(zbus::fdo::Error::UnknownProperty("ToolkitName".into()));
        assert!(is_property_absent(&absent));
        let absent = zbus::Error::from(zbus::fdo::Error::UnknownInterface("x".into()));
        assert!(is_property_absent(&absent));
        // A peer that did not answer, or answered with anything else, is not
        // "no toolkit" — it must not silently size Qt text in bytes.
        for e in [
            zbus::Error::from(zbus::fdo::Error::NoReply("hung".into())),
            zbus::Error::from(zbus::fdo::Error::ServiceUnknown("gone".into())),
            zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out",
            ))),
        ] {
            assert!(!is_property_absent(&e), "{e}");
        }
    }

    #[test]
    fn text_writes_require_editable_and_not_read_only() {
        assert!(text_writable(STATE_EDITABLE));
        assert!(!text_writable(0));
        assert!(!text_writable(STATE_READ_ONLY));
        assert!(!text_writable(STATE_EDITABLE | STATE_READ_ONLY));
        // READ_ONLY lives in the second state word (bit 43 = word 1, bit 11).
        assert_eq!(STATE_READ_ONLY >> 32, 1 << 11);
    }

    #[test]
    fn insert_text_length_uses_utf16_units_for_qt_only() {
        // ASCII: every convention agrees.
        assert_eq!(insert_text_length_for(Some("Qt"), "abc"), 3);
        assert_eq!(insert_text_length_for(Some("GTK"), "abc"), 3);
        // Accented: 1 UTF-16 unit, 2 UTF-8 bytes.
        assert_eq!(insert_text_length_for(Some("Qt"), "é"), 1);
        assert_eq!(insert_text_length_for(Some("GTK"), "é"), 2);
        // Non-BMP emoji: a surrogate pair in UTF-16, 4 bytes in UTF-8.
        assert_eq!(insert_text_length_for(Some("Qt"), "a😀"), 3);
        assert_eq!(insert_text_length_for(Some("qt"), "a😀"), 3);
        assert_eq!(insert_text_length_for(Some("GTK"), "a😀"), 5);
        // Unknown toolkit keeps libatspi's documented byte count.
        assert_eq!(insert_text_length_for(None, "a😀"), 5);
    }

    // ── #489: SHOWING and sentinel extents ───────────────────────────────

    #[test]
    fn visible_requires_showing() {
        const SHOWING: u64 = 1 << 25;
        const VISIBLE: u64 = 1 << 30;
        assert!(atspi_visible(VISIBLE | SHOWING));
        // Would be shown if its parents were — e.g. inside a hidden dialog.
        assert!(!atspi_visible(VISIBLE));
        assert!(!atspi_visible(SHOWING));
        assert!(!atspi_visible(0));
        // The event decoder uses the same rule.
        assert!(!crate::events::states_from_bits(VISIBLE, Role::Button, true, false).visible);
        assert!(
            crate::events::states_from_bits(VISIBLE | SHOWING, Role::Button, true, false).visible
        );
    }

    #[test]
    fn hidden_reason_from_bits_says_what_the_bits_can() {
        const ICONIFIED: u64 = 1 << 15;
        const SHOWING: u64 = 1 << 25;
        const VISIBLE: u64 = 1 << 30;
        assert_eq!(hidden_reason_from_bits(VISIBLE | SHOWING), None);
        assert_eq!(
            hidden_reason_from_bits(VISIBLE | ICONIFIED),
            Some(HiddenReason::WindowMinimized)
        );
        // Hidden by its toolkit.
        assert_eq!(
            hidden_reason_from_bits(SHOWING),
            Some(HiddenReason::NotShowing)
        );
        assert_eq!(hidden_reason_from_bits(0), Some(HiddenReason::NotShowing));
        // Would be drawn if its ancestors were: the answer is above it.
        assert_eq!(
            hidden_reason_from_bits(VISIBLE),
            Some(HiddenReason::Unknown)
        );
        // The event decoder agrees, and `Some` exactly when not visible.
        for bits in [0, VISIBLE, SHOWING, VISIBLE | SHOWING, VISIBLE | ICONIFIED] {
            let states = crate::events::states_from_bits(bits, Role::Button, true, false);
            assert_eq!(states.hidden_reason, hidden_reason_from_bits(bits));
            assert_eq!(states.visible, states.hidden_reason.is_none());
        }
    }

    #[test]
    fn shows_within_needs_area_in_common() {
        let viewport = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let at = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        assert!(shows_within(&at(10, 10, 20, 20), &viewport));
        // Partly inside still shows.
        assert!(shows_within(&at(90, 90, 20, 20), &viewport));
        // Touching the edge is not showing; beyond it is not either.
        assert!(!shows_within(&at(0, 100, 20, 20), &viewport));
        assert!(!shows_within(&at(0, 250, 20, 20), &viewport));
        assert!(!shows_within(&at(-30, 10, 20, 20), &viewport));
        // A separator on the edge shows; one beyond it does not.
        assert!(shows_within(&at(0, 100, 50, 0), &viewport));
        assert!(!shows_within(&at(0, 101, 50, 0), &viewport));
    }

    #[test]
    fn sentinel_extents_are_no_bounds() {
        assert_eq!(
            extents_to_rect(10, 20, 30, 40),
            Some(Rect {
                x: 10,
                y: 20,
                width: 30,
                height: 40
            })
        );
        // Off-screen to the left/top is a real position.
        assert!(extents_to_rect(-50, -5, 30, 40).is_some());
        assert_eq!(extents_to_rect(i32::MIN, i32::MIN, 0, 0), None);
        assert_eq!(extents_to_rect(i32::MIN, 0, 30, 40), None);
        assert_eq!(extents_to_rect(0, i32::MIN, 30, 40), None);
        assert_eq!(extents_to_rect(-1, -1, -1, -1), None);
        assert_eq!(extents_to_rect(5, 5, -3, 10), None);
        assert_eq!(extents_to_rect(5, 5, 0, 0), None);
        // N×0 and 0×N are thin but real (a separator), as on Windows.
        assert!(extents_to_rect(5, 5, 30, 0).is_some());
        assert!(extents_to_rect(5, 5, 0, 30).is_some());
    }

    /// GTK 4's WINDOW extents are logical; the X11 origin and GTK shadow are
    /// device pixels. On a 2x X11 session the extents are scaled up before
    /// the origin is added, so the later division by the scale lands on the
    /// logical screen position (origin / 2 + extents), not on
    /// (origin + extents) / 2.
    #[test]
    fn gtk4_window_extents_are_scaled_before_the_device_pixel_origin_is_added() {
        let window = Rect {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        };
        let physical = gtk4_window_rect_to_screen(window, (200, 100), 2.0).expect("no overflow");
        assert_eq!(
            physical,
            Rect {
                x: 220,
                y: 140,
                width: 60,
                height: 80,
            }
        );
        assert_eq!(
            physical.to_logical(2.0),
            Rect {
                x: 110,
                y: 70,
                width: 30,
                height: 40,
            }
        );
        // At 1x nothing changes.
        assert_eq!(
            gtk4_window_rect_to_screen(window, (200, 100), 1.0),
            Some(Rect {
                x: 210,
                y: 120,
                width: 30,
                height: 40,
            })
        );
        assert_eq!(gtk4_window_rect_to_screen(window, (i32::MAX, 0), 1.0), None);
    }

    // ── #485: role number before role name ───────────────────────────────

    #[test]
    fn role_number_wins_over_a_disagreeing_name() {
        // GTK 4: a window frame named "application" is a window, not a
        // nested application to flatten away.
        assert_eq!(
            role_from_atspi(ATSPI_ROLE_FRAME, "application"),
            Role::Window
        );
        // GTK 4 "text box" numbered as an entry / text.
        assert_eq!(role_from_atspi(79, "text box"), Role::TextField);
        assert_eq!(role_from_atspi(61, "text box"), Role::TextArea);
        // "generic" is no name we map, and the number answers first anyway.
        assert_eq!(role_from_atspi(39, "generic"), Role::Group);
        // The application number is still the application.
        assert_eq!(
            role_from_atspi(ATSPI_ROLE_APPLICATION, ""),
            Role::Application
        );
    }

    #[test]
    fn role_name_is_the_fallback_for_an_unmapped_number() {
        // AccessKit: numbers only, no names.
        assert_eq!(role_from_atspi(43, ""), Role::Button);
        // Unreadable role (defaults to 0, Invalid) with a readable name.
        assert_eq!(role_from_atspi(0, "push button"), Role::Button);
        // AtspiRole::Unknown defers to a known name…
        assert_eq!(
            role_from_atspi(ATSPI_ROLE_UNKNOWN, "check box"),
            Role::CheckBox
        );
        // …and is otherwise the platform's own "unknown", not an unmapped role
        // (this must not hit the strict-roles panic).
        assert_eq!(role_from_atspi(ATSPI_ROLE_UNKNOWN, ""), Role::Unknown);
    }

    #[test]
    fn switch_roles_cover_old_and_new_gtk_bridges() {
        assert_eq!(role_from_atspi(62, "toggle button"), Role::Switch);
        assert_eq!(role_from_atspi(130, "switch"), Role::Switch);
        assert_eq!(role_from_atspi(130, ""), Role::Switch);
        assert_eq!(role_from_atspi(0, "switch"), Role::Switch);
    }

    #[test]
    fn hidden_top_levels_are_not_listed_but_minimized_ones_are() {
        const ICONIFIED: u64 = 1 << 15;
        const SHOWING: u64 = 1 << 25;
        const VISIBLE: u64 = 1 << 30;
        // Qt's hidden dialog: none of the three.
        assert!(!is_listable_top_level(0));
        assert!(!is_listable_top_level(1 << 8)); // ENABLED alone
        assert!(is_listable_top_level(VISIBLE | SHOWING));
        // Unmapped (another workspace): VISIBLE without SHOWING.
        assert!(is_listable_top_level(VISIBLE));
        // SHOWING without VISIBLE is not a shown window.
        assert!(!is_listable_top_level(SHOWING));
        // Minimized: no SHOWING, but ICONIFIED keeps it listed.
        assert!(is_listable_top_level(ICONIFIED));
    }

    #[test]
    fn application_interface_is_found_in_introspection_only_when_declared() {
        let gtk = r#"<node><interface name="org.a11y.atspi.Accessible"></interface>
            <interface name="org.a11y.atspi.Application"><property name="ToolkitName" type="s" access="read"/></interface></node>"#;
        assert!(introspection_lists_interface(
            gtk,
            "org.a11y.atspi.Application"
        ));
        // A root path no object is registered at: children only.
        let bare = r#"<node><node name="org"/></node>"#;
        assert!(!introspection_lists_interface(
            bare,
            "org.a11y.atspi.Application"
        ));
        let other =
            r#"<node><interface name="org.a11y.atspi.ApplicationExtra"></interface></node>"#;
        assert!(!introspection_lists_interface(
            other,
            "org.a11y.atspi.Application"
        ));
    }

    #[test]
    fn application_toolkit_is_detected_from_toolkit_name_and_major_version() {
        use ApplicationToolkit::*;
        assert_eq!(classify_toolkit("CHROMIUM", ""), Chromium);
        assert_eq!(classify_toolkit("GTK", "4.14.5"), Gtk4);
        assert_eq!(classify_toolkit("gtk", "4.16.0"), Gtk4);
        assert_eq!(classify_toolkit("GTK", "3.24.41"), Gtk3);
        assert_eq!(classify_toolkit("GTK", " 3.24.49 "), Gtk3);
        assert_eq!(classify_toolkit("GTK", "40.1"), Other);
        assert_eq!(classify_toolkit("GTK", "30.1"), Other);
        assert_eq!(classify_toolkit("GTK", "2.24.33"), Other);
        assert_eq!(classify_toolkit("Qt", "4.8.7"), Other);
        assert_eq!(classify_toolkit("Qt", "3.3.8"), Other);
        assert_eq!(classify_toolkit("GTK", ""), Other);
    }

    #[test]
    fn test_role_mapping() {
        assert_eq!(map_atspi_role("push button"), Role::Button);
        assert_eq!(map_atspi_role("toggle button"), Role::Switch);
        assert_eq!(map_atspi_role("check box"), Role::CheckBox);
        assert_eq!(map_atspi_role("entry"), Role::TextField);
        assert_eq!(map_atspi_role("label"), Role::StaticText);
        assert_eq!(map_atspi_role("window"), Role::Window);
        assert_eq!(map_atspi_role("frame"), Role::Window);
        assert_eq!(map_atspi_role("dialog"), Role::Dialog);
        assert_eq!(map_atspi_role("combo box"), Role::ComboBox);
        assert_eq!(map_atspi_role("slider"), Role::Slider);
        assert_eq!(map_atspi_role("panel"), Role::Group);
        assert_eq!(map_atspi_role("unknown_thing"), Role::Unknown);
    }

    #[test]
    fn menu_with_native_activation_is_a_menu_item() {
        assert_eq!(
            refine_menu_role(Role::Menu, &["press".to_string()]),
            Role::MenuItem
        );
    }

    #[test]
    fn non_activatable_menu_stays_a_container() {
        assert_eq!(refine_menu_role(Role::Menu, &[]), Role::Menu);
        assert_eq!(
            refine_menu_role(Role::Menu, &["show_menu".to_string()]),
            Role::Menu
        );
    }

    #[test]
    fn activation_does_not_change_other_roles() {
        assert_eq!(
            refine_menu_role(Role::MenuBar, &["press".to_string()]),
            Role::MenuBar
        );
        assert_eq!(
            refine_menu_role(Role::MenuItem, &["press".to_string()]),
            Role::MenuItem
        );
    }

    #[test]
    fn a_switch_is_on_when_pressed_or_checked() {
        const CHECKED: u64 = 1 << 4;
        const PRESSED: u64 = 1 << 20;
        const INDETERMINATE: u64 = 1 << 32;
        // Both decoders: a queried element and an event target.
        let decoders: [fn(u64, Role) -> Option<Toggled>; 2] = [
            |bits, role| LinuxProvider::decode_states(bits, true, role, false).checked,
            |bits, role| crate::events::states_from_bits(bits, role, true, false).checked,
        ];
        for checked in decoders {
            assert_eq!(checked(0, Role::Switch), Some(Toggled::Off));
            assert_eq!(checked(PRESSED, Role::Switch), Some(Toggled::On));
            assert_eq!(checked(CHECKED, Role::Switch), Some(Toggled::On));
            assert_eq!(
                checked(PRESSED | INDETERMINATE, Role::Switch),
                Some(Toggled::Mixed)
            );
            // Held down is not toggled on.
            assert_eq!(checked(PRESSED, Role::CheckBox), Some(Toggled::Off));
            assert_eq!(checked(PRESSED, Role::Button), None);
        }
    }

    #[test]
    fn test_numeric_role_mapping() {
        // ToggleButton (62) must map to Switch, not Button.
        // GTK4's Gtk.Switch and Gtk.ToggleButton both report numeric role 62.
        assert_eq!(map_atspi_role_number(62), Role::Switch);
        // Sanity-check a few well-established numeric mappings.
        assert_eq!(map_atspi_role_number(43), Role::Button); // PushButton
        assert_eq!(map_atspi_role_number(7), Role::CheckBox);
        assert!(try_map_atspi_role_number(67).is_none()); // AT-SPI Unknown: defers to the name
    }

    #[test]
    fn grab_focus_notsupported_is_action_not_supported() {
        // The GTK4 adapter answers a button GrabFocus with the D-Bus
        // NotSupported error instead of a false reply (issue #98); the
        // classifier must surface it as ActionNotSupported so the suites'
        // xfail contract holds, and keep everything else a platform error
        // (tenet 1).
        let declined = grab_focus_error(
            "org.freedesktop.DBus.Error.NotSupported".into(),
            "focusing",
            "focus",
            Role::Button,
        );
        // The adapter declined to take focus: documented as not delivered
        // (focusing twice is harmless), and the Unknown side is the broken
        // call below.
        assert_eq!(declined.delivery(), xa11y_core::Delivery::NotDelivered);
        match declined {
            Error::ActionNotSupported { action, role, .. } => {
                assert_eq!(action, "focus");
                assert_eq!(role, Role::Button);
            }
            other => panic!("expected ActionNotSupported, got {other:?}"),
        }

        let broken = grab_focus_error(
            "org.freedesktop.DBus.Error.UnknownMethod".into(),
            "activating",
            "activate",
            Role::Window,
        );
        assert_eq!(broken.delivery(), xa11y_core::Delivery::Unknown);
        match broken {
            Error::Platform { code, .. } => assert_eq!(code, -1),
            other => panic!("expected Platform error, got {other:?}"),
        }
    }

    /// The full AtspiRole enum (atspi 2.52) as (number, GetRoleName-style
    /// name) pairs. The name form is the enum nick with dashes replaced by
    /// spaces, which is what providers hand back over D-Bus.
    const ATSPI_ROLE_ENUM: &[(u32, &str)] = &[
        (0, "invalid"),
        (1, "accelerator label"),
        (2, "alert"),
        (3, "animation"),
        (4, "arrow"),
        (5, "calendar"),
        (6, "canvas"),
        (7, "check box"),
        (8, "check menu item"),
        (9, "color chooser"),
        (10, "column header"),
        (11, "combo box"),
        (12, "date editor"),
        (13, "desktop icon"),
        (14, "desktop frame"),
        (15, "dial"),
        (16, "dialog"),
        (17, "directory pane"),
        (18, "drawing area"),
        (19, "file chooser"),
        (20, "filler"),
        (21, "focus traversable"),
        (22, "font chooser"),
        (23, "frame"),
        (24, "glass pane"),
        (25, "html container"),
        (26, "icon"),
        (27, "image"),
        (28, "internal frame"),
        (29, "label"),
        (30, "layered pane"),
        (31, "list"),
        (32, "list item"),
        (33, "menu"),
        (34, "menu bar"),
        (35, "menu item"),
        (36, "option pane"),
        (37, "page tab"),
        (38, "page tab list"),
        (39, "panel"),
        (40, "password text"),
        (41, "popup menu"),
        (42, "progress bar"),
        (43, "push button"),
        (44, "radio button"),
        (45, "radio menu item"),
        (46, "root pane"),
        (47, "row header"),
        (48, "scroll bar"),
        (49, "scroll pane"),
        (50, "separator"),
        (51, "slider"),
        (52, "spin button"),
        (53, "split pane"),
        (54, "status bar"),
        (55, "table"),
        (56, "table cell"),
        (57, "table column header"),
        (58, "table row header"),
        (59, "tearoff menu item"),
        (60, "terminal"),
        (61, "text"),
        (62, "toggle button"),
        (63, "tool bar"),
        (64, "tool tip"),
        (65, "tree"),
        (66, "tree table"),
        (67, "unknown"),
        (68, "viewport"),
        (69, "window"),
        (70, "extended"),
        (71, "header"),
        (72, "footer"),
        (73, "paragraph"),
        (74, "ruler"),
        (75, "application"),
        (76, "autocomplete"),
        (77, "editbar"),
        (78, "embedded"),
        (79, "entry"),
        (80, "chart"),
        (81, "caption"),
        (82, "document frame"),
        (83, "heading"),
        (84, "page"),
        (85, "section"),
        (86, "redundant object"),
        (87, "form"),
        (88, "link"),
        (89, "input method window"),
        (90, "table row"),
        (91, "tree item"),
        (92, "document spreadsheet"),
        (93, "document presentation"),
        (94, "document text"),
        (95, "document web"),
        (96, "document email"),
        (97, "comment"),
        (98, "list box"),
        (99, "grouping"),
        (100, "image map"),
        (101, "notification"),
        (102, "info bar"),
        (103, "level bar"),
        (104, "title bar"),
        (105, "block quote"),
        (106, "audio"),
        (107, "video"),
        (108, "definition"),
        (109, "article"),
        (110, "landmark"),
        (111, "log"),
        (112, "marquee"),
        (113, "math"),
        (114, "rating"),
        (115, "timer"),
        (116, "static"),
        (117, "math fraction"),
        (118, "math root"),
        (119, "subscript"),
        (120, "superscript"),
        (121, "description list"),
        (122, "description term"),
        (123, "description value"),
        (124, "footnote"),
        (125, "content deletion"),
        (126, "content insertion"),
        (127, "mark"),
        (128, "suggestion"),
        (129, "push button menu"),
    ];

    #[test]
    fn numeric_and_name_role_maps_agree() {
        // The provider resolves roles by number on some paths (resolve_role)
        // and by name on others (build_element_data). If the two maps drift,
        // the same element reports different roles depending on how it was
        // reached — this happened for StatusBar (54, name-only), ToolTip
        // (64, and 93 was mis-numbered as Tooltip), and Landmark (110).
        // Sweep the whole enum so any future addition lands in both maps.
        for &(num, name) in ATSPI_ROLE_ENUM {
            let by_num = map_atspi_role_number(num);
            let by_name = map_atspi_role(name);
            assert_eq!(
                by_num, by_name,
                "AT-SPI role {num} ({name:?}) diverges: numeric map gives \
                 {by_num:?}, name map gives {by_name:?}"
            );
        }
    }

    #[test]
    fn test_action_name_mapping() {
        assert_eq!(map_atspi_action_name("click"), Some("press".to_string()));
        assert_eq!(map_atspi_action_name("activate"), Some("press".to_string()));
        assert_eq!(map_atspi_action_name("press"), Some("press".to_string()));
        assert_eq!(map_atspi_action_name("invoke"), Some("press".to_string()));
        // Chromium uses `doDefault` for default activation on ~190 elements.
        assert_eq!(
            map_atspi_action_name("doDefault"),
            Some("press".to_string())
        );
        assert_eq!(
            map_atspi_action_name("do_default"),
            Some("press".to_string())
        );
        assert_eq!(map_atspi_action_name("toggle"), Some("toggle".to_string()));
        assert_eq!(map_atspi_action_name("check"), Some("toggle".to_string()));
        assert_eq!(map_atspi_action_name("uncheck"), Some("toggle".to_string()));
        assert_eq!(map_atspi_action_name("expand"), Some("expand".to_string()));
        assert_eq!(map_atspi_action_name("open"), Some("expand".to_string()));
        assert_eq!(
            map_atspi_action_name("collapse"),
            Some("collapse".to_string())
        );
        assert_eq!(map_atspi_action_name("close"), Some("collapse".to_string()));
        assert_eq!(map_atspi_action_name("select"), Some("select".to_string()));
        assert_eq!(map_atspi_action_name("menu"), Some("show_menu".to_string()));
        assert_eq!(
            map_atspi_action_name("showmenu"),
            Some("show_menu".to_string())
        );
        assert_eq!(
            map_atspi_action_name("popup"),
            Some("show_menu".to_string())
        );
        assert_eq!(
            map_atspi_action_name("show menu"),
            Some("show_menu".to_string())
        );
        // Chrome / Chromium expose the URL-bar context-menu action as
        // `showContextMenu`; the previous table missed both spellings.
        assert_eq!(
            map_atspi_action_name("showContextMenu"),
            Some("show_menu".to_string())
        );
        assert_eq!(
            map_atspi_action_name("show_context_menu"),
            Some("show_menu".to_string())
        );
        assert_eq!(
            map_atspi_action_name("increment"),
            Some("increment".to_string())
        );
        assert_eq!(
            map_atspi_action_name("decrement"),
            Some("decrement".to_string())
        );
        assert_eq!(map_atspi_action_name("foobar"), None);
    }

    /// All known AT-SPI2 aliases map to one of the well-known action names,
    /// and re-mapping the canonical name produces the same canonical name.
    #[test]
    fn test_action_name_aliases_roundtrip() {
        let atspi_names = [
            "click",
            "activate",
            "press",
            "invoke",
            "doDefault",
            "do_default",
            "toggle",
            "check",
            "uncheck",
            "expand",
            "open",
            "collapse",
            "close",
            "select",
            "menu",
            "showmenu",
            "showContextMenu",
            "show_context_menu",
            "popup",
            "show menu",
            "increment",
            "decrement",
        ];
        for name in atspi_names {
            let canonical = map_atspi_action_name(name).unwrap_or_else(|| {
                panic!("AT-SPI2 name {:?} should map to a canonical name", name)
            });
            // Re-mapping the canonical name must produce itself.
            let back = map_atspi_action_name(&canonical)
                .unwrap_or_else(|| panic!("canonical {:?} should map back to itself", canonical));
            assert_eq!(
                canonical, back,
                "AT-SPI2 {:?} -> {:?} -> {:?} (expected {:?})",
                name, canonical, back, canonical
            );
        }
    }

    /// Case-insensitive mapping works.
    #[test]
    fn test_action_name_case_insensitive() {
        assert_eq!(map_atspi_action_name("Click"), Some("press".to_string()));
        assert_eq!(map_atspi_action_name("TOGGLE"), Some("toggle".to_string()));
        assert_eq!(
            map_atspi_action_name("Increment"),
            Some("increment".to_string())
        );
    }

    /// The GTK press-fallback's actionable-role set must include the inner
    /// toggle-button pattern used by `GtkMenuButton` / `AdwMenuButton`, plus
    /// the other standard activatable roles we're willing to synthesise a
    /// click for.
    #[test]
    fn test_gtk_fallback_actionable_roles() {
        for role in [
            "push button",
            "toggle button",
            "check box",
            "radio button",
            "menu item",
            "link",
            "tab",
            "list item",
            "tree item",
        ] {
            assert!(
                is_actionable_atspi_role(role),
                "{role:?} should be actionable"
            );
        }
    }

    /// Never treat static / decorative accessibles as fallback candidates.
    /// Particularly important for `label`, whose synthesised text-editing
    /// actions (`clipboard.copy`, `selection.delete`) must never be invoked
    /// by a press heuristic.
    #[test]
    fn test_gtk_fallback_non_actionable_roles() {
        for role in [
            "label",
            "panel",
            "filler",
            "section",
            "group",
            "image",
            "separator",
            "static",
            "frame",
            "window",
        ] {
            assert!(
                !is_actionable_atspi_role(role),
                "{role:?} must not be treated as actionable"
            );
        }
    }

    /// The BFS stops at static/decorative roles. `label` in particular must
    /// never be descended into — its children are text spans with bogus
    /// actions.
    #[test]
    fn test_gtk_fallback_never_descend_roles() {
        for role in ["label", "separator", "image", "icon", "static", "caption"] {
            assert!(
                is_never_descend_atspi_role(role),
                "{role:?} must block BFS descent"
            );
        }
        // Containers — panel / filler / section / group / frame — stay
        // walkable so the BFS can reach a wrapped inner actionable.
        for role in ["panel", "filler", "section", "group", "frame"] {
            assert!(
                !is_never_descend_atspi_role(role),
                "container role {role:?} must remain descendable"
            );
        }
    }

    fn attrs(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// A panel frame is the `window-type:dock` attribute and nothing else —
    /// xfce4-panel's rows are unnamed frames, so no name test can stand in
    /// for it.
    #[test]
    fn test_dock_frame_detection() {
        assert!(is_dock_frame(
            ATSPI_ROLE_FRAME,
            &attrs(&[("toolkit", "GTK"), ("window-type", "dock")])
        ));
        // An ordinary application window: same role, different window type.
        assert!(!is_dock_frame(
            ATSPI_ROLE_FRAME,
            &attrs(&[("window-type", "normal")])
        ));
        // Most toolkits set no `window-type` at all.
        assert!(!is_dock_frame(
            ATSPI_ROLE_FRAME,
            &attrs(&[("toolkit", "GTK")])
        ));
        assert!(!is_dock_frame(ATSPI_ROLE_FRAME, &HashMap::new()));
    }

    /// The frame role number is the one `GetRoleName` would spell "frame" —
    /// the classification moved to `GetRole` because AccessKit's bridge
    /// implements only the numeric method.
    #[test]
    fn test_frame_role_number_is_the_atspi_frame_role() {
        let (number, name) = ATSPI_ROLE_ENUM
            .iter()
            .find(|(_, name)| *name == "frame")
            .copied()
            .expect("the AtspiRole table must carry `frame`");
        assert_eq!(number, ATSPI_ROLE_FRAME, "{name} moved");
    }

    /// `is_password_role` must agree with the AtspiRole table by number and
    /// by name, and must leave the mapped role at `TextField` so existing
    /// `text_field` selectors keep matching password entries (#522).
    #[test]
    fn test_password_text_is_flagged_by_name_or_number() {
        let (number, name) = ATSPI_ROLE_ENUM
            .iter()
            .find(|(_, name)| *name == "password text")
            .copied()
            .expect("the AtspiRole table must carry `password text`");
        assert_eq!(number, ATSPI_ROLE_PASSWORD_TEXT, "{name} moved");
        assert!(is_password_role("", number), "AccessKit: number only");
        assert!(is_password_role("password text", 0), "name only");
        assert!(is_password_role("Password Text", number));
        assert!(!is_password_role("entry", 61));
        assert!(!is_password_role("", 0), "an unread role is not a password");
        assert!(may_be_password_role("", 0), "but it could be one");
        assert!(may_be_password_role("", number));
        assert!(may_be_password_role("password text", 0));
        assert!(!may_be_password_role("", 61), "the number settles it");
        assert!(!may_be_password_role("entry", 0), "the name settles it");
        assert_eq!(map_atspi_role_number(number), Role::TextField);
        assert_eq!(map_atspi_role(name), Role::TextField);
    }

    /// The dock attribute only makes a surface on a top-level frame. `panel`
    /// (39) is the AT-SPI role for an ordinary grouping container (it maps to
    /// `Role::Group`), and `window` (69) / `dialog` (16) are not what panels
    /// register as — `Window` in particular shares `Role::Window` with
    /// `Frame`, so only the raw number tells them apart.
    #[test]
    fn test_dock_frame_requires_frame_role() {
        let dock = attrs(&[("window-type", "dock")]);
        for (number, name) in ATSPI_ROLE_ENUM
            .iter()
            .filter(|(number, _)| *number != ATSPI_ROLE_FRAME)
        {
            assert!(
                !is_dock_frame(*number, &dock),
                "role {number} ({name:?}) must not be reported as a shell surface"
            );
        }
    }

    /// Build the `zbus::Error` a D-Bus error reply of `name` arrives as, the
    /// way `Proxy::call_method` hands it back.
    fn method_error(name: &str) -> zbus::Error {
        let call = zbus::Message::method_call("/org/a11y/atspi/accessible/7", "GetAttributes")
            .expect("method-call builder")
            .serial(std::num::NonZeroU32::new(1).expect("nonzero"))
            .build(&())
            .expect("build method call");
        let reply = zbus::Message::error(&call.header(), name)
            .expect("error builder")
            .serial(std::num::NonZeroU32::new(2).expect("nonzero"))
            .build(&"boom")
            .expect("build error reply");
        zbus::Error::from(reply)
    }

    #[test]
    fn children_errors_classify_destroyed_objects_and_departed_peers_as_stale() {
        let aref = AccessibleRef {
            bus_name: ":1.42".into(),
            path: "/org/a11y/atspi/accessible/7".into(),
        };
        for (name, stale_reason) in [
            (
                "org.freedesktop.DBus.Error.UnknownObject",
                xa11y_core::StaleReason::Removed,
            ),
            (
                "org.freedesktop.DBus.Error.ServiceUnknown",
                xa11y_core::StaleReason::ProcessExited,
            ),
            (
                "org.freedesktop.DBus.Error.NameHasNoOwner",
                xa11y_core::StaleReason::ProcessExited,
            ),
        ] {
            assert!(
                matches!(children_call_error(method_error(name), &aref),
                Error::ElementStale { element: selector, reason, .. }
                    if reason == stale_reason
                        && selector.contains(&aref.bus_name)
                        && selector.contains(&aref.path)),
                "{name}"
            );
        }
        for name in [
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Timeout",
            "org.freedesktop.DBus.Error.AccessDenied",
        ] {
            assert!(
                matches!(children_call_error(method_error(name), &aref),
                Error::Platform { message, .. } if message.contains(name)),
                "{name}"
            );
        }
        // Text resembling an error name is never enough to prune a subtree.
        assert!(matches!(
            children_call_error(
                zbus::Error::Failure("org.freedesktop.DBus.Error.UnknownObject".into()),
                &aref
            ),
            Error::Platform { .. }
        ));
    }

    /// AT-SPI peer for the #492 window filter: a role, a state set, and a
    /// `GetState` that can fail the way a destroyed or hung object does.
    struct StatePeer {
        name: &'static str,
        role: &'static str,
        children: Vec<&'static str>,
        state: u64,
        state_error: Option<&'static str>,
        /// Answer `GetChildren` with `UnknownMethod`.
        children_unknown: bool,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl StatePeer {
        fn get_children(
            &self,
        ) -> zbus::fdo::Result<Vec<(String, zbus::zvariant::OwnedObjectPath)>> {
            if self.children_unknown {
                return Err(zbus::fdo::Error::UnknownMethod("no GetChildren".into()));
            }
            Ok(self
                .children
                .iter()
                .map(|path| {
                    (
                        "org.test.States".into(),
                        zbus::zvariant::OwnedObjectPath::try_from(*path).expect("test path"),
                    )
                })
                .collect())
        }

        fn get_role_name(&self) -> &str {
            self.role
        }

        fn get_role(&self) -> u32 {
            match self.role {
                "application" => 75,
                "frame" => 23,
                "dialog" => 16,
                "push button" => 43,
                other => panic!("no role number for fixture role {other:?}"),
            }
        }

        fn get_state(&self) -> zbus::fdo::Result<Vec<u32>> {
            match self.state_error {
                None => Ok(vec![self.state as u32, (self.state >> 32) as u32]),
                Some("UnknownObject") => Err(zbus::fdo::Error::UnknownObject("destroyed".into())),
                Some("ServiceUnknown") => {
                    Err(zbus::fdo::Error::ServiceUnknown("left the bus".into()))
                }
                Some("NoReply") => Err(zbus::fdo::Error::NoReply("unresponsive".into())),
                Some("UnknownMethod") => Err(zbus::fdo::Error::UnknownMethod(
                    "Object does not exist at path".into(),
                )),
                Some(other) => panic!("unsupported test error {other:?}"),
            }
        }

        #[zbus(property)]
        fn name(&self) -> &str {
            self.name
        }
    }

    /// Serve `peers` (path, peer) under an application at `/root` and return
    /// a provider connected to them plus the application snapshot.
    fn state_peer_app(
        peers: Vec<(&'static str, StatePeer)>,
    ) -> (Connection, LinuxProvider, ElementData) {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            let root = StatePeer {
                name: "App",
                role: "application",
                children: peers.iter().map(|(path, _)| *path).collect(),
                state: 0,
                state_error: None,
                children_unknown: false,
            };
            let mut builder =
                zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                    .server(zbus::Guid::generate())
                    .expect("server GUID")
                    .p2p()
                    .serve_at("/root", root)
                    .expect("root interface");
            for (path, peer) in peers {
                builder = builder.serve_at(path, peer).expect("peer interface");
            }
            builder.build().expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let root = provider.build_element_data(
            &AccessibleRef {
                bus_name: "org.test.States".into(),
                path: "/root".into(),
            },
            None,
        );
        (server, provider, root)
    }

    fn state_peer(name: &'static str, role: &'static str, state: u64) -> StatePeer {
        StatePeer {
            name,
            role,
            children: vec![],
            state,
            state_error: None,
            children_unknown: false,
        }
    }

    /// The button being pressed is alive. Only a widget inside it went away,
    /// so the error must not call the button stale.
    #[test]
    fn a_widget_destroyed_inside_a_pressed_button_does_not_make_it_stale() {
        let mut inner = state_peer("Inner", "dialog", 1 << 30);
        inner.children_unknown = true;
        inner.state_error = Some("UnknownMethod");
        let (_server, provider, _app) = state_peer_app(vec![("/inner", inner)]);
        let outer = AccessibleRef {
            bus_name: "org.test.States".into(),
            path: "/root".into(),
        };
        let err = provider
            .find_gtk_press_fallback(&outer, "")
            .expect_err("the walk could not finish");
        assert!(
            matches!(&err, Error::Platform { message, .. }
                if message.contains("/root") && message.contains("/inner")),
            "{err:?}"
        );
    }

    /// GTK 4 answers every call on a destroyed widget with `UnknownMethod`. A
    /// walk drops it, but an app that serves no `GetChildren` is an error:
    /// reading it as childless would hide its subtree.
    #[test]
    fn a_child_destroyed_mid_walk_is_dropped_and_a_missing_call_is_not() {
        let mut destroyed = state_peer("Destroyed", "push button", 1 << 30);
        destroyed.children_unknown = true;
        destroyed.state_error = Some("UnknownMethod");
        let mut partial = state_peer("Partial", "push button", 1 << 30);
        partial.children_unknown = true;
        // The app quit between the two calls. That is not a removed child.
        let mut exited = state_peer("Exited", "push button", 1 << 30);
        exited.children_unknown = true;
        exited.state_error = Some("ServiceUnknown");
        let (_server, provider, _app) = state_peer_app(vec![
            ("/destroyed", destroyed),
            ("/partial", partial),
            ("/exited", exited),
        ]);
        let at = |path: &str| AccessibleRef {
            bus_name: "org.test.States".into(),
            path: path.into(),
        };
        assert!(provider
            .live_atspi_children(&at("/destroyed"))
            .expect("a destroyed child is absence")
            .is_none());
        let err = provider
            .live_atspi_children(&at("/exited"))
            .expect_err("an app that quit is not an absent child");
        assert!(
            matches!(
                &err,
                Error::ElementStale {
                    reason: xa11y_core::StaleReason::ProcessExited,
                    ..
                }
            ),
            "{err:?}"
        );
        let err = provider
            .live_atspi_children(&at("/partial"))
            .expect_err("a live object without the call");
        assert!(
            matches!(&err, Error::Platform { message, .. } if message.contains("UnknownMethod")),
            "{err:?}"
        );
    }

    /// Issue #492: Qt's hidden dialog (neither VISIBLE nor ICONIFIED) is not
    /// a window; a minimized or unmapped one is; a window destroyed since the
    /// children read is gone, whether the peer says `UnknownObject` (zbus) or
    /// `UnknownMethod` (GDBus); a non-window child is never filtered.
    #[test]
    fn app_windows_drops_hidden_top_levels_and_keeps_minimized_ones() {
        const ICONIFIED: u64 = 1 << 15;
        const SHOWING: u64 = 1 << 25;
        const VISIBLE: u64 = 1 << 30;
        let mut gone = state_peer("Gone", "frame", VISIBLE | SHOWING);
        gone.state_error = Some("UnknownObject");
        // GDBus (GTK 4) answers a destroyed object with UnknownMethod.
        let mut gdbus_gone = state_peer("GdbusGone", "frame", VISIBLE | SHOWING);
        gdbus_gone.state_error = Some("UnknownMethod");
        let (_server, provider, app) = state_peer_app(vec![
            ("/main", state_peer("Main", "frame", VISIBLE | SHOWING)),
            ("/hidden", state_peer("Sample Dialog", "dialog", 1 << 8)),
            ("/minimized", state_peer("Minimized", "frame", ICONIFIED)),
            ("/unmapped", state_peer("Unmapped", "dialog", VISIBLE)),
            ("/gdbus_gone", gdbus_gone),
            ("/gone", gone),
            ("/button", state_peer("Stray", "push button", 0)),
        ]);
        let windows = provider.app_windows(&app).expect("app windows");
        let names: Vec<_> = windows
            .iter()
            .map(|w| w.name.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(names, vec!["Main", "Minimized", "Unmapped", "Stray"]);
    }

    /// A state read that fails for any reason but a destroyed object fails
    /// the listing: the window is neither listed nor hidden on a guess.
    #[test]
    fn app_windows_surfaces_a_failed_state_read() {
        let mut hung = state_peer("Hung", "frame", 0);
        hung.state_error = Some("NoReply");
        let (_server, provider, app) = state_peer_app(vec![("/hung", hung)]);
        let err = provider.app_windows(&app).expect_err("NoReply must fail");
        assert!(
            matches!(&err, Error::Platform { message, .. }
                if message.contains("GetState") && message.contains("/hung")),
            "{err:?}"
        );
    }

    /// Accessible half of the #491 fixture: a parent link and a child list
    /// that can disagree, the way a destroyed GTK 3 widget's do.
    struct AttachPeer {
        parent: &'static str,
        children: Vec<&'static str>,
        /// What `GetIndexInParent` answers: -1 for GTK 3's detached zombie.
        index: i32,
        /// Answered once before `index`: a sibling moved after the read.
        outdated_index: Option<i32>,
        /// Answered once before `parent`: the object moved after the read.
        outdated_parent: Mutex<Option<&'static str>>,
        state: u64,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl AttachPeer {
        fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
            panic!("ensure_attached must not enumerate the siblings");
        }

        fn get_index_in_parent(&mut self) -> i32 {
            self.outdated_index.take().unwrap_or(self.index)
        }

        fn get_child_at_index(
            &self,
            index: i32,
        ) -> zbus::fdo::Result<(String, zbus::zvariant::OwnedObjectPath)> {
            let path = usize::try_from(index)
                .ok()
                .and_then(|i| self.children.get(i))
                .ok_or_else(|| zbus::fdo::Error::InvalidArgs("no such child".into()))?;
            Ok((
                "org.test.Attach".into(),
                zbus::zvariant::OwnedObjectPath::try_from(*path).expect("test path"),
            ))
        }

        fn get_state(&self) -> Vec<u32> {
            vec![self.state as u32, (self.state >> 32) as u32]
        }

        #[zbus(property)]
        fn parent(&self) -> (String, zbus::zvariant::OwnedObjectPath) {
            (
                "org.test.Attach".into(),
                zbus::zvariant::OwnedObjectPath::try_from(
                    self.outdated_parent
                        .lock()
                        .expect("test lock")
                        .take()
                        .unwrap_or(self.parent),
                )
                .expect("test path"),
            )
        }
    }

    /// Action half: `DoAction` always claims success (GTK 3's zombie reply)
    /// and counts the calls, so a test can tell whether it was reached.
    struct CountingAction(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl CountingAction {
        fn do_action(&self, _index: i32) -> bool {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }
    }

    /// Issue #491: a destroyed GTK 3 widget still answers `DoAction` with
    /// `true`, but its parent no longer lists it. The action must fail as
    /// stale without reaching `DoAction`; an attached sibling still acts.
    #[test]
    fn an_action_on_a_detached_object_is_stale_not_a_false_success() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_calls = calls.clone();
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            const DEFUNCT: u64 = 1 << 6;
            const MANAGES_DESCENDANTS: u64 = 1 << 31;
            const VISIBLE: u64 = 1 << 30;
            let peer = |parent, children, index, state| AttachPeer {
                parent,
                children,
                index,
                outdated_index: None,
                outdated_parent: Mutex::new(None),
                state,
            };
            let action = |calls: &std::sync::Arc<_>| CountingAction(std::sync::Arc::clone(calls));
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .serve_at(
                    "/panel",
                    peer("/org/a11y/atspi/null", vec!["/live", "/shifted"], 0, 0),
                )
                .expect("panel")
                .serve_at("/live", peer("/panel", vec![], 0, 0))
                .expect("live")
                .serve_at("/live", action(&server_calls))
                .expect("live action")
                // A sibling was inserted above it after its index was read.
                .serve_at(
                    "/shifted",
                    AttachPeer {
                        outdated_index: Some(0),
                        ..peer("/panel", vec![], 1, 0)
                    },
                )
                .expect("shifted")
                // A sibling above it was removed after its index was read,
                // so the old index is past the end.
                .serve_at(
                    "/new_parent",
                    peer("/org/a11y/atspi/null", vec!["/last"], 0, 0),
                )
                .expect("new parent")
                .serve_at(
                    "/last",
                    AttachPeer {
                        outdated_index: Some(1),
                        ..peer("/new_parent", vec![], 0, 0)
                    },
                )
                .expect("last")
                // Moved to another parent after its parent was read.
                .serve_at("/other", peer("/org/a11y/atspi/null", vec!["/moved"], 0, 0))
                .expect("other")
                .serve_at(
                    "/moved",
                    AttachPeer {
                        outdated_parent: Mutex::new(Some("/panel")),
                        ..peer("/other", vec![], 0, 0)
                    },
                )
                .expect("moved")
                // Every index it reports is past the end.
                .serve_at("/astray", peer("/panel", vec![], 9, 0))
                .expect("astray")
                // Still answers, still names its parent, index -1, and
                // reports the empty state set of a destroyed widget.
                .serve_at("/zombie", peer("/panel", vec![], -1, 0))
                .expect("zombie")
                .serve_at("/zombie", action(&server_calls))
                .expect("zombie action")
                // Index -1 with a live state set, as Qt reports for a popup
                // menu item: nothing to cross-check, and not stale.
                .serve_at("/qt_popup_item", peer("/panel", vec![], -1, VISIBLE))
                .expect("qt popup item")
                .serve_at("/qt_popup_item", action(&server_calls))
                .expect("qt popup item action")
                // Index -1 and DEFUNCT: removed.
                .serve_at("/defunct", peer("/panel", vec![], -1, VISIBLE | DEFUNCT))
                .expect("defunct")
                .serve_at("/defunct", action(&server_calls))
                .expect("defunct action")
                // GTK 3's real zombie (#586): the parent link is already the
                // null reference, the index -1, the state set empty.
                .serve_at("/gtk3_zombie", peer("/org/a11y/atspi/null", vec![], -1, 0))
                .expect("gtk3 zombie")
                .serve_at("/gtk3_zombie", action(&server_calls))
                .expect("gtk3 zombie action")
                // A live top-level object whose adapter answers the null
                // reference for its Parent: its own state set says it lives.
                .serve_at(
                    "/null_parent_frame",
                    peer("/org/a11y/atspi/null", vec![], -1, VISIBLE),
                )
                .expect("null-parent frame")
                .serve_at("/null_parent_frame", action(&server_calls))
                .expect("null-parent frame action")
                // A null parent and DEFUNCT: removed.
                .serve_at(
                    "/null_parent_defunct",
                    peer("/org/a11y/atspi/null", vec![], -1, VISIBLE | DEFUNCT),
                )
                .expect("null-parent defunct")
                .serve_at("/null_parent_defunct", action(&server_calls))
                .expect("null-parent defunct action")
                // The application object, whose Parent Qt answers with the
                // null reference: it passes without a parent or state read
                // (this one reports neither a parent nor any state).
                .serve_at(
                    "/org/a11y/atspi/accessible/root",
                    peer("/org/a11y/atspi/null", vec![], -1, 0),
                )
                .expect("app root")
                .serve_at("/org/a11y/atspi/accessible/root", action(&server_calls))
                .expect("app root action")
                // A top-level window: its parent is the application root.
                .serve_at(
                    "/window",
                    peer("/org/a11y/atspi/accessible/root", vec![], -1, 0),
                )
                .expect("window")
                .serve_at("/window", action(&server_calls))
                .expect("window action")
                // Claims an index whose slot now holds a different object.
                .serve_at("/usurped", peer("/panel", vec![], 0, 0))
                .expect("usurped")
                .serve_at("/usurped", action(&server_calls))
                .expect("usurped action")
                // A table that manages descendants: only DEFUNCT counts.
                .serve_at(
                    "/table",
                    peer("/org/a11y/atspi/null", vec![], 0, MANAGES_DESCENDANTS),
                )
                .expect("table")
                .serve_at("/cell", peer("/table", vec![], 7, 0))
                .expect("cell")
                .serve_at("/cell", action(&server_calls))
                .expect("cell action")
                .serve_at("/dead_cell", peer("/table", vec![], 8, DEFUNCT))
                .expect("dead cell")
                .serve_at("/dead_cell", action(&server_calls))
                .expect("dead cell action")
                .build()
                .expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let _server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let at = |path: &str| AccessibleRef {
            bus_name: "org.test.Attach".into(),
            path: path.into(),
        };

        provider
            .do_atspi_action_by_index(&at("/live"), 0)
            .expect("an attached object acts");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        for path in ["/shifted", "/last", "/moved"] {
            provider
                .ensure_attached(&at(path))
                .unwrap_or_else(|e| panic!("{path} moved during the check: {e}"));
        }
        let err = provider
            .ensure_attached(&at("/astray"))
            .expect_err("no slot is ever found");
        assert!(
            matches!(&err, Error::Platform { message, .. } if message.contains("no such child")),
            "the parent's own answer is reported: {err:?}"
        );

        let err = provider
            .do_atspi_action_by_index(&at("/zombie"), 0)
            .expect_err("a detached object is stale");
        assert!(
            matches!(&err, Error::ElementStale { element: selector, .. } if selector == "org.test.Attach/zombie"),
            "{err:?}"
        );
        for path in [
            "/gtk3_zombie",
            "/null_parent_defunct",
            "/usurped",
            "/dead_cell",
            "/defunct",
            "/gone",
        ] {
            assert!(
                matches!(
                    provider.do_atspi_action_by_index(&at(path), 0),
                    Err(Error::ElementStale { .. })
                ),
                "{path}"
            );
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "DoAction must not be reached on a detached object"
        );
        // A live cell of a MANAGES_DESCENDANTS table acts without a
        // membership walk.
        provider
            .do_atspi_action_by_index(&at("/cell"), 0)
            .expect("a live managed cell acts");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        // A top-level object has nothing to be detached from.
        provider
            .do_atspi_action_by_index(&at("/window"), 0)
            .expect("a top-level window acts");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        // A live object reporting index -1 (Qt popups) is not stale.
        provider
            .do_atspi_action_by_index(&at("/qt_popup_item"), 0)
            .expect("a live object with index -1 acts");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        // A null parent is not removal on its own: a live state set acts.
        provider
            .do_atspi_action_by_index(&at("/null_parent_frame"), 0)
            .expect("a live object with a null parent acts");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 5);
        // The application object is never detached.
        provider
            .do_atspi_action_by_index(&at("/org/a11y/atspi/accessible/root"), 0)
            .expect("the application object acts");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 6);
    }

    /// Accessible half of the `scroll_into_view` fixture: answers `GetState`,
    /// which is how the provider tells a live object from a destroyed one.
    struct ScrollAccessible {
        /// `GetState` fails, so the absent-ScrollTo probe cannot decide.
        state_fails: bool,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl ScrollAccessible {
        fn get_state(&self) -> zbus::fdo::Result<Vec<u32>> {
            if self.state_fails {
                return Err(zbus::fdo::Error::Failed("state unreadable".into()));
            }
            Ok(vec![0, 0])
        }

        /// A window's parent: the application root, so the attachment check
        /// `scroll_into_view` runs first (#586) passes without a sibling walk.
        #[zbus(property)]
        fn parent(&self) -> (String, zbus::zvariant::OwnedObjectPath) {
            (
                "org.test.Scroll".into(),
                zbus::zvariant::OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root")
                    .expect("test path"),
            )
        }
    }

    /// Component half: `ScrollTo` answers as `reply` says.
    struct ScrollComponent {
        reply: &'static str,
    }

    #[zbus::interface(name = "org.a11y.atspi.Component")]
    impl ScrollComponent {
        fn scroll_to(&self, _kind: u32) -> zbus::fdo::Result<bool> {
            match self.reply {
                "true" => Ok(true),
                "false" => Ok(false),
                "NotSupported" => Err(zbus::fdo::Error::NotSupported("no scroller".into())),
                "Failed" => Err(zbus::fdo::Error::Failed("layout busy".into())),
                _ => panic!("unsupported test reply"),
            }
        }
    }

    /// Issue #590: an auto-wait scrolls a scrolled-out target only if
    /// `scroll_into_view` tells "scrolled" apart from "cannot scroll this"
    /// and from "this is gone". Qt implements no `ScrollTo` and answers it
    /// with UnknownObject for an object it is still serving.
    #[test]
    fn scroll_into_view_says_whether_it_scrolled() {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            let mut builder =
                zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                    .server(zbus::Guid::generate())
                    .expect("server GUID")
                    .p2p();
            for (path, reply) in [
                ("/scrolls", Some("true")),
                ("/declines", Some("false")),
                ("/refuses", Some("NotSupported")),
                ("/broken", Some("Failed")),
                // Qt: the object answers GetState but has no Component.ScrollTo.
                ("/qt", None),
                // No ScrollTo, and the GetState probe fails too.
                ("/unprobed", None),
            ] {
                let state_fails = path == "/unprobed";
                builder = builder
                    .serve_at(path, ScrollAccessible { state_fails })
                    .expect("accessible");
                if let Some(reply) = reply {
                    builder = builder
                        .serve_at(path, ScrollComponent { reply })
                        .expect("component");
                }
            }
            builder.build().expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let _server = server.join().expect("server thread");
        let paths = [
            "/scrolls",
            "/declines",
            "/refuses",
            "/broken",
            "/qt",
            "/unprobed",
            "/gone",
        ];
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(
                paths
                    .iter()
                    .enumerate()
                    .map(|(i, path)| {
                        (
                            i as u64,
                            AccessibleRef {
                                bus_name: "org.test.Scroll".into(),
                                path: (*path).into(),
                            },
                        )
                    })
                    .collect(),
            )),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let scroll = |path: &str| {
            let mut data = ElementData::for_role(Role::ListItem);
            data.handle = paths.iter().position(|p| *p == path).expect("known path") as u64;
            provider.scroll_into_view(&data)
        };

        scroll("/scrolls").expect("a true reply scrolled");
        for path in ["/declines", "/refuses", "/qt"] {
            let result = scroll(path);
            assert!(
                matches!(&result, Err(Error::ActionNotSupported { action, .. }) if action == "scroll_into_view"),
                "{path}: {result:?}"
            );
        }
        let result = scroll("/gone");
        assert!(
            matches!(&result, Err(Error::ElementStale { element: selector, .. }) if selector == "org.test.Scroll/gone"),
            "{result:?}"
        );
        let result = scroll("/broken");
        assert!(
            matches!(&result, Err(Error::Platform { message, .. }) if message.contains("layout busy")),
            "{result:?}"
        );
        // A failed probe names both replies: what ScrollTo said, and why the
        // probe could not tell what that meant.
        let result = scroll("/unprobed");
        assert!(
            matches!(&result, Err(Error::Platform { message, .. })
                if message.contains("Component.ScrollTo answered")
                    && message.contains("state unreadable")),
            "{result:?}"
        );
    }

    /// Minimal AT-SPI peer: the first child disappears when its children are
    /// read, while a later sibling stays live. Exercises the real D-Bus reply
    /// path deterministically instead of relying on a scheduling race in Qt.
    struct LiveTreePeer {
        name: &'static str,
        role: &'static str,
        children: Vec<&'static str>,
        children_error: Option<&'static str>,
        /// Overrides the role number derived from `role`, for a toolkit
        /// whose name and number disagree (GTK 4).
        role_number: Option<u32>,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl LiveTreePeer {
        fn get_children(
            &self,
        ) -> zbus::fdo::Result<Vec<(String, zbus::zvariant::OwnedObjectPath)>> {
            if let Some(error) = self.children_error {
                return Err(match error {
                    "UnknownObject" => zbus::fdo::Error::UnknownObject("destroyed".into()),
                    "NoReply" => zbus::fdo::Error::NoReply("unresponsive".into()),
                    _ => panic!("unsupported test error"),
                });
            }
            Ok(self
                .children
                .iter()
                .map(|path| {
                    (
                        "org.test.LiveTree".into(),
                        zbus::zvariant::OwnedObjectPath::try_from(*path).expect("test path"),
                    )
                })
                .collect())
        }

        fn get_role_name(&self) -> &str {
            self.role
        }

        /// The number for each role name these fixtures use: the provider
        /// keys on the number and reads the name only as a fallback.
        fn get_role(&self) -> u32 {
            if let Some(number) = self.role_number {
                return number;
            }
            match self.role {
                "application" => ATSPI_ROLE_APPLICATION,
                "panel" => 39,
                "frame" => 23,
                "push button" => 43,
                other => panic!("no role number for fixture role {other:?}"),
            }
        }

        /// Visible and showing: `App::windows` lists a top-level window only
        /// when it is `VISIBLE` or `ICONIFIED` (#492).
        fn get_state(&self) -> Vec<u32> {
            const SHOWING: u64 = 1 << 25;
            const VISIBLE: u64 = 1 << 30;
            let bits = SHOWING | VISIBLE;
            vec![bits as u32, (bits >> 32) as u32]
        }

        #[zbus(property)]
        fn name(&self) -> &str {
            self.name
        }
    }

    fn live_tree_peer(
        error: Option<&'static str>,
        vanished_role: &'static str,
    ) -> (Connection, std::sync::Arc<LinuxProvider>, ElementData) {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .serve_at(
                    "/root",
                    LiveTreePeer {
                        name: "App",
                        role: "application",
                        children: vec!["/vanished", "/survivor"],
                        children_error: None,
                        role_number: None,
                    },
                )
                .expect("root interface")
                .serve_at(
                    "/vanished",
                    LiveTreePeer {
                        name: "Vanished",
                        role: vanished_role,
                        children: vec![],
                        children_error: error,
                        role_number: None,
                    },
                )
                .expect("vanished interface")
                .serve_at(
                    "/survivor",
                    LiveTreePeer {
                        name: "Survivor",
                        role: "push button",
                        children: vec![],
                        children_error: None,
                        role_number: None,
                    },
                )
                .expect("survivor interface")
                .build()
                .expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let server = server.join().expect("server thread");
        let provider = std::sync::Arc::new(LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        });
        let root_ref = AccessibleRef {
            bus_name: "org.test.LiveTree".into(),
            path: "/root".into(),
        };
        let root = provider.build_element_data(&root_ref, None);
        (server, provider, root)
    }

    #[test]
    fn bounded_search_surfaces_an_empty_chromium_window_before_a_later_hit() {
        let (_server, provider, root) = live_tree_peer(None, "frame");
        provider
            .gtk4
            .toolkits
            .lock()
            .expect("toolkits")
            .insert("org.test.LiveTree".into(), ApplicationToolkit::Chromium);
        let app = xa11y_core::App::from_data(provider, root);
        for selector in ["button, slider", "button[name='Survivor']"] {
            assert!(
                matches!(
                    app.locator(selector).exists(),
                    Err(Error::AccessibilityNotEnabled { .. })
                ),
                "{selector}"
            );
        }
    }

    #[test]
    fn dump_tree_and_locators_survive_a_vanished_subtree() {
        let (_server, provider, root) = live_tree_peer(Some("UnknownObject"), "panel");
        let app = xa11y_core::App::from_data(provider.clone(), root);
        let tree = app.tree(None).expect("tree prunes vanished descendants");
        assert!(tree
            .children
            .iter()
            .any(|child| child.name.as_deref() == Some("Survivor")));
        let dump = app.dump(None).expect("dump survives UnknownObject");
        assert!(dump.contains("Survivor"));
        assert_eq!(
            app.locator("button")
                .elements()
                .expect("locator survives")
                .len(),
            1
        );
        let vanished = app
            .children()
            .expect("children")
            .into_iter()
            .find(|child| child.name.as_deref() == Some("Vanished"))
            .expect("vanished snapshot");
        // Held directly, the destroyed node says it is gone rather than
        // reading as childless.
        assert!(matches!(
            vanished.children(),
            Err(Error::ElementStale {
                reason: xa11y_core::StaleReason::Removed,
                ..
            })
        ));
        assert!(matches!(
            provider.get_atspi_children(&AccessibleRef {
                bus_name: "org.test.LiveTree".into(),
                path: "/vanished".into(),
            }),
            Err(Error::ElementStale { .. })
        ));
    }

    #[test]
    fn nested_application_disappearance_does_not_drop_live_siblings() {
        let (_server, provider, root) = live_tree_peer(Some("UnknownObject"), "application");
        let app = xa11y_core::App::from_data(provider, root);
        let dump = app.dump(None).expect("nested application pruned");
        assert!(dump.contains("Survivor"));
        assert!(!dump.contains("Vanished"));
    }

    /// GTK 4 names its top-level window `application` while numbering it a
    /// frame (23). The application flattening keys on the number, so the
    /// window survives as a window instead of being dissolved into its
    /// children (issue #485); a real nested application (number 75) is still
    /// flattened.
    #[test]
    fn a_window_named_application_survives_window_flattening() {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let peer = |name, role, children, role_number| LiveTreePeer {
            name,
            role,
            children,
            children_error: None,
            role_number,
        };
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .serve_at(
                    "/root",
                    peer("App", "application", vec!["/frame", "/nested"], None),
                )
                .expect("root interface")
                .serve_at(
                    "/frame",
                    peer(
                        "Main Window",
                        "application",
                        vec!["/inner"],
                        Some(ATSPI_ROLE_FRAME),
                    ),
                )
                .expect("frame interface")
                .serve_at("/inner", peer("Inner", "push button", vec![], None))
                .expect("inner interface")
                .serve_at(
                    "/nested",
                    peer("Nested", "application", vec!["/hoisted"], None),
                )
                .expect("nested interface")
                .serve_at("/hoisted", peer("Hoisted", "push button", vec![], None))
                .expect("hoisted interface")
                .build()
                .expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let _server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let root = provider.build_element_data(
            &AccessibleRef {
                bus_name: "org.test.LiveTree".into(),
                path: "/root".into(),
            },
            None,
        );
        let windows = provider.app_windows(&root).expect("app windows");
        let names: Vec<_> = windows
            .iter()
            .map(|w| (w.name.as_deref().unwrap_or(""), w.role))
            .collect();
        assert_eq!(
            names,
            vec![("Main Window", Role::Window), ("Hoisted", Role::Button)],
            "the frame named `application` stays a window; the real nested \
             application is flattened into its children"
        );
    }

    #[test]
    fn dump_and_tree_preserve_real_children_failures() {
        let (_server, provider, root) = live_tree_peer(Some("NoReply"), "panel");
        let app = xa11y_core::App::from_data(provider, root);
        for result in [app.tree(None).map(|_| ()), app.dump(None).map(|_| ())] {
            assert!(matches!(result, Err(Error::Platform { message, .. })
                if message.contains("NoReply")));
        }
    }

    /// An object that does not implement the method it was asked for is
    /// absence, not failure: AccessKit's AT-SPI bridge (egui and friends)
    /// answers `GetRole` but has no `GetRoleName`, and reading that reply as a
    /// platform error failed the whole shell listing for every desktop running
    /// one such app.
    #[test]
    fn an_unimplemented_member_reads_as_absence() {
        for name in ABSENT_MEMBER_ERRORS {
            assert!(
                is_absent_member(&method_error(name)),
                "{name} must read as absence"
            );
        }
    }

    /// Everything else stays a failure — including the D-Bus errors that look
    /// superficially similar but mean the far end is broken or gone.
    /// An application that quits between `list_apps()` and the shell scan's
    /// reads answers `ServiceUnknown`. That is the process being gone, not a
    /// failure worth aborting a whole-desktop listing for — and it used to
    /// abort it, making `ShellSurface::list()` nondeterministic on a busy
    /// desktop. A hung application is a different outcome and still fails.
    #[test]
    fn a_departed_peer_is_absence_not_failure() {
        for name in [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
        ] {
            assert!(
                is_peer_gone(&method_error(name)),
                "{name} means the peer left"
            );
            // The two axes stay separate: a departed peer is not a statement
            // about which members an object implements.
            assert!(!is_absent_member(&method_error(name)), "{name}");
        }
    }

    #[test]
    fn a_hung_or_broken_peer_is_still_a_failure() {
        for name in [
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Timeout",
            "org.freedesktop.DBus.Error.Disconnected",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.UnknownMethod",
        ] {
            assert!(
                !is_peer_gone(&method_error(name)),
                "{name} must not be read as the peer having left"
            );
        }
        assert!(!is_peer_gone(&zbus::Error::InvalidReply));
    }

    #[test]
    fn other_dbus_failures_are_not_absence() {
        for name in [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Timeout",
            "org.freedesktop.DBus.Error.Disconnected",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.UnknownProperty",
        ] {
            assert!(
                !is_absent_member(&method_error(name)),
                "{name} must stay a failure"
            );
        }
        // A transport-level failure carries no error name at all.
        assert!(!is_absent_member(&zbus::Error::InvalidReply));
    }

    /// A frame the scan could not classify must fail the listing, naming the
    /// app and the object path. `Panel` is the only kind Linux vends, so
    /// swallowing this would render a broken panel process as a desktop with
    /// no panels at all — indistinguishable from the honest empty answer.
    #[test]
    fn a_classification_failure_names_the_app_and_the_top_level() {
        let mut app = ElementData::for_role(Role::Application);
        app.name = Some("xfce4-panel".to_string());
        app.pid = Some(4242);
        let top = AccessibleRef {
            bus_name: ":1.42".to_string(),
            path: "/org/a11y/atspi/accessible/7".to_string(),
        };
        let err = classify_failure(
            &app,
            &top,
            Error::platform(-1, "GetRole failed: connection closed"),
        );
        let Error::Platform { code, message, .. } = err else {
            panic!("a D-Bus failure must stay a platform error");
        };
        assert_eq!(code, -1);
        assert!(message.contains("xfce4-panel"), "{message}");
        assert!(message.contains("pid=4242"), "{message}");
        assert!(
            message.contains("/org/a11y/atspi/accessible/7"),
            "{message}"
        );
        // Never masks the underlying D-Bus error (tenet 1).
        assert!(message.contains("GetRole failed"), "{message}");
    }

    /// An unnamed application still produces a usable message — the object
    /// path is what a consumer actually goes looking with.
    #[test]
    fn a_classification_failure_survives_an_unnamed_app() {
        let app = ElementData::for_role(Role::Application);
        let top = AccessibleRef {
            bus_name: ":1.9".to_string(),
            path: "/org/a11y/atspi/accessible/3".to_string(),
        };
        let err = classify_failure(&app, &top, Error::platform(-1, "GetAttributes failed"));
        let msg = err.to_string();
        assert!(msg.contains("<unnamed>"), "{msg}");
        assert!(msg.contains("/org/a11y/atspi/accessible/3"), "{msg}");
    }

    /// Per-object read counters for the simulated AT-SPI peer.
    #[derive(Default)]
    struct InterfaceProbes {
        children: AtomicU64,
        interfaces: AtomicU64,
        role: AtomicU64,
        name: AtomicU64,
        role_name: AtomicU64,
        state: AtomicU64,
        enabled: std::sync::atomic::AtomicBool,
        extra_state: AtomicU64,
        interface_reply: Mutex<Option<zbus::fdo::Result<Vec<String>>>>,
        text: std::sync::atomic::AtomicUsize,
        value: std::sync::atomic::AtomicUsize,
    }

    impl InterfaceProbes {
        fn text(&self) -> usize {
            self.text.load(Ordering::SeqCst)
        }
        fn value(&self) -> usize {
            self.value.load(Ordering::SeqCst)
        }
    }

    /// AT-SPI peer whose `GetInterfaces` reply is configurable.
    struct InterfacePeer {
        name: &'static str,
        role: &'static str,
        children: Vec<&'static str>,
        interfaces: Vec<&'static str>,
        probes: Arc<InterfaceProbes>,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl InterfacePeer {
        fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
            self.probes.children.fetch_add(1, Ordering::SeqCst);
            self.children
                .iter()
                .map(|path| {
                    (
                        "org.test.Ifaces".into(),
                        zbus::zvariant::OwnedObjectPath::try_from(*path).expect("test path"),
                    )
                })
                .collect()
        }

        fn get_role(&self) -> u32 {
            self.probes.role.fetch_add(1, Ordering::SeqCst);
            match self.role {
                "application" => ATSPI_ROLE_APPLICATION,
                "push button" => 43,
                "entry" => 0, // This peer requires the role-name fallback.
                "slider" => 51,
                "password text" => ATSPI_ROLE_PASSWORD_TEXT,
                "numbered entry" => 79,
                other => panic!("unexpected fixture role {other}"),
            }
        }

        fn get_state(&self) -> Vec<u32> {
            self.probes.state.fetch_add(1, Ordering::SeqCst);
            let enabled_bit = u32::from(self.probes.enabled.load(Ordering::SeqCst)) << 8;
            let bits = self.probes.extra_state.load(Ordering::SeqCst);
            vec![enabled_bit | bits as u32, (bits >> 32) as u32]
        }

        fn get_role_name(&self) -> &str {
            self.probes.role_name.fetch_add(1, Ordering::SeqCst);
            self.role
        }

        fn get_interfaces(&self) -> zbus::fdo::Result<Vec<String>> {
            self.probes.interfaces.fetch_add(1, Ordering::SeqCst);
            if let Some(reply) = self.probes.interface_reply.lock().unwrap().take() {
                return reply;
            }
            Ok(self.interfaces.iter().map(|s| s.to_string()).collect())
        }

        #[zbus(property)]
        fn name(&self) -> &str {
            self.probes.name.fetch_add(1, Ordering::SeqCst);
            self.name
        }
    }

    /// Text interface served on every object, the way atk-bridge registers
    /// its handlers regardless of what the underlying AtkObject implements.
    /// Each read is counted so a test can prove it was never issued.
    struct FakeText {
        text: &'static str,
        probes: std::sync::Arc<InterfaceProbes>,
    }

    #[zbus::interface(name = "org.a11y.atspi.Text")]
    impl FakeText {
        fn get_text(&self, start: i32, end: i32) -> String {
            self.probes.text.fetch_add(1, Ordering::SeqCst);
            self.text
                .chars()
                .skip(start.max(0) as usize)
                .take((end - start).max(0) as usize)
                .collect()
        }

        #[zbus(property)]
        fn character_count(&self) -> i32 {
            self.probes.text.fetch_add(1, Ordering::SeqCst);
            self.text.chars().count() as i32
        }
    }

    struct FakeValue {
        value: f64,
        probes: std::sync::Arc<InterfaceProbes>,
    }

    #[zbus::interface(name = "org.a11y.atspi.Value")]
    impl FakeValue {
        #[zbus(property)]
        fn current_value(&self) -> f64 {
            self.probes.value.fetch_add(1, Ordering::SeqCst);
            self.value
        }

        #[zbus(property)]
        fn minimum_value(&self) -> f64 {
            self.probes.value.fetch_add(1, Ordering::SeqCst);
            0.0
        }

        #[zbus(property)]
        fn maximum_value(&self) -> f64 {
            self.probes.value.fetch_add(1, Ordering::SeqCst);
            100.0
        }
    }

    struct InterfaceFixture {
        _server: Connection,
        provider: std::sync::Arc<LinuxProvider>,
        root: ElementData,
        /// Push button: reports neither Text nor Value.
        plain: std::sync::Arc<InterfaceProbes>,
        /// Text field: reports Text *and* Value, like AccessKit, whose
        /// CurrentValue is a meaningless 0.0 on text.
        entry: std::sync::Arc<InterfaceProbes>,
        /// Slider: reports Value only.
        slider: std::sync::Arc<InterfaceProbes>,
    }

    type TestMatchRule = (
        Vec<i32>,
        i32,
        HashMap<String, String>,
        i32,
        Vec<i32>,
        i32,
        Vec<String>,
        i32,
        bool,
    );

    struct IncompleteCollection(Arc<AtomicU64>);

    #[zbus::interface(name = "org.a11y.atspi.Collection")]
    impl IncompleteCollection {
        fn get_matches(
            &self,
            _rule: TestMatchRule,
            _sort: u32,
            count: i32,
            traverse: bool,
        ) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
            assert!(count > 0 && traverse);
            self.0.fetch_add(1, Ordering::SeqCst);
            // Reordered and incomplete, including a reference that went stale.
            ["/slider", "/gone", "/plain"]
                .into_iter()
                .map(|path| {
                    (
                        "org.test.Ifaces".into(),
                        path.try_into().expect("valid path"),
                    )
                })
                .collect()
        }
    }

    fn interface_peer() -> InterfaceFixture {
        interface_peer_with_collection(None)
    }

    fn interface_peer_with_collection(collection: Option<Arc<AtomicU64>>) -> InterfaceFixture {
        interface_graph(collection, false)
    }

    fn interface_graph(collection: Option<Arc<AtomicU64>>, shared: bool) -> InterfaceFixture {
        interface_graph_with_entry(collection, shared, "entry")
    }

    /// `entry_role` is the role name of the text field at `/entry`.
    fn interface_graph_with_entry(
        collection: Option<Arc<AtomicU64>>,
        shared: bool,
        entry_role: &'static str,
    ) -> InterfaceFixture {
        const ACC: &str = "org.a11y.atspi.Accessible";
        const TEXT: &str = "org.a11y.atspi.Text";
        const VALUE: &str = "org.a11y.atspi.Value";
        let plain = std::sync::Arc::new(InterfaceProbes::default());
        let entry = std::sync::Arc::new(InterfaceProbes::default());
        let slider = std::sync::Arc::new(InterfaceProbes::default());
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let objects = [
            (
                "/plain",
                "push button",
                "OK",
                vec![ACC],
                "",
                7.0,
                plain.clone(),
            ),
            (
                "/entry",
                entry_role,
                "Entry",
                vec![ACC, TEXT, VALUE],
                "hello",
                0.0,
                entry.clone(),
            ),
            (
                "/slider",
                "slider",
                "Volume",
                vec![ACC, VALUE],
                "",
                42.0,
                slider.clone(),
            ),
        ];
        let server = std::thread::spawn(move || {
            let mut builder =
                zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                    .server(zbus::Guid::generate())
                    .expect("server GUID")
                    .p2p()
                    .serve_at(
                        "/root",
                        InterfacePeer {
                            name: "App",
                            role: "application",
                            children: vec!["/plain", "/entry", "/slider"],
                            interfaces: if collection.is_some() {
                                vec![ACC, "org.a11y.atspi.Collection"]
                            } else {
                                vec![ACC]
                            },
                            probes: Default::default(),
                        },
                    )
                    .expect("root interface");
            if let Some(probes) = collection {
                builder = builder
                    .serve_at("/root", IncompleteCollection(probes))
                    .expect("collection interface");
            }
            for (path, role, name, interfaces, text, value, probes) in objects {
                builder = builder
                    .serve_at(
                        path,
                        InterfacePeer {
                            name,
                            role,
                            children: if shared && path == "/plain" {
                                vec!["/slider"]
                            } else {
                                vec![]
                            },
                            interfaces,
                            probes: probes.clone(),
                        },
                    )
                    .expect("accessible")
                    .serve_at(
                        path,
                        FakeText {
                            text,
                            probes: probes.clone(),
                        },
                    )
                    .expect("text")
                    .serve_at(path, FakeValue { value, probes })
                    .expect("value");
            }
            builder.build().expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let server = server.join().expect("server thread");
        let provider = std::sync::Arc::new(LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        });
        let root = provider.build_element_data(
            &AccessibleRef {
                bus_name: "org.test.Ifaces".into(),
                path: "/root".into(),
            },
            None,
        );
        InterfaceFixture {
            _server: server,
            provider,
            root,
            plain,
            entry,
            slider,
        }
    }

    #[test]
    fn collection_is_only_a_discovery_hint_for_exhaustive_queries() {
        let calls = Arc::new(AtomicU64::new(0));
        let fx = interface_peer_with_collection(Some(calls.clone()));
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        assert!(app.locator("button").exists().unwrap());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "early exit uses the live walk"
        );
        let names: Vec<_> = app
            .locator("*")
            .elements()
            .unwrap()
            .into_iter()
            .map(|element| element.name.clone().unwrap())
            .collect();
        assert_eq!(names, ["OK", "Entry", "Volume"]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn text_set_value_requires_writable_state_and_confirmed_editable_text() {
        let fx = interface_peer();
        let target = AccessibleRef {
            bus_name: "org.test.Ifaces".into(),
            path: "/entry".into(),
        };
        let text = || "org.a11y.atspi.Text".to_string();
        let editable = || "org.a11y.atspi.EditableText".to_string();
        for (bits, reply, expected) in [
            (STATE_EDITABLE, Ok(vec![text(), editable()]), true),
            (
                STATE_EDITABLE | STATE_READ_ONLY,
                Ok(vec![text(), editable()]),
                false,
            ),
            (STATE_EDITABLE, Ok(vec![text()]), false),
            (
                STATE_EDITABLE,
                Err(zbus::fdo::Error::Failed("interfaces unavailable".into())),
                false,
            ),
        ] {
            fx.entry.extra_state.store(bits, Ordering::SeqCst);
            *fx.entry.interface_reply.lock().unwrap() = Some(reply);
            fx.entry.interfaces.store(0, Ordering::SeqCst);
            let entry = fx.provider.build_element_data(&target, None);
            assert_eq!(entry.actions.iter().any(|a| a == "set_value"), expected);
            assert!(fx
                .provider
                .get_action_index(entry.handle, "set_value")
                .is_err());
            assert_eq!(fx.entry.interfaces.load(Ordering::SeqCst), 1);
        }
    }

    /// Issue #465: atk-bridge answers Text / Value reads on every object and
    /// logs a CRITICAL for each one whose AtkObject lacks the interface. A
    /// tree read must only ask a node for the interfaces it reports, while
    /// still reading values from the nodes that do.
    #[test]
    fn tree_reads_only_probe_interfaces_the_node_reports() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let tree = app.tree(None).expect("tree");
        let child = |name: &str| {
            tree.children
                .iter()
                .find(|c| c.name.as_deref() == Some(name))
                .unwrap_or_else(|| panic!("{name} in tree"))
        };

        assert_eq!(child("OK").value, None);
        assert_eq!(fx.plain.text(), 0, "Text read on a node without Text");
        assert_eq!(fx.plain.value(), 0, "Value read on a node without Value");

        // Text is still preferred over Value where both are reported.
        assert_eq!(child("Entry").value.as_deref(), Some("hello"));
        assert!(fx.entry.text() > 0);

        assert_eq!(child("Volume").value.as_deref(), Some("42"));
        let slider = app
            .children()
            .expect("children")
            .into_iter()
            .find(|c| c.name.as_deref() == Some("Volume"))
            .expect("slider element");
        assert_eq!(slider.numeric_value, Some(42.0));
        assert_eq!(slider.max_value, Some(100.0));
        assert_eq!(fx.slider.text(), 0, "Text read on a Value-only node");

        // The selector fast path resolves `value` without building the
        // whole element, and must obey the same gate.
        assert_eq!(
            app.locator(r#"[value="hello"]"#)
                .elements()
                .expect("value locator")
                .len(),
            1
        );
        assert_eq!(
            fx.plain.text(),
            0,
            "matcher read Text on a node without Text"
        );
        assert_eq!(
            fx.plain.value(),
            0,
            "matcher read Value on a node without Value"
        );
    }

    /// With protected content reads off, no path that reads values may put a
    /// password field's contents on the bus, and no path may pay for that
    /// with an extra call. The setting is process-wide, so the test runs
    /// itself again in a process that has it off.
    #[test]
    fn withheld_password_contents_are_never_requested() {
        const NAME: &str = "atspi::tests::withheld_password_contents_are_never_requested";
        let withheld = xa11y_core::withhold_protected_content();
        if !withheld {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env(xa11y_core::PROTECTED_CONTENT_READS_ENV_VAR, "0")
                .output()
                .expect("the child starts");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
        }

        let fx = interface_graph_with_entry(None, false, "password text");
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let entry = app.locator("text_field").element().unwrap();
        assert!(entry.states.password);
        assert_eq!(entry.states.content_withheld, withheld);
        assert_eq!(entry.value.as_deref(), (!withheld).then_some("hello"));

        let tree = app.tree(None).unwrap();
        let node = &tree.children[1];
        assert_eq!(node.value.as_deref(), (!withheld).then_some("hello"));
        for (selector, expected) in [
            (r#"[value="hello"]"#, usize::from(!withheld)),
            (r#"text_field[value*="ell"]"#, usize::from(!withheld)),
            (r#"[content_withheld="true"]"#, usize::from(withheld)),
            (r#"[value="42"]"#, 1),
        ] {
            assert_eq!(
                app.locator(selector).count().unwrap(),
                expected,
                "{selector}"
            );
        }

        if withheld {
            assert_eq!(fx.entry.text(), 0, "the contents were requested");
            assert_eq!(fx.entry.value(), 0, "the contents were requested");
        } else {
            assert!(fx.entry.text() > 0);
        }
    }

    /// A field whose role number says what it is costs the same reads either
    /// way, and keeps its value.
    #[test]
    fn withholding_costs_an_ordinary_field_nothing() {
        const NAME: &str = "atspi::tests::withholding_costs_an_ordinary_field_nothing";
        let fx = interface_graph_with_entry(None, false, "numbered entry");
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let p = &fx.entry;
        let counters = [&p.role, &p.role_name, &p.name, &p.state, &p.interfaces];
        for counter in counters {
            counter.store(0, Ordering::SeqCst);
        }
        let text_before = p.text();
        assert_eq!(app.locator(r#"[value="hello"]"#).count().unwrap(), 1);
        let tree = app.tree(None).unwrap();
        assert_eq!(tree.children[1].value.as_deref(), Some("hello"));
        let entry = app.locator("text_field").element().unwrap();
        assert_eq!(entry.value.as_deref(), Some("hello"));
        assert!(!entry.states.content_withheld);
        let reads = format!(
            "reads={:?},{}",
            counters.map(|c| c.load(Ordering::SeqCst)),
            p.text() - text_before
        );
        println!("{reads}");
        if xa11y_core::withhold_protected_content() {
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(xa11y_core::PROTECTED_CONTENT_READS_ENV_VAR, "0")
            .output()
            .expect("the child starts");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        assert!(stdout.contains(&reads), "expected {reads} in {stdout}");
    }

    #[test]
    fn flat_union_counts_without_hydrating_and_hydrates_each_hit_once() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        // The same slider matches both clauses. Its Value interface is only
        // needed when building the returned snapshot.
        let union = app.locator(r#"[name="Volume"], *:nth(3)"#);
        assert_eq!(union.count().expect("union count"), 1);
        assert!(union.exists().expect("union exists"));
        assert_eq!(fx.slider.value(), 0);

        let single = app
            .locator(r#"[name="Volume"]"#)
            .elements()
            .expect("single match");
        let reads = fx.slider.value();
        assert!(reads > 0);

        let matches = union.elements().expect("union matches");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].numeric_value, single[0].numeric_value);
        assert_eq!(fx.slider.value() - reads, reads);
    }

    #[test]
    fn prefix_queries_and_capture_read_only_the_returned_snapshots() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let union = app.locator(r#"button, [name="Volume"]"#);
        assert!(union.exists().expect("ordered union exists"));
        assert_eq!(fx.slider.name.load(Ordering::SeqCst), 0);
        let (prefix, total) = union.elements_prefix(1).expect("prefix and total");
        assert_eq!(total, 2);
        assert_eq!(prefix.len(), 1);
        assert_eq!(prefix[0].name.as_deref(), Some("OK"));
        assert_eq!(fx.slider.value(), 0);
        let cap = app
            .as_element()
            .capture(&xa11y_core::capture::CaptureOptions::new().max_nodes(2))
            .expect("bounded capture");
        assert_eq!(cap.root().children_count, Some(3));
        assert_eq!(cap.root().children.len(), 1);
        assert_eq!(fx.slider.value(), 0);
        assert_eq!(fx.entry.text(), 0);
    }

    #[test]
    fn query_reads_are_shared_across_clauses_and_refreshed_on_the_next_query() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let slider = &fx.slider;
        slider.enabled.store(true, Ordering::SeqCst);
        let locator = app.locator(
            r#"slider[name="Volume"][enabled="true"], slider[name^="Vol"][enabled="true"]"#,
        );

        assert_eq!(locator.count().expect("count enabled slider"), 1);
        assert_eq!(slider.name.load(Ordering::SeqCst), 1);
        assert_eq!(slider.state.load(Ordering::SeqCst), 1);

        slider.enabled.store(false, Ordering::SeqCst);
        assert_eq!(locator.count().expect("count disabled slider"), 0);
        assert_eq!(slider.name.load(Ordering::SeqCst), 2);
        assert_eq!(slider.state.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn descendant_query_only_materializes_the_terminal_hit() {
        let fx = interface_graph(None, true);
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let locator = app.locator(r#"button[name="OK"] slider[name="Volume"]"#);
        for round in 1..=2 {
            let hits = locator.elements().unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].numeric_value, Some(42.0));
            assert_eq!(fx.plain.state.load(Ordering::SeqCst), 0);
            assert_eq!(fx.plain.children.load(Ordering::SeqCst), round);
            assert_eq!(fx.slider.state.load(Ordering::SeqCst), round);
            assert_eq!(fx.slider.name.load(Ordering::SeqCst), round);
        }
    }

    #[test]
    fn shared_child_reuses_reads_across_combinators_and_union_clauses() {
        let fx = interface_graph(None, true);
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let locator = app.locator(r#"button > slider, button slider, slider[name="Volume"]"#);
        for round in 1..=2 {
            let hits = locator.elements().expect("one shared slider");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].numeric_value, Some(42.0));
            for field in [
                &fx.slider.role,
                &fx.slider.name,
                &fx.slider.state,
                &fx.slider.interfaces,
                &fx.slider.children,
                &fx.plain.children,
            ] {
                assert_eq!(field.load(Ordering::SeqCst), round);
            }
            assert_eq!(fx.slider.value(), 3 * round as usize);
        }
    }

    #[test]
    fn concurrent_visits_share_fields_only_inside_one_query() {
        let fx = interface_peer();
        let node = AccessibleRef {
            bus_name: "org.test.Ifaces".into(),
            path: "/slider".into(),
        };
        for round in 1..=2 {
            let cache = QueryCache::default();
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        assert_eq!(cache.reads(&node).number(&fx.provider, &node), Some(51));
                        assert_eq!(
                            cache.children(&fx.provider, &node).expect("children"),
                            Some(vec![])
                        );
                    });
                }
            });
            assert_eq!(fx.slider.role.load(Ordering::SeqCst), round);
            assert_eq!(fx.slider.children.load(Ordering::SeqCst), round);
        }
    }

    #[test]
    fn selector_and_materialization_share_raw_reads_but_each_poll_is_fresh() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let slider = &fx.slider;
        let locator = app.locator(r#"slider[name="Volume"][value="42"][enabled="true"], slider[name^="Vol"][enabled="false"]"#);
        for (poll, enabled) in [(1, true), (2, false)] {
            slider.enabled.store(enabled, Ordering::SeqCst);
            let hits = locator.elements().expect("matching slider");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].states.enabled, enabled);
            assert_eq!(hits[0].numeric_value, Some(42.0));
            assert_eq!(slider.name.load(Ordering::SeqCst), poll);
            assert_eq!(slider.state.load(Ordering::SeqCst), poll);
            assert_eq!(slider.interfaces.load(Ordering::SeqCst), poll);
            // CurrentValue serves both the string filter and numeric field.
            assert_eq!(slider.value(), 3 * poll as usize);
        }
        let first = locator.first().element().expect("first slider");
        assert!(!first.states.enabled);
        assert_eq!(slider.name.load(Ordering::SeqCst), 3);
        assert_eq!(slider.state.load(Ordering::SeqCst), 3);
        assert_eq!(slider.value(), 9);
    }

    #[test]
    fn reference_filters_reject_before_property_reads_and_hits_reuse_the_role_probe() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let missing = app.locator(r#"slider[name="Volume"][enabled="true"][stable_id="/missing"]"#);
        assert_eq!(missing.count().expect("missing identifier"), 0);
        assert_eq!(fx.slider.name.load(Ordering::SeqCst), 0);
        assert_eq!(fx.slider.state.load(Ordering::SeqCst), 0);

        let before = fx.slider.role.load(Ordering::SeqCst);
        let found = app.locator("slider").elements().expect("slider snapshot");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].role, Role::Slider);
        assert_eq!(fx.slider.role.load(Ordering::SeqCst) - before, 1);
    }

    #[test]
    fn snapshot_filters_reuse_the_observation_and_register_only_returned_matches() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        let count = app.locator(r#"slider[numeric_value="42.0"]"#);
        assert_eq!(count.count().expect("count matching slider"), 1);
        let snapshot_reads = fx.slider.value();
        assert!(snapshot_reads > 0);
        assert!(!fx
            .provider
            .handle_cache
            .lock()
            .expect("handles")
            .by_ref
            .contains_key(&("org.test.Ifaces".into(), "/slider".into()),));

        for selector in [
            r#"slider[numeric_value="42.0"]"#,
            r#"slider, slider[numeric_value="99.0"]"#,
            r#"slider[numeric_value="42.0"], button > text_field"#,
        ] {
            let before = fx.slider.value();
            let matches = app.locator(selector).elements().expect("slider result");
            assert_eq!(matches.len(), 1, "{selector}");
            assert_eq!(matches[0].numeric_value, Some(42.0));
            assert_eq!(fx.slider.value() - before, snapshot_reads, "{selector}");
            let aref = fx
                .provider
                .get_cached(matches[0].handle)
                .expect("live handle");
            assert_eq!(aref.path, "/slider");
        }
    }

    #[test]
    fn query_role_mapping_and_platform_match_share_the_role_name() {
        let fx = interface_peer();
        let app = xa11y_core::App::from_data(fx.provider.clone(), fx.root.clone());
        assert_eq!(app.locator("entry").count().expect("platform role"), 1);
        assert_eq!(fx.entry.role_name.load(Ordering::SeqCst), 1);
    }

    // ── #484: method timeout and unresponsive-peer errors ────────────────

    #[test]
    fn process_state_parses_after_the_last_paren() {
        assert_eq!(
            parse_process_state("1234 (xa11y-test-app) T 1 1234 1234 0 -1"),
            Some('T')
        );
        // A command name containing ") S (" must not be read as the state.
        assert_eq!(
            parse_process_state("42 (evil) S (name) t 1 42 42 0 -1"),
            Some('t')
        );
        assert_eq!(parse_process_state("garbage"), None);
        assert_eq!(parse_process_state("1 (x)"), None);
    }

    #[test]
    fn own_process_state_is_readable() {
        let state = read_process_state(std::process::id()).expect("own /proc stat");
        assert!(matches!(state, 'R' | 'S'), "unexpected own state {state}");
    }

    #[test]
    fn unresponsive_peer_error_names_app_pid_and_state() {
        let aref = AccessibleRef {
            bus_name: ":1.42".into(),
            path: "/org/a11y/atspi/accessible/root".into(),
        };
        let err = unresponsive_peer_error(&aref, "Accessible.Name", Some(4321), Some('T'));
        let Error::Timeout {
            elapsed, diagnosis, ..
        } = &err
        else {
            panic!("expected Timeout, got {err:?}");
        };
        assert_eq!(*elapsed, ATSPI_METHOD_TIMEOUT);
        let d = diagnosis.as_deref().expect("diagnosis attached");
        let condition = d.condition.as_deref().expect("condition");
        assert!(condition.contains(":1.42") && condition.contains("pid 4321"));
        assert!(condition.contains("Accessible.Name"));
        let observed = d.last_observed.as_deref().expect("last_observed");
        assert!(observed.contains("stopped (SIGSTOP"), "{observed}");
        assert!(observed.contains("/org/a11y/atspi/accessible/root"));
        // Rendered message carries it too, for consumers that only print.
        assert!(err.to_string().contains("pid 4321"));

        let err = unresponsive_peer_error(&aref, "Accessible.Name", None, None);
        let d = err.diagnosis().expect("diagnosis");
        assert!(d.condition.as_deref().unwrap_or("").contains("pid unknown"));
    }

    #[test]
    fn timeout_classification_is_the_io_kind_only() {
        let timed_out = zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        )));
        assert!(is_timeout(&timed_out));
        let reset = zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        )));
        assert!(!is_timeout(&reset));
        // A peer's own Timeout *reply* is not our method timeout expiring.
        assert!(!is_timeout(&method_error(
            "org.freedesktop.DBus.Error.Timeout"
        )));
    }

    #[test]
    fn property_read_errors_classify_like_method_errors() {
        let gone = zbus::Error::from(zbus::fdo::Error::ServiceUnknown("gone".into()));
        assert!(is_peer_gone(&gone));
        let absent = zbus::Error::from(zbus::fdo::Error::UnknownProperty("Name".into()));
        assert!(!is_peer_gone(&absent));
        let absent = zbus::Error::from(zbus::fdo::Error::UnknownInterface("x".into()));
        assert!(is_absent_member(&absent));
        let no_reply = zbus::Error::from(zbus::fdo::Error::NoReply("hung".into()));
        assert!(!is_peer_gone(&no_reply) && !is_absent_member(&no_reply));
    }

    /// An application whose `Name` getter never returns in time: what a
    /// SIGSTOPped process looks like from the bus.
    struct HungPeer;

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl HungPeer {
        #[zbus(property)]
        fn name(&self) -> String {
            std::thread::sleep(std::time::Duration::from_secs(2));
            "late".into()
        }
    }

    #[test]
    fn hung_peer_name_read_times_out_with_a_named_error() {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .serve_at("/org/a11y/atspi/accessible/root", HungPeer)
                .expect("hung interface")
                .build()
                .expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .method_timeout(std::time::Duration::from_millis(200))
            .build()
            .expect("client connection");
        let _server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let aref = AccessibleRef {
            bus_name: "org.test.Hung".into(),
            path: "/org/a11y/atspi/accessible/root".into(),
        };
        let start = std::time::Instant::now();
        let err = provider
            .read_app_name(&aref)
            .expect_err("a hung peer must not read as a name or as absent");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(1500),
            "the read waited for the peer instead of timing out: {:?}",
            start.elapsed()
        );
        let d = err.diagnosis().expect("timeout carries a diagnosis");
        assert!(matches!(err, Error::Timeout { .. }), "{err:?}");
        assert!(d
            .condition
            .as_deref()
            .unwrap_or("")
            .contains("org.test.Hung"));
    }

    /// The caller's deadline, not the connection's 5 s method timeout, ends a
    /// call to a hung peer, and the error names the call as pending (#531).
    #[test]
    fn hung_peer_read_ends_at_the_callers_deadline() {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .serve_at("/org/a11y/atspi/accessible/root", HungPeer)
                .expect("hung interface")
                .build()
                .expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .method_timeout(ATSPI_METHOD_TIMEOUT)
            .build()
            .expect("client connection");
        let _server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let aref = AccessibleRef {
            bus_name: "org.test.Hung".into(),
            path: "/org/a11y/atspi/accessible/root".into(),
        };
        let budget = std::time::Duration::from_millis(300);
        let start = std::time::Instant::now();
        let err = xa11y_core::Deadline::after(budget)
            .scope(|| provider.read_app_name(&aref))
            .expect_err("a hung peer must not read as a name or as absent");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(1200),
            "the read ran past the deadline: {:?}",
            start.elapsed()
        );
        let Error::Timeout { elapsed, .. } = &err else {
            panic!("expected a timeout, got {err:?}");
        };
        assert_eq!(*elapsed, budget);
        let pending = err
            .diagnosis()
            .and_then(|d| d.pending.as_deref())
            .expect("names the call in flight");
        assert!(pending.starts_with("Accessible.Name on /org/a11y/atspi/accessible/root"));
        assert!(pending.contains("org.test.Hung"), "{pending}");
    }

    /// A registry listing one application whose own `GetChildren` hangs.
    struct RegistryRoot;

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl RegistryRoot {
        fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
            vec![(
                "org.test.Hung".into(),
                zbus::zvariant::OwnedObjectPath::try_from("/hungapp").expect("path"),
            )]
        }
    }

    struct HungChildren;

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl HungChildren {
        fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
            std::thread::sleep(std::time::Duration::from_secs(2));
            vec![]
        }
    }

    #[test]
    fn focused_app_reports_a_hung_app_instead_of_skipping_it() {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .serve_at("/org/a11y/atspi/accessible/root", RegistryRoot)
                .expect("registry interface")
                .serve_at("/hungapp", HungChildren)
                .expect("hung interface")
                .build()
                .expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .method_timeout(std::time::Duration::from_millis(200))
            .build()
            .expect("client connection");
        let _server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let err = provider
            .focused_app()
            .expect_err("a hung app must not read as 'nothing focused'");
        assert!(matches!(err, Error::Timeout { .. }), "{err:?}");
        let condition = err
            .diagnosis()
            .and_then(|d| d.condition.clone())
            .unwrap_or_default();
        assert!(
            condition.contains("org.test.Hung") && condition.contains("GetChildren"),
            "{condition}"
        );
    }

    /// A connected client/server pair over a socket pair: the server end
    /// stands in for the bus, so dropping it is the bus hanging up.
    /// An `org.a11y.atspi.Action` peer whose `NActions` is a `u` (as some
    /// bridges send it) and whose `GetName` can fail.
    struct ActionsPeer {
        names: Vec<&'static str>,
        fail_name: bool,
    }

    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl ActionsPeer {
        #[zbus(property, name = "NActions")]
        fn n_actions(&self) -> u32 {
            self.names.len() as u32
        }

        fn get_name(&self, index: i32) -> zbus::fdo::Result<String> {
            if self.fail_name {
                return Err(zbus::fdo::Error::Failed("name unreadable".into()));
            }
            Ok(self.names[index as usize].to_string())
        }
    }

    /// #703: an action read that fails is an error, not "no actions", and
    /// an object without the interface is no actions, not an error.
    #[test]
    fn read_actions_fails_on_a_failed_read_and_accepts_an_unsigned_count() {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .serve_at(
                    "/ok",
                    ActionsPeer {
                        names: vec!["click", "click", "expand or contract"],
                        fail_name: false,
                    },
                )
                .expect("ok")
                .serve_at(
                    "/broken",
                    ActionsPeer {
                        names: vec!["click"],
                        fail_name: true,
                    },
                )
                .expect("broken")
                // An object with no Action interface.
                .serve_at("/noaction", ScrollAccessible { state_fails: false })
                .expect("noaction")
                .build()
                .expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let _server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let at = |path: &str| AccessibleRef {
            bus_name: "org.test.Actions".into(),
            path: path.into(),
        };

        let (actions, indices) = provider.get_actions(&at("/ok")).expect("actions read");
        assert_eq!(actions.first().map(String::as_str), Some("press"));
        assert_eq!(indices.get("press"), Some(&0), "first index of a name wins");

        let err = provider
            .get_actions(&at("/broken"))
            .expect_err("a failed GetName is not 'no actions'");
        assert!(
            matches!(&err, Error::Platform { message, .. }
                if message.contains("/broken") && message.contains("name unreadable")),
            "{err:?}"
        );

        // No Action interface on a live object: no actions.
        let (actions, indices) = provider
            .get_actions(&at("/noaction"))
            .expect("an object without Action has no actions");
        assert!(actions.is_empty() && indices.is_empty());
        // A destroyed object is not "no actions".
        assert!(provider.get_actions(&at("/missing")).is_err());
    }

    fn p2p_pair() -> (Connection, Connection) {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                .server(zbus::Guid::generate())
                .expect("server GUID")
                .p2p()
                .build()
                .expect("server connection")
        });
        let client = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        (server.join().expect("server thread"), client)
    }

    fn wait_closed(conn: &Connection) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !conn.is_closed() {
            assert!(
                std::time::Instant::now() < deadline,
                "peer hang-up never closed the client connection"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn aref(bus: &str, path: &str) -> AccessibleRef {
        AccessibleRef {
            bus_name: bus.into(),
            path: path.into(),
        }
    }

    /// One platform object keeps one handle while resident, keyed by bus
    /// name *and* path, so repeated reads and events stop evicting the
    /// handles a caller holds.
    #[test]
    fn handle_table_reuses_a_resident_handle_per_bus_and_path() {
        let mut table = HandleTable::new(MAX_CACHED_ELEMENTS);
        let first = table.intern(aref(":1.7", "/a/1"), Role::Button);
        assert_eq!(table.intern(aref(":1.7", "/a/1"), Role::Button), first);
        let other_path = table.intern(aref(":1.7", "/a/2"), Role::Button);
        let other_bus = table.intern(aref(":1.8", "/a/1"), Role::Button);
        assert_ne!(first, other_path);
        assert_ne!(first, other_bus);
        assert_ne!(other_path, other_bus);
        assert_eq!(table.get(&first).map(|r| r.path.as_str()), Some("/a/1"));
        assert_eq!(
            table.get(&other_bus).map(|r| r.bus_name.as_str()),
            Some(":1.8")
        );
    }

    /// Re-registering resident objects never evicts one of them, however
    /// often it happens: the busy-subscription case (#480 follow-up).
    #[test]
    fn handle_table_refreshes_do_not_evict_resident_handles() {
        let mut table = HandleTable::new(3);
        let held: Vec<u64> = (0..3)
            .map(|i| table.intern(aref(":1.7", &format!("/a/{i}")), Role::Button))
            .collect();
        for _ in 0..10_000 {
            for (i, &handle) in held.iter().enumerate() {
                assert_eq!(
                    table.intern(aref(":1.7", &format!("/a/{i}")), Role::Button),
                    handle
                );
            }
        }
        for handle in &held {
            assert!(table.get(handle).is_some());
        }
    }

    /// Eviction drops the reverse entry with the handle: the next
    /// registration of the evicted object mints a new handle (never the
    /// evicted one), and every reverse entry names a resident handle.
    #[test]
    fn handle_table_eviction_keeps_the_reverse_map_consistent() {
        let mut table = HandleTable::new(2);
        let a = table.intern(aref(":1.7", "/a"), Role::Button);
        let b = table.intern(aref(":1.7", "/b"), Role::Button);
        let c = table.intern(aref(":1.7", "/c"), Role::Button); // evicts a
        assert!(table.get(&a).is_none());
        assert!(!table.by_ref.values().any(|h| *h == a));
        let a2 = table.intern(aref(":1.7", "/a"), Role::Button); // evicts b
        assert_ne!(a2, a, "an evicted handle is never handed out again");
        assert!(table.get(&b).is_none());
        assert_eq!(table.intern(aref(":1.7", "/c"), Role::Button), c);
        assert_eq!(table.by_ref.len(), 2);
        for handle in table.by_ref.values() {
            assert!(
                table.get(handle).is_some(),
                "reverse hit {handle} not resident"
            );
        }
        table.clear();
        assert!(table.by_ref.is_empty());
        assert!(table.get(&c).is_none());
    }

    /// Windows and dialogs never reuse a handle: the window manager binds
    /// a handle to one native window for good, and a window shown again
    /// is a new native window under the same accessible path.
    #[test]
    fn handle_table_mints_windows_fresh() {
        let mut table = HandleTable::new(MAX_CACHED_ELEMENTS);
        for role in [Role::Window, Role::Dialog] {
            let first = table.intern(aref(":1.7", "/w"), role);
            let second = table.intern(aref(":1.7", "/w"), role);
            assert_ne!(first, second, "{role:?}");
            assert!(
                table.get(&first).is_some(),
                "the earlier handle still resolves"
            );
        }
        assert!(table.by_ref.is_empty());
    }

    /// A reused handle takes the latest action indices; an empty read
    /// empties the earlier map rather than leaving its indices callable.
    #[test]
    fn reused_handle_takes_the_latest_action_indices() {
        let cache = Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS));
        store_action_indices(&cache, 5, HashMap::new());
        assert!(
            cache.lock().expect("lock").get(&5).is_none(),
            "no entry for nothing"
        );
        store_action_indices(&cache, 5, HashMap::from([("press".to_string(), 0)]));
        store_action_indices(&cache, 5, HashMap::from([("expand".to_string(), 1)]));
        let map = cache.lock().expect("lock").get(&5).cloned().expect("entry");
        assert_eq!(map, HashMap::from([("expand".to_string(), 1)]));
        store_action_indices(&cache, 5, HashMap::new());
        assert!(cache
            .lock()
            .expect("lock")
            .get(&5)
            .expect("entry")
            .is_empty());
    }

    /// #480: a handle an event subscription mints through its registrar
    /// is one the provider resolves, with its action indices, and a
    /// reconnect forgets it like any other.
    #[test]
    fn registrar_handles_resolve_in_the_provider_and_go_stale_on_reconnect() {
        let (server, client) = p2p_pair();
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(client.clone()),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        // A clone of the provider's caches, as the event thread holds it.
        let registrar = provider.handle_registrar();
        let pressable = registrar.register(
            AccessibleRef {
                bus_name: ":1.7".into(),
                path: "/org/a11y/atspi/accessible/3".into(),
            },
            Role::Button,
            Some(HashMap::from([("press".to_string(), 2)])),
        );
        let inert = registrar.register(
            AccessibleRef {
                bus_name: ":1.7".into(),
                path: "/org/a11y/atspi/accessible/4".into(),
            },
            Role::StaticText,
            Some(HashMap::new()),
        );
        assert_ne!(pressable, 0, "0 is the snapshot sentinel");
        assert_ne!(pressable, inert);
        // Handles share the provider's counter, so a query never reuses one.
        let queried = provider.cache_element(
            AccessibleRef {
                bus_name: ":1.7".into(),
                path: "/org/a11y/atspi/accessible/5".into(),
            },
            Role::Button,
        );
        assert!(queried > inert);
        // A query that reaches an object an event already registered gets
        // the event's handle, not a second one.
        assert_eq!(
            provider.cache_element(
                AccessibleRef {
                    bus_name: ":1.7".into(),
                    path: "/org/a11y/atspi/accessible/3".into(),
                },
                Role::Button
            ),
            pressable
        );

        let aref = provider.get_cached(pressable).expect("registered handle");
        assert_eq!(aref.path, "/org/a11y/atspi/accessible/3");
        assert_eq!(provider.get_action_index(pressable, "press").ok(), Some(2));
        // A failed action read (`None`) leaves the held handle's indices in
        // place: an empty map here would make its `press` fail
        // ActionNotSupported because one event's read failed.
        assert_eq!(
            registrar.register(
                AccessibleRef {
                    bus_name: ":1.7".into(),
                    path: "/org/a11y/atspi/accessible/3".into(),
                },
                Role::Button,
                None,
            ),
            pressable
        );
        assert_eq!(provider.get_action_index(pressable, "press").ok(), Some(2));
        assert!(provider.get_cached(inert).is_ok());
        assert!(
            provider.get_action_index(inert, "press").is_err(),
            "no actions read, none stored"
        );

        drop(server);
        wait_closed(&client);
        let (_server2, client2) = p2p_pair();
        let fresh = provider
            .connection_with(|| Ok(client2))
            .expect("reconnected");
        assert!(!fresh.is_closed());
        assert!(matches!(
            provider.get_cached(pressable),
            Err(Error::ElementStale { .. })
        ));
        assert!(provider.get_action_index(pressable, "press").is_err());
        // The registrar still feeds the replacement cache.
        let after = registrar.register(
            AccessibleRef {
                bus_name: ":1.8".into(),
                path: "/org/a11y/atspi/accessible/1".into(),
            },
            Role::StaticText,
            Some(HashMap::new()),
        );
        assert!(provider.get_cached(after).is_ok());
    }

    #[test]
    fn closed_connection_is_replaced_and_old_handles_go_stale() {
        let (server, client) = p2p_pair();
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(client.clone()),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        let handle = provider.cache_element(
            AccessibleRef {
                bus_name: ":1.7".into(),
                path: "/org/a11y/atspi/accessible/3".into(),
            },
            Role::Button,
        );
        provider
            .action_indices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle, HashMap::from([("press".to_string(), 0)]));
        provider
            .gtk4
            .offset_units
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(":1.7".into(), rich::OffsetUnit::Utf16);

        // While the connection is live, nothing is reconnected or forgotten.
        let live = provider
            .connection_with(|| panic!("reconnected a live connection"))
            .expect("live connection");
        assert!(!live.is_closed());
        assert!(provider.get_cached(handle).is_ok());

        drop(server);
        wait_closed(&client);

        // A failed reconnect is returned as-is, and the next call retries.
        let err = provider
            .connection_with(|| Err(Error::platform(-1, "bus still down")))
            .expect_err("reconnect failure surfaces");
        assert!(err.to_string().contains("bus still down"));

        let (_server2, client2) = p2p_pair();
        let fresh = provider
            .connection_with(|| Ok(client2))
            .expect("reconnected");
        assert!(!fresh.is_closed(), "handed out the closed connection");
        // A restarted bus reuses `:1.N` names, so a handle from the old
        // connection must not resolve to whoever owns that name now.
        assert!(matches!(
            provider.get_cached(handle),
            Err(Error::ElementStale { .. })
        ));
        assert!(provider.get_action_index(handle, "press").is_err());
        // The text offset unit is per bus name too, and the name may now be
        // a different toolkit.
        assert!(provider
            .gtk4
            .offset_units
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
    }

    /// One node of the #590 hidden-reason fixture: a role number, a state
    /// set, a parent link and extents, any of which can fail to read.
    struct ClimbPeer {
        parent: &'static str,
        role: u32,
        state: u64,
        extents: (i32, i32, i32, i32),
        /// Reject `GetExtents` the way a hung or destroyed peer does.
        extents_error: bool,
        /// Counts `GetState` calls, to tell a memoized answer from a re-read.
        state_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// Reject `GetState` the way a hung peer does.
        state_error: bool,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl ClimbPeer {
        fn get_role(&self) -> u32 {
            self.role
        }

        fn get_state(&self) -> zbus::fdo::Result<Vec<u32>> {
            self.state_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.state_error {
                return Err(zbus::fdo::Error::NoReply("unresponsive".into()));
            }
            Ok(vec![self.state as u32, (self.state >> 32) as u32])
        }

        fn get_interfaces(&self) -> Vec<String> {
            vec![
                "org.a11y.atspi.Accessible".into(),
                "org.a11y.atspi.Component".into(),
            ]
        }

        #[zbus(property)]
        fn parent(&self) -> (String, zbus::zvariant::OwnedObjectPath) {
            (
                "org.test.Climb".into(),
                zbus::zvariant::OwnedObjectPath::try_from(self.parent).expect("test path"),
            )
        }
    }

    struct ClimbComponent {
        extents: (i32, i32, i32, i32),
        extents_error: bool,
    }

    #[zbus::interface(name = "org.a11y.atspi.Component")]
    impl ClimbComponent {
        fn get_extents(&self, _coord_type: u32) -> zbus::fdo::Result<(i32, i32, i32, i32)> {
            if self.extents_error {
                Err(zbus::fdo::Error::NoReply("unresponsive".into()))
            } else {
                Ok(self.extents)
            }
        }
    }

    /// The climb bus's application object. Bounds are read only once the
    /// toolkit is known not to be GTK 4, so the mock names one.
    struct ClimbApplication;

    #[zbus::interface(name = "org.a11y.atspi.Application")]
    impl ClimbApplication {
        #[zbus(property)]
        fn toolkit_name(&self) -> String {
            "ClimbKit".into()
        }
    }

    const CLIMB_DRAWN: u64 = ATSPI_VISIBLE | ATSPI_SHOWING;
    const ROLE_FILLER: u32 = 20;
    const ROLE_LAYERED_PANE: u32 = 30;
    const ROLE_LIST: u32 = 31;
    const ROLE_SCROLL_PANE: u32 = 49;

    /// A viewport-sized ancestor; the hidden object below sits far beneath it.
    const VIEWPORT: (i32, i32, i32, i32) = (0, 0, 200, 100);
    const BELOW: Rect = Rect {
        x: 0,
        y: 500,
        width: 200,
        height: 20,
    };
    const INSIDE: Rect = Rect {
        x: 0,
        y: 10,
        width: 200,
        height: 20,
    };

    fn climb_peer(parent: &'static str, role: u32, state: u64) -> ClimbPeer {
        ClimbPeer {
            parent,
            role,
            state,
            extents: VIEWPORT,
            extents_error: false,
            state_reads: Default::default(),
            state_error: false,
        }
    }

    /// Serve `peers` and return a provider connected to them.
    fn climb_provider(peers: Vec<(&'static str, ClimbPeer)>) -> (Connection, LinuxProvider) {
        let (server_socket, client_socket) =
            std::os::unix::net::UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            let mut builder =
                zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
                    .server(zbus::Guid::generate())
                    .expect("server GUID")
                    .p2p()
                    .serve_at(APP_ROOT_PATH, ClimbApplication)
                    .expect("application interface");
            for (path, peer) in peers {
                let component = ClimbComponent {
                    extents: peer.extents,
                    extents_error: peer.extents_error,
                };
                builder = builder
                    .serve_at(path, peer)
                    .expect("accessible interface")
                    .serve_at(path, component)
                    .expect("component interface");
            }
            builder.build().expect("server connection")
        });
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
            .p2p()
            .build()
            .expect("client connection");
        let server = server.join().expect("server thread");
        let provider = LinuxProvider {
            a11y_bus: Mutex::new(connection),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        };
        (server, provider)
    }

    fn climb_ref(path: &str) -> AccessibleRef {
        AccessibleRef {
            bus_name: "org.test.Climb".into(),
            path: path.into(),
        }
    }

    /// `VISIBLE` without `SHOWING`, settled by the climb from `/item`.
    fn climb_reason(provider: &LinuxProvider, bounds: Result<Option<Rect>>) -> HiddenReason {
        provider.ancestor_hidden_reason(&climb_ref("/item"), &bounds, &AncestorMemo::default())
    }

    /// Geometry alone is not "scrolled out": an object beyond a drawn
    /// container that does not scroll is `NotShowing`. The same layout
    /// under a scroll pane is `ScrolledOut`, whether the scroll pane is the
    /// drawn ancestor or one the climb passes through on the way to it.
    #[test]
    fn scrolled_out_needs_a_scrolling_container_on_the_climb() {
        let (_server, provider) = climb_provider(vec![
            ("/item", climb_peer("/panel", 43, ATSPI_VISIBLE)),
            (
                "/panel",
                climb_peer("/org/a11y/atspi/null", ROLE_FILLER, CLIMB_DRAWN),
            ),
        ]);
        assert_eq!(
            climb_reason(&provider, Ok(Some(BELOW))),
            HiddenReason::NotShowing
        );

        let (_server, provider) = climb_provider(vec![
            ("/item", climb_peer("/pane", 43, ATSPI_VISIBLE)),
            (
                "/pane",
                climb_peer("/org/a11y/atspi/null", ROLE_SCROLL_PANE, CLIMB_DRAWN),
            ),
        ]);
        assert_eq!(
            climb_reason(&provider, Ok(Some(BELOW))),
            HiddenReason::ScrolledOut
        );
        // Inside the viewport, something else hides it.
        assert_eq!(
            climb_reason(&provider, Ok(Some(INSIDE))),
            HiddenReason::NotShowing
        );
        // No bounds to compare.
        assert_eq!(climb_reason(&provider, Ok(None)), HiddenReason::NotShowing);

        let (_server, provider) = climb_provider(vec![
            ("/item", climb_peer("/pane", 43, ATSPI_VISIBLE)),
            (
                "/pane",
                climb_peer("/panel", ROLE_SCROLL_PANE, ATSPI_VISIBLE),
            ),
            (
                "/panel",
                climb_peer("/org/a11y/atspi/null", ROLE_FILLER, CLIMB_DRAWN),
            ),
        ]);
        assert_eq!(
            climb_reason(&provider, Ok(Some(BELOW))),
            HiddenReason::ScrolledOut
        );
    }

    /// A read that fails on the climb, the object's own bounds included, is
    /// `Unknown`, never a guessed `NotShowing`.
    #[test]
    fn a_failed_read_on_the_climb_is_unknown() {
        let mut pane = climb_peer("/org/a11y/atspi/null", ROLE_SCROLL_PANE, CLIMB_DRAWN);
        pane.extents_error = true;
        let (_server, provider) = climb_provider(vec![
            ("/item", climb_peer("/pane", 43, ATSPI_VISIBLE)),
            ("/pane", pane),
        ]);
        assert_eq!(
            climb_reason(&provider, Ok(Some(BELOW))),
            HiddenReason::Unknown
        );

        let (_server, provider) = climb_provider(vec![
            ("/item", climb_peer("/pane", 43, ATSPI_VISIBLE)),
            (
                "/pane",
                climb_peer("/org/a11y/atspi/null", ROLE_SCROLL_PANE, CLIMB_DRAWN),
            ),
        ]);
        let unreadable = Err(Error::platform(-1, "GetExtents failed"));
        assert_eq!(climb_reason(&provider, unreadable), HiddenReason::Unknown);

        // A parent that is not served at all fails its reads.
        let (_server, provider) =
            climb_provider(vec![("/item", climb_peer("/missing", 43, ATSPI_VISIBLE))]);
        assert_eq!(
            climb_reason(&provider, Ok(Some(BELOW))),
            HiddenReason::Unknown
        );
    }

    /// A minimized frame on the climb answers before any geometry.
    #[test]
    fn a_minimized_frame_on_the_climb_is_window_minimized() {
        let (_server, provider) = climb_provider(vec![
            ("/item", climb_peer("/frame", 43, ATSPI_VISIBLE)),
            (
                "/frame",
                climb_peer("/org/a11y/atspi/null", 23, ATSPI_VISIBLE | ATSPI_ICONIFIED),
            ),
        ]);
        assert_eq!(
            climb_reason(&provider, Ok(Some(BELOW))),
            HiddenReason::WindowMinimized
        );
    }

    /// Qt clears `VISIBLE` on an item-view row outside the viewport: under
    /// a drawn list, beyond its extents, that is `ScrolledOut`. A widget
    /// hidden by a non-scrolling container (an inactive tab page) stays
    /// `NotShowing`, and so does one with no bounds at all.
    #[test]
    fn a_hidden_row_beyond_its_list_is_scrolled_out() {
        let (_server, provider) = climb_provider(vec![
            ("/row", climb_peer("/list", 32, 0)),
            (
                "/list",
                climb_peer("/org/a11y/atspi/null", ROLE_LIST, CLIMB_DRAWN),
            ),
            ("/page", climb_peer("/tabs", 43, 0)),
            (
                "/tabs",
                climb_peer("/org/a11y/atspi/null", ROLE_LAYERED_PANE, CLIMB_DRAWN),
            ),
        ]);
        let memo = AncestorMemo::default();
        let reason =
            |path, bounds| provider.item_view_hidden_reason(&climb_ref(path), &bounds, &memo);
        assert_eq!(reason("/row", Ok(Some(BELOW))), HiddenReason::ScrolledOut);
        assert_eq!(reason("/row", Ok(Some(INSIDE))), HiddenReason::NotShowing);
        assert_eq!(reason("/page", Ok(Some(BELOW))), HiddenReason::NotShowing);
        assert_eq!(reason("/page", Ok(None)), HiddenReason::NotShowing);
    }

    /// Siblings built in one call read their shared ancestors once.
    #[test]
    fn siblings_share_one_read_of_each_ancestor() {
        let pane = climb_peer("/panel", ROLE_SCROLL_PANE, ATSPI_VISIBLE);
        let panel = climb_peer("/org/a11y/atspi/null", ROLE_FILLER, CLIMB_DRAWN);
        let (pane_reads, panel_reads) = (pane.state_reads.clone(), panel.state_reads.clone());
        let (_server, provider) = climb_provider(vec![
            ("/a", climb_peer("/pane", 43, ATSPI_VISIBLE)),
            ("/b", climb_peer("/pane", 43, ATSPI_VISIBLE)),
            ("/pane", pane),
            ("/panel", panel),
        ]);
        let memo = AncestorMemo::default();
        std::thread::scope(|scope| {
            for path in ["/a", "/b"] {
                let (provider, memo) = (&provider, &memo);
                scope.spawn(move || {
                    assert_eq!(
                        provider.ancestor_hidden_reason(&climb_ref(path), &Ok(Some(BELOW)), memo),
                        HiddenReason::ScrolledOut
                    )
                });
            }
        });
        let reads = |n: &std::sync::Arc<std::sync::atomic::AtomicUsize>| {
            n.load(std::sync::atomic::Ordering::SeqCst)
        };
        assert_eq!((reads(&pane_reads), reads(&panel_reads)), (1, 1));
        assert_eq!(
            provider.ancestor_hidden_reason(
                &climb_ref("/a"),
                &Ok(Some(BELOW)),
                &AncestorMemo::default()
            ),
            HiddenReason::ScrolledOut
        );
        assert_eq!((reads(&pane_reads), reads(&panel_reads)), (2, 2));
    }

    #[test]
    fn scrolling_container_roles_are_the_ones_that_scroll() {
        for role in [31, 49, 55, 65, 66, 68, 98] {
            assert!(is_scrolling_container_role(role), "{role}");
        }
        // Filler, panel, layered pane, page tab, frame.
        for role in [20, 39, 30, 37, 23] {
            assert!(!is_scrolling_container_role(role), "{role}");
        }
    }

    /// An element whose own `GetState` fails reads `unknown`. Its zero bits
    /// would otherwise say `not_showing`, and a list row lying outside its
    /// list would then be refined into `scrolled_out`: two guesses.
    #[test]
    fn a_failed_state_read_is_unknown_and_never_refined() {
        let mut row = climb_peer("/list", 32, 0);
        row.state_error = true;
        row.extents = (0, 500, 200, 20);
        let (_server, provider) = climb_provider(vec![
            ("/row", row),
            (
                "/list",
                climb_peer("/org/a11y/atspi/null", ROLE_LIST, CLIMB_DRAWN),
            ),
        ]);
        let data = provider.build_element_data(&climb_ref("/row"), None);
        assert!(!data.states.visible);
        assert_eq!(data.states.hidden_reason, Some(HiddenReason::Unknown));
    }

    /// The control: the same row with a readable state set is scrolled out,
    /// and a hidden cell-less widget in the same place is not.
    #[test]
    fn only_an_item_cell_beyond_its_list_is_scrolled_out() {
        let mut row = climb_peer("/list", 32, 0);
        row.extents = (0, 500, 200, 20);
        let mut widget = climb_peer("/list", 43, 0);
        widget.extents = (0, 500, 200, 20);
        let (_server, provider) = climb_provider(vec![
            ("/row", row),
            ("/widget", widget),
            (
                "/list",
                climb_peer("/org/a11y/atspi/null", ROLE_LIST, CLIMB_DRAWN),
            ),
        ]);
        let reason = |path| {
            provider
                .build_element_data(&climb_ref(path), None)
                .states
                .hidden_reason
        };
        assert_eq!(reason("/row"), Some(HiddenReason::ScrolledOut));
        assert_eq!(reason("/widget"), Some(HiddenReason::NotShowing));
    }
}
