//! Process-scoped MSAA and IA2 WinEvents. Out-of-context callbacks run on
//! the installing thread, including inside PeekMessage. Never enter COM there.
use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, INFINITE, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;
use xa11y_core::{
    AnnouncementOrigin, AnnouncementParts, CancelHandle, EventKind, EventParts, EventSender,
    StateFlag, StateSet, TextChangeKind, TextChangeParts,
};

// AccessibleEventID.idl. Windows exposes the MSAA IDs but not the IA2 extension.
const IA2_EVENT_TABLE_MODEL_CHANGED: u32 = 0x116;
const IA2_EVENT_TEXT_CARET_MOVED: u32 = 0x11b;
const IA2_EVENT_TEXT_CHANGED: u32 = 0x11c;
const IA2_EVENT_TEXT_INSERTED: u32 = 0x11e;
const IA2_EVENT_TEXT_REMOVED: u32 = 0x11f;
const IA2_EVENT_TEXT_UPDATED: u32 = 0x120;
const IA2_EVENT_TEXT_SELECTION_CHANGED: u32 = 0x121;

const WINDOW_EVENTS: &[&str] = &[
    "window_opened",
    "window_closed",
    "window_activated",
    "window_deactivated",
];
const ACTIVATION: &[&str] = &["window_activated", "window_deactivated"];

// Register only requested signals. In particular, a flood of state changes
// must not consume queue space on a focus-only subscription.
const ROUTES: &[(u32, &[&str])] = &[
    (EVENT_OBJECT_FOCUS, &["focus_changed"]),
    (EVENT_OBJECT_NAMECHANGE, &["name_changed"]),
    (EVENT_OBJECT_VALUECHANGE, &["value_changed"]),
    (EVENT_OBJECT_STATECHANGE, &["state_changed"]),
    (EVENT_OBJECT_REORDER, &["structure_changed"]),
    (IA2_EVENT_TABLE_MODEL_CHANGED, &["structure_changed"]),
    (EVENT_OBJECT_SELECTION, &["selection_changed"]),
    (EVENT_OBJECT_SELECTIONADD, &["selection_changed"]),
    (EVENT_OBJECT_SELECTIONREMOVE, &["selection_changed"]),
    (EVENT_OBJECT_SELECTIONWITHIN, &["selection_changed"]),
    (EVENT_SYSTEM_MENUPOPUPSTART, &["menu_opened"]),
    (EVENT_SYSTEM_MENUPOPUPEND, &["menu_closed"]),
    (EVENT_SYSTEM_MENUSTART, &["menu_opened"]),
    (EVENT_SYSTEM_MENUEND, &["menu_closed"]),
    (EVENT_OBJECT_LIVEREGIONCHANGED, &["announcement"]),
    (EVENT_SYSTEM_ALERT, &["announcement"]),
    (IA2_EVENT_TEXT_INSERTED, &["text_changed"]),
    (IA2_EVENT_TEXT_REMOVED, &["text_changed"]),
    (IA2_EVENT_TEXT_CHANGED, &["text_changed"]),
    (IA2_EVENT_TEXT_UPDATED, &["text_changed"]),
    (
        EVENT_OBJECT_TEXTSELECTIONCHANGED,
        &["text_selection_changed"],
    ),
    (IA2_EVENT_TEXT_CARET_MOVED, &["text_selection_changed"]),
    (
        IA2_EVENT_TEXT_SELECTION_CHANGED,
        &["text_selection_changed"],
    ),
    (EVENT_OBJECT_SHOW, WINDOW_EVENTS),
    (EVENT_OBJECT_HIDE, WINDOW_EVENTS),
    (EVENT_OBJECT_DESTROY, WINDOW_EVENTS),
    (EVENT_SYSTEM_FOREGROUND, ACTIVATION),
];

#[derive(Clone, Copy)]
struct Signal {
    event: u32,
    window: usize,
    id: i32,
    timestamp: Instant,
}

#[derive(Default)]
struct Pending {
    queue: VecDeque<Signal>,
    lost: u64,
}

impl Pending {
    fn push(&mut self, signal: Signal) {
        if self.queue.len() == 256 {
            self.queue.pop_front();
            self.lost += 1;
        }
        self.queue.push_back(signal);
    }
}

thread_local! {
    static PENDING: RefCell<Pending> = RefCell::default();
}

