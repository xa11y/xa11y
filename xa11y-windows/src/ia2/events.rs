//! Process-scoped focus notifications. Out-of-context callbacks run on the
//! installing thread, including inside PeekMessage. Never enter COM there.
use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, INFINITE, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    MsgWaitForMultipleObjectsEx, PeekMessageW, EVENT_OBJECT_FOCUS, MSG, MWMO_INPUTAVAILABLE,
    OBJID_CLIENT, PM_REMOVE, QS_ALLINPUT, WINEVENT_OUTOFCONTEXT, WM_QUIT,
};
use xa11y_core::{CancelHandle, EventKind, EventParts, EventSender};

#[derive(Clone, Copy)]
struct Focus {
    window: usize,
    id: i32,
    timestamp: Instant,
}

#[derive(Default)]
struct Pending {
    queue: VecDeque<Focus>,
    lost: u64,
}

impl Pending {
    fn push(&mut self, focus: Focus) {
        // Limit the age and number of unresolved native references. Preserve
        // the newest focus, like the subscription's snapshot buffer.
        if self.queue.len() == 32 {
            self.queue.pop_front();
            self.lost += 1;
        }
        self.queue.push_back(focus);
    }
}

thread_local! {
    static PENDING: RefCell<Pending> = RefCell::default();
}

unsafe extern "system" fn on_focus(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    // Positive MSAA child ordinals and CHILDID_SELF can name a different
    // element by the time we read them. Only IA2 unique IDs are resolvable.
    if object == OBJID_CLIENT.0 && child < 0 {
        PENDING.with_borrow_mut(|pending| {
            pending.push(Focus {
                window: hwnd.0 as usize,
                id: child,
                timestamp: Instant::now(),
            })
        });
    }
}

impl Focus {
    fn snapshot(self, state: &mut State, app: Owner) -> Result<ElementData> {
        let hwnd = HWND(self.window as _);
        let event_owner = Owner {
            hwnd: self.window,
            ..app
        };
        event_owner.validate()?;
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
        node.ensure_attached()?;
        let data = state
            .snapshot(node.clone())
            .map_err(|e| node.classify_error(e))?;
        // A removal during the property reads must not publish a replacement.
        node.validate()?;
        Ok(data)
    }
}

fn handle(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

fn pump(
    provider: &Ia2Provider,
    app: &Owner,
    name: &str,
    tx: &EventSender,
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
            return Err(platform("IA2 focus message loop received WM_QUIT"));
        }
        let Some(focus) = PENDING.with_borrow_mut(|p| {
            if p.lost != 0 {
                tx.record_dropped(std::mem::take(&mut p.lost));
            }
            p.queue.pop_front()
        }) else {
            continue;
        };
        // At most one worker request per subscription in flight. Every
        // snapshot goes through normal queue fairness and stall detection.
        let owner = app.clone();
        let target = match provider.call(move |state| focus.snapshot(state, owner)) {
            Ok(data) => Some(data),
            Err(Error::ElementStale { .. }) => None,
            Err(e) => {
                let diagnosis = e
                    .diagnosis()
                    .cloned()
                    .unwrap_or_default()
                    .last_observed(format!(
                        "IA2 focus on pid {}, HWND {}, child {}",
                        app.pid, focus.window, focus.id
                    ));
                return Err(e.diagnose(diagnosis));
            }
        };
        if tx
            .send(
                EventParts {
                    kind: EventKind::FocusChanged,
                    target,
                    app_name: name.to_owned(),
                    app_pid: app.pid,
                    timestamp: focus.timestamp,
                    text_change: None,
                    announcement: None,
                    sequence: 0,
                }
                .into(),
            )
            .is_err()
        {
            return Ok(()); // Receiver closed during lookup.
        }
    }
}

pub(super) fn subscribe(provider: &Ia2Provider, e: &ElementData) -> Result<Subscription> {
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
    let thread = std::thread::Builder::new()
        .name("xa11y-ia2-focus".into())
        .spawn(move || {
            let hook = unsafe {
                SetWinEventHook(
                    EVENT_OBJECT_FOCUS,
                    EVENT_OBJECT_FOCUS,
                    None,
                    Some(on_focus),
                    owner.pid,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook.is_invalid() {
                // A timed-out subscriber has already left.
                let _ = ready.send(Err(platform(format!(
                    "SetWinEventHook failed for IA2 focus on pid {}",
                    owner.pid
                ))));
                return;
            }
            let check = generation(owner.pid).and_then(|g| {
                if g == owner.generation {
                    Ok(())
                } else {
                    Err(stale())
                }
            });
            let live = check.is_ok();
            if ready.send(check).is_ok() && live {
                if let Err(e) = pump(&provider, &owner, &name, &tx, &stop, &process) {
                    eprintln!("xa11y: IA2 focus source disconnected: {e}");
                    tx.fail(e);
                }
            }
            if !unsafe { UnhookWinEvent(hook) }.as_bool() {
                eprintln!(
                    "xa11y: UnhookWinEvent failed for IA2 focus on pid {}",
                    owner.pid
                );
            }
        })
        .map_err(|e| platform(format!("start IA2 focus thread: {e}")))?;
    let cancel = CancelHandle::new(move || {
        if let Err(e) = unsafe { SetEvent(handle(&signal)) } {
            eprintln!("xa11y: stopping IA2 focus hook: {e}");
            return;
        }
        if thread.join().is_err() {
            eprintln!("xa11y: IA2 focus thread panicked");
        }
    });
    started
        .recv_timeout(CALL_TIMEOUT)
        .map_err(|e| platform(format!("start IA2 focus hook: {e}")))??;
    Ok(Subscription::new(rx, cancel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_keeps_only_recent_unique_ids_and_counts_loss() {
        let notify = |object, id| unsafe {
            on_focus(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_FOCUS,
                HWND::default(),
                object,
                id,
                0,
                0,
            );
        };
        for id in 0..100 {
            notify(OBJID_CLIENT.0, -id);
            notify(OBJID_CLIENT.0, id);
            notify(0, -id);
        }
        let pending = PENDING.take();
        assert_eq!(pending.lost, 67);
        assert_eq!(pending.queue.len(), 32);
        assert_eq!(pending.queue.front().unwrap().id, -68);
        assert_eq!(pending.queue.back().unwrap().id, -99);
    }
}