unsafe extern "system" fn on_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    let client = object == OBJID_CLIENT.0 && child < 0;
    match event {
        EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY
            if object != OBJID_WINDOW.0 || child != 0 =>
        {
            return
        }
        EVENT_OBJECT_SHOW
        | EVENT_OBJECT_HIDE
        | EVENT_OBJECT_DESTROY
        | EVENT_SYSTEM_FOREGROUND
        | EVENT_SYSTEM_ALERT
        | EVENT_SYSTEM_MENUSTART
        | EVENT_SYSTEM_MENUEND
        | EVENT_SYSTEM_MENUPOPUPSTART
        | EVENT_SYSTEM_MENUPOPUPEND => {}
        _ if !client => return,
        _ => {}
    }
    PENDING.with_borrow_mut(|pending| {
        pending.push(Signal {
            event,
            window: hwnd.0 as usize,
            // Neither an MSAA ordinal nor CHILDID_SELF is a stable IA2 reference.
            id: if client { child } else { 0 },
            timestamp: Instant::now(),
        })
    });
}

impl Signal {
    fn resolve(
        self,
        state: &mut State,
        app: Owner,
        prior: Option<u64>,
    ) -> Result<Option<(ElementData, Option<StateSet>)>> {
        let hwnd = HWND(self.window as _);
        Owner {
            hwnd: self.window,
            ..app
        }
        .validate()?;
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        let owner = Owner {
            hwnd: root.0 as usize,
            ..app
        };
        owner.validate()?;
        let mut raw = std::ptr::null_mut();
        unsafe {
            AccessibleObjectFromWindow(hwnd, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut raw)
        }
        .map_err(native)?;
        if raw.is_null() {
            return Err(stale());
        }
        let client = unsafe { IAccessible::from_raw(raw) };
        let child = root_child(&client, self.id)?;
        let node = Node::new(child, 0, owner, 0)?;
        if node.identity != Some((self.id, self.window)) {
            return Err(stale());
        }
        if matches!(
            self.event,
            IA2_EVENT_TEXT_CHANGED
                | IA2_EVENT_TEXT_INSERTED
                | IA2_EVENT_TEXT_REMOVED
                | IA2_EVENT_TEXT_UPDATED
        ) {
            // Browser hypertext includes the document and container ancestors.
            // A non-editable parent gaining a child is not a text edit.
            let a = node.ia2.as_ref().ok_or_else(stale)?;
            let mut bits = 0;
            unsafe {
                (a.vtable().states)(a.as_raw(), &mut bits)
                    .ok()
                    .map_err(native)?;
            }
            if bits & 8 == 0 {
                return Ok(None);
            }
        }
        // A document can itself be the event HWND's client root. Its parent
        // lives across the HWND boundary and need not enumerate it as a child.
        // Prove root identity against the current client in that case.
        let current = node
            .ia2
            .as_ref()
            .ok_or_else(stale)?
            .cast::<IUnknown>()
            .map_err(native)?;
        let root_identity = query(&client)?
            .map(|a| a.cast::<IUnknown>().map_err(native))
            .transpose()?;
        if root_identity.as_ref() != Some(&current) {
            node.ensure_attached()?;
        }
        // Item selection WinEvents name an item. The shared contract names
        // its container. SELECTIONWITHIN already names that container.
        if matches!(
            self.event,
            EVENT_OBJECT_SELECTION | EVENT_OBJECT_SELECTIONADD | EVENT_OBJECT_SELECTIONREMOVE
        ) {
            let parent = node.native_parent.clone().ok_or_else(stale)?;
            let parent = Node::new(parent, 0, node.owner.clone(), 0)?;
            if parent.identity.is_none() {
                return Err(stale());
            }
            return Ok(Some((state.snapshot(parent)?, None)));
        }
        let previous = match prior.and_then(|handle| state.entries.get(&handle)) {
            Some(Entry::Node(old))
                if old.identity == node.identity
                    && old
                        .ia2
                        .as_ref()
                        .ok_or_else(stale)?
                        .cast::<IUnknown>()
                        .map_err(native)?
                        == current =>
            {
                old.observed.clone()
            }
            _ => None,
        };
        let data = state
            .snapshot(node.clone())
            .map_err(|e| node.classify_error(e))?;
        node.validate()?;
        Ok(Some((data, previous)))
    }
}

fn changes(old: &StateSet, new: &StateSet) -> Vec<EventKind> {
    use StateFlag::*;
    let mut result = Vec::new();
    let mut compare = |flag, a, b| {
        if a != b {
            result.push(EventKind::StateChanged { flag, value: b });
        }
    };
    compare(Enabled, old.enabled, new.enabled);
    compare(Visible, old.visible, new.visible);
    compare(Focused, old.focused, new.focused);
    compare(Selected, old.selected, new.selected);
    compare(Editable, old.editable, new.editable);
    compare(Focusable, old.focusable, new.focusable);
    compare(Modal, old.modal, new.modal);
    compare(Required, old.required, new.required);
    compare(Busy, old.busy, new.busy);
    if let (Some(a), Some(b)) = (old.expanded, new.expanded) {
        compare(Expanded, a, b);
    }
    let checked = |state: &StateSet| match state.checked {
        Some(Toggled::On) => Some(true),
        Some(Toggled::Off) => Some(false),
        _ => None,
    };
    if let (Some(a), Some(b)) = (checked(old), checked(new)) {
        compare(Checked, a, b);
    }
    result
}

struct Stream {
    app: Owner,
    name: String,
    tx: EventSender,
    // Handles are plain numbers. COM references stay in the worker's cache.
    observed: HashMap<(i32, usize), u64>,
    windows: HashMap<usize, ElementData>,
    active: Option<usize>,
}

impl Stream {
    fn emit(&self, signal: Signal, kind: EventKind, target: Option<ElementData>) {
        let announcement = if kind == EventKind::Announcement {
            let alert = signal.event == EVENT_SYSTEM_ALERT;
            Some(
                AnnouncementParts {
                    origin: if alert {
                        AnnouncementOrigin::Alert
                    } else {
                        AnnouncementOrigin::LiveRegion
                    },
                    text: None,
                    politeness: if alert {
                        Some(xa11y_core::Politeness::Assertive)
                    } else {
                        target
                            .as_ref()
                            .and_then(|t| t.live_region.as_ref())
                            .and_then(|r| r.politeness)
                    },
                    platform_priority: None,
                    activity_id: None,
                }
                .into(),
            )
        } else {
            None
        };
        // The queued event carries the direction. A later get_newText or
        // get_oldText could already describe a different edit.
        let text_change = match signal.event {
            IA2_EVENT_TEXT_INSERTED => Some(TextChangeKind::Inserted),
            IA2_EVENT_TEXT_REMOVED => Some(TextChangeKind::Deleted),
            _ => None,
        }
        .map(|kind| {
            TextChangeParts {
                kind,
                text: None,
                range: None,
            }
            .into()
        });
        // send fails only when the receiver has closed during a lookup.
        let _ = self.tx.send(
            EventParts {
                kind,
                target,
                app_name: self.name.clone(),
                app_pid: self.app.pid,
                timestamp: signal.timestamp,
                text_change,
                announcement,
                sequence: 0,
            }
            .into(),
        );
    }

    fn dispatch(&mut self, provider: &Ia2Provider, signal: Signal) -> Result<()> {
        use EventKind::*;
        let event = signal.event;
        if matches!(
            event,
            EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY | EVENT_SYSTEM_FOREGROUND
        ) {
            return self.window_event(provider, signal);
        }
        let key = (signal.id, signal.window);
        let prior = self.observed.get(&key).copied();
        let owner = self.app.clone();
        let (target, previous) = if signal.id == 0 {
            (None, None)
        } else {
            match provider.call(move |state| signal.resolve(state, owner, prior)) {
                Ok(None) => return Ok(()),
                Ok(Some((data, previous))) => (Some(data), previous),
                Err(Error::ElementStale { .. }) => (None, None),
                Err(e) => {
                    let diagnosis =
                        e.diagnosis()
                            .cloned()
                            .unwrap_or_default()
                            .last_observed(format!(
                                "IA2 event {event:#x} on pid {}, HWND {}, child {}",
                                self.app.pid, signal.window, signal.id
                            ));
                    return Err(e.diagnose(diagnosis));
                }
            }
        };
        let kind = match event {
            EVENT_OBJECT_FOCUS => FocusChanged,
            EVENT_OBJECT_NAMECHANGE => NameChanged,
            EVENT_OBJECT_VALUECHANGE => ValueChanged,
            EVENT_OBJECT_REORDER | IA2_EVENT_TABLE_MODEL_CHANGED => StructureChanged,
            EVENT_OBJECT_SELECTION
            | EVENT_OBJECT_SELECTIONADD
            | EVENT_OBJECT_SELECTIONREMOVE
            | EVENT_OBJECT_SELECTIONWITHIN => SelectionChanged,
            EVENT_SYSTEM_MENUSTART | EVENT_SYSTEM_MENUPOPUPSTART => MenuOpened,
            EVENT_SYSTEM_MENUEND | EVENT_SYSTEM_MENUPOPUPEND => MenuClosed,
            EVENT_SYSTEM_ALERT | EVENT_OBJECT_LIVEREGIONCHANGED => Announcement,
            EVENT_OBJECT_TEXTSELECTIONCHANGED
            | IA2_EVENT_TEXT_CARET_MOVED
            | IA2_EVENT_TEXT_SELECTION_CHANGED => TextSelectionChanged,
            IA2_EVENT_TEXT_CHANGED
            | IA2_EVENT_TEXT_INSERTED
            | IA2_EVENT_TEXT_REMOVED
            | IA2_EVENT_TEXT_UPDATED => {
                // Chrome also reports hypertext changes on non-editable ancestors.
                if target.as_ref().is_some_and(|t| !t.states.editable) {
                    return Ok(());
                }
                TextChanged
            }
            EVENT_OBJECT_STATECHANGE => {
                if let Some(ref current) = target {
                    if self.observed.len() >= MAX_CACHED_ELEMENTS {
                        self.observed.clear();
                    }
                    self.observed.insert(key, current.handle);
                    if let Some(old) = previous {
                        for change in changes(&old, &current.states) {
                            self.emit(signal, change, target.clone());
                        }
                    }
                } else {
                    self.observed.remove(&key);
                }
                return Ok(());
            }
            _ => return Err(platform(format!("unmapped IA2 event {event:#x}"))),
        };
        self.emit(signal, kind, target);
        Ok(())
    }

    fn window_event(&mut self, provider: &Ia2Provider, signal: Signal) -> Result<()> {
        use EventKind::*;
        let window = signal.window;
        if matches!(signal.event, EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY) {
            if let Some(target) = self.windows.remove(&window) {
                if self.active == Some(window) {
                    self.active = None;
                    self.emit(signal, WindowDeactivated, Some(target.clone()));
                }
                self.emit(signal, WindowClosed, Some(target));
            }
            return Ok(());
        }
        if signal.event == EVENT_OBJECT_SHOW && self.windows.contains_key(&window) {
            return Ok(());
        }
        let hwnd = HWND(window as _);
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        let ours = pid == self.app.pid
            && unsafe { GetAncestor(hwnd, GA_ROOT) } == hwnd
            && unsafe { IsWindowVisible(hwnd) }.as_bool();
        // A foreground transition to another process ends our active window.
        // Never query the contents of a foreign window.
        let foreground = signal.event == EVENT_SYSTEM_FOREGROUND;
        if foreground && self.active != Some(window) {
            if let Some(old) = self.active.take() {
                self.emit(signal, WindowDeactivated, self.windows.get(&old).cloned());
            }
        }
        if !ours {
            return Ok(());
        }
        let owner = Owner {
            hwnd: window,
            ..self.app
        };
        let target = match provider.call(move |state| state.synthetic(owner, false)) {
            Ok(data) => data,
            Err(Error::ElementStale { .. } | Error::Unsupported { .. }) => return Ok(()),
            Err(e) => return Err(e),
        };
        if self.windows.insert(window, target.clone()).is_none() {
            self.emit(signal, WindowOpened, Some(target.clone()));
        }
        if foreground && self.active != Some(window) {
            self.active = Some(window);
            self.emit(signal, WindowActivated, Some(target));
        }
        Ok(())
    }

    fn seed(&mut self, provider: &Ia2Provider, windows: bool, states: bool) -> Result<()> {
        let app = self.app.clone();
        let (observed, initial) = provider.call(move |s| {
            if generation(app.pid)? != app.generation {
                return Err(stale());
            }
            let mut observed = HashMap::<_, u64>::new();
            if states {
                for (&handle, entry) in s.entries.iter() {
                    if let Entry::Node(node) = entry {
                        if node.owner.pid == app.pid && node.owner.generation == app.generation {
                            if let Some(key) = node.identity {
                                let latest = observed.entry(key).or_default();
                                *latest = (*latest).max(handle);
                            }
                        }
                    }
                }
            }
            let mut initial = HashMap::new();
            if windows {
                for owner in s.windows(Some(app.pid))? {
                    s.check_deadline()?;
                    let hwnd = owner.hwnd;
                    match s.synthetic(owner, false) {
                        Ok(data) => {
                            initial.insert(hwnd, data);
                        }
                        // A transient helper window without IA2 has no window identity.
                        Err(Error::ElementStale { .. } | Error::Unsupported { .. }) => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok((observed, initial))
        })?;
        self.observed = observed;
        self.active = initial
            .iter()
            .find_map(|(&hwnd, data)| data.states.active.then_some(hwnd));
        self.windows = initial;
        Ok(())
    }
}

struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    fn install(pid: u32, ids: &[u32]) -> Result<Self> {
        let mut hooks = Self(Vec::new());
        for &id in ids {
            // Foreground is the only global signal: otherwise switching away
            // from the selected process would never reach us.
            let scope = if id == EVENT_SYSTEM_FOREGROUND {
                0
            } else {
                pid
            };
            let hook = unsafe {
                SetWinEventHook(
                    id,
                    id,
                    None,
                    Some(on_event),
                    scope,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook.is_invalid() {
                return Err(platform(format!(
                    "SetWinEventHook failed for event {id:#x} on pid {pid}"
                )));
            }
            hooks.0.push(hook);
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        // Windows requires the installing thread to remove each hook, also
        // when registration fails partway through the plan.
        for hook in self.0.drain(..) {
            if !unsafe { UnhookWinEvent(hook) }.as_bool() {
                eprintln!("xa11y: UnhookWinEvent failed for IA2 hook {hook:?}");
            }
        }
    }
}

fn handle(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

fn pump(
    provider: &Ia2Provider,
    stream: &mut Stream,
    stop: &OwnedHandle,
    process: &OwnedHandle,
) -> Result<()> {
    let handles = [handle(stop), handle(process)];
    loop {
        let timeout = PENDING.with_borrow(|p| if p.queue.is_empty() { INFINITE } else { 0 });
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if wait == WAIT_FAILED {
            return Err(native(windows::core::Error::from_thread()));
        }
        if wait == WAIT_OBJECT_0 || wait.0 == WAIT_OBJECT_0.0 + 1 {
            return Ok(());
        }
        let mut msg = MSG::default();
        if unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool()
            && msg.message == WM_QUIT
        {
            return Err(platform("IA2 event message loop received WM_QUIT"));
        }
        let Some(signal) = PENDING.with_borrow_mut(|p| {
            if p.lost != 0 {
                stream.tx.record_dropped(std::mem::take(&mut p.lost));
            }
            p.queue.pop_front()
        }) else {
            continue;
        };
        // At most one queued worker request at a time per subscription.
        stream.dispatch(provider, signal)?;
    }
}

pub(super) fn subscribe(
    provider: &Ia2Provider,
    e: &ElementData,
    kinds: Option<&[&str]>,
) -> Result<Subscription> {
    let element = e.clone();
    let owner = provider.call(move |s| match s.get(&element)? {
        Entry::App(owner) => Ok(owner),
        _ => Err(unsupported(
            &element,
            "IA2 subscriptions require an application",
        )),
    })?;
    let name = e.name.clone().unwrap_or_default();
    let provider = Ia2Provider {
        worker: provider.worker.clone(),
    };
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, owner.pid) }.map_err(native)?;
    let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
    let stop = unsafe { CreateEventW(None, true, false, None) }.map_err(native)?;
    let stop = Arc::new(unsafe { OwnedHandle::from_raw_handle(stop.0) });
    let signal = stop.clone();
    let (tx, rx) = xa11y_core::event_channel();
    let (ready, started) = mpsc::sync_channel(1);
    let wants =
        |group: &[&str]| kinds.is_none_or(|names| names.iter().any(|name| group.contains(name)));
    let ids: Vec<u32> = ROUTES
        .iter()
        .filter(|(_, group)| wants(group))
        .map(|&(id, _)| id)
        .collect();
    let windows = wants(WINDOW_EVENTS);
    let states = wants(&["state_changed"]);
    let thread = std::thread::Builder::new()
        .name("xa11y-ia2-events".into())
        .spawn(move || {
            let mut stream = Stream {
                app: owner,
                name,
                tx,
                observed: HashMap::new(),
                windows: HashMap::new(),
                active: None,
            };
            let setup = Hooks::install(stream.app.pid, &ids).and_then(|hooks| {
                stream.seed(&provider, windows, states)?;
                Ok(hooks)
            });
            let _hooks = match setup {
                Err(e) => {
                    // A subscriber that timed out has already left.
                    let _ = ready.send(Err(e));
                    return;
                }
                Ok(hooks) => hooks,
            };
            if ready.send(Ok(())).is_err() {
                return;
            }
            if let Err(e) = pump(&provider, &mut stream, &stop, &process) {
                eprintln!("xa11y: IA2 event source disconnected: {e}");
                stream.tx.fail(e);
            }
        })
        .map_err(|e| platform(format!("start IA2 event thread: {e}")))?;
    let cancel = CancelHandle::new(move || {
        if let Err(e) = unsafe { SetEvent(handle(&signal)) } {
            eprintln!("xa11y: stopping IA2 event hook: {e}");
            return;
        }
        if thread.join().is_err() {
            eprintln!("xa11y: IA2 event thread panicked");
        }
    });
    started
        .recv_timeout(CALL_TIMEOUT)
        .map_err(|e| platform(format!("start IA2 event hook: {e}")))??;
    Ok(Subscription::new(rx, cancel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shared_kind_has_a_native_hook() {
        for name in xa11y_core::event_provider::event_kind_names() {
            assert!(
                ROUTES.iter().any(|(_, kinds)| kinds.contains(name)),
                "{name}"
            );
        }
        let mut unique = std::collections::HashSet::new();
        for &(id, _) in ROUTES {
            assert!(unique.insert(id), "duplicate registration for {id:#x}");
        }
    }

    #[test]
    fn state_notifications_require_an_observed_boolean_transition() {
        let mut before = StateSet::default();
        before.checked = Some(Toggled::Mixed);
        let mut after = before.clone();
        after.checked = Some(Toggled::On);
        after.expanded = Some(true);
        assert!(changes(&before, &after).is_empty());
        before.checked = Some(Toggled::Off);
        assert_eq!(
            changes(&before, &after),
            vec![EventKind::StateChanged {
                flag: StateFlag::Checked,
                value: true,
            }]
        );
        assert!(changes(&after, &after).is_empty());
    }

    #[test]
    fn a_gone_window_delivers_focus_without_substituting_another_element() {
        let provider = Ia2Provider::new().expect("initialize IA2");
        let (tx, rx) = xa11y_core::event_channel();
        let mut stream = Stream {
            app: Owner {
                hwnd: 0,
                pid: std::process::id(),
                generation: 0,
            },
            name: "gone".into(),
            tx,
            observed: HashMap::new(),
            windows: HashMap::new(),
            active: None,
        };
        let signal = Signal {
            event: EVENT_OBJECT_FOCUS,
            window: 0,
            id: -1,
            timestamp: Instant::now(),
        };
        stream
            .dispatch(&provider, signal)
            .expect("a stale lookup is not a source failure");
        let event = rx.try_recv().expect("focus event");
        assert_eq!(event.kind, EventKind::FocusChanged);
        assert!(event.target.is_none());
    }

    #[test]
    fn a_burst_keeps_only_recent_unique_ids_and_counts_loss() {
        let notify = |object, id| unsafe {
            on_event(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_FOCUS,
                HWND::default(),
                object,
                id,
                0,
                0,
            );
        };
        for id in 0..300 {
            notify(OBJID_CLIENT.0, -id);
            notify(OBJID_CLIENT.0, id);
            notify(0, -id);
        }
        let pending = PENDING.take();
        assert_eq!(pending.lost, 43);
        assert_eq!(pending.queue.len(), 256);
        assert_eq!(pending.queue.front().unwrap().id, -44);
        assert_eq!(pending.queue.back().unwrap().id, -299);
    }
}
