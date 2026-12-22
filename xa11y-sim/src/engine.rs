//! A virtual clock and the two resources that decide native query latency:
//! the client's worker threads and the application's one accessibility thread.
//!
//! A call waits for a worker (unless it is asynchronous), travels to the
//! application, waits its turn there, is served, and travels back. Its worker
//! is held throughout, as a blocking D-Bus, Mach or COM call holds a rayon
//! thread. Nothing sleeps: a 1 s query simulates in milliseconds, and the
//! same inputs always give the same result.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::future::Future;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

/// Whether a call blocks a worker thread or is multiplexed on one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Worker,
    Async,
}

/// Lets an ordered search drop work that can no longer affect the answer.
/// Like rayon's `find_map_first`, it is consulted only before an item starts;
/// once the item has made a call it runs to completion.
#[derive(Clone, Default)]
pub struct Skip(Option<Rc<SkipState>>);

struct SkipState {
    obsolete: Box<dyn Fn() -> bool>,
    started: Cell<bool>,
}

impl Skip {
    pub fn when(obsolete: impl Fn() -> bool + 'static) -> Self {
        Self(Some(Rc::new(SkipState {
            obsolete: Box::new(obsolete),
            started: Cell::new(false),
        })))
    }
    fn obsolete(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| !s.started.get() && (s.obsolete)())
    }
    fn start(&self) {
        if let Some(s) = &self.0 {
            s.started.set(true);
        }
    }
}

enum Action {
    Wake(Waker),
    FreeWorker,
}

struct Timer {
    at: u64,
    seq: u64,
    action: Action,
}

impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Timer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.at, self.seq).cmp(&(other.at, other.seq))
    }
}

#[derive(Default)]
struct Slot {
    granted: Cell<bool>,
    abandoned: Cell<bool>,
    waker: RefCell<Option<Waker>>,
}

struct State {
    now: u64,
    seq: u64,
    timers: BinaryHeap<Reverse<Timer>>,
    server_free: u64,
    idle: usize,
    /// Waiting calls by document rank. Rayon runs its own queue depth first,
    /// so the earliest outstanding node is the best guess at what is next.
    waiting: BTreeMap<(usize, u64), Rc<Slot>>,
    calls: BTreeMap<&'static str, u64>,
    in_flight: usize,
    peak: usize,
    summed: u64,
}

impl State {
    fn at(&mut self, at: u64, action: Action) {
        self.seq += 1;
        self.timers.push(Reverse(Timer {
            at,
            seq: self.seq,
            action,
        }));
    }
    fn free_worker(&mut self) {
        while let Some((_, slot)) = self.waiting.pop_first() {
            if slot.abandoned.get() {
                continue;
            }
            slot.granted.set(true);
            if let Some(waker) = slot.waker.borrow_mut().take() {
                waker.wake();
            }
            return;
        }
        self.idle += 1;
    }
}

/// What one simulated operation cost.
#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub ms: f64,
    pub calls: BTreeMap<&'static str, u64>,
    pub peak_in_flight: usize,
    pub summed_call_ms: f64,
}

impl Usage {
    pub fn total_calls(&self) -> u64 {
        self.calls.values().sum()
    }
}

#[derive(Clone)]
pub struct Sim {
    state: Rc<RefCell<State>>,
    workers: usize,
    latency: u64,
}

fn nanos(us: f64) -> u64 {
    (us * 1000.0).round() as u64
}

impl Sim {
    pub fn new(workers: usize, latency_us: f64) -> Self {
        Self {
            state: Rc::new(RefCell::new(State {
                now: 0,
                seq: 0,
                timers: BinaryHeap::new(),
                server_free: 0,
                idle: workers.max(1),
                waiting: BTreeMap::new(),
                calls: BTreeMap::new(),
                in_flight: 0,
                peak: 0,
                summed: 0,
            })),
            workers: workers.max(1),
            latency: nanos(latency_us),
        }
    }

    pub fn workers(&self) -> usize {
        self.workers
    }

    pub fn now_us(&self) -> f64 {
        self.state.borrow().now as f64 / 1000.0
    }

    /// Resolve after `us` of virtual time, without using any resource.
    pub async fn sleep(&self, us: f64) {
        let at = self.state.borrow().now + nanos(us);
        self.wake_at(at).await;
    }

    /// Make one native call. Returns false if `skip` made it unnecessary
    /// before it began.
    pub async fn call(
        &self,
        op: &'static str,
        service_us: f64,
        rank: usize,
        lane: Lane,
        skip: &Skip,
    ) -> bool {
        if skip.obsolete() {
            return false;
        }
        if lane == Lane::Worker {
            self.acquire(rank).await;
            if skip.obsolete() {
                self.state.borrow_mut().free_worker();
                return false;
            }
        }
        skip.start();
        let done = {
            let mut s = self.state.borrow_mut();
            let sent = s.now;
            let start = (sent + self.latency / 2).max(s.server_free);
            s.server_free = start + nanos(service_us);
            let done = s.server_free + self.latency / 2;
            *s.calls.entry(op).or_default() += 1;
            s.in_flight += 1;
            s.peak = s.peak.max(s.in_flight);
            s.summed += done - sent;
            done
        };
        self.wake_at(done).await;
        let mut s = self.state.borrow_mut();
        s.in_flight -= 1;
        if lane == Lane::Worker {
            // After the reply is handled, so the same thread can go on to its
            // own next call first.
            let now = s.now;
            s.at(now, Action::FreeWorker);
        }
        true
    }

    async fn acquire(&self, rank: usize) {
        let slot = {
            let mut s = self.state.borrow_mut();
            if s.idle > 0 {
                s.idle -= 1;
                return;
            }
            s.seq += 1;
            let key = (rank, s.seq);
            let slot = Rc::new(Slot::default());
            s.waiting.insert(key, Rc::clone(&slot));
            slot
        };
        WaitForSlot(slot).await;
    }

    fn wake_at(&self, at: u64) -> WakeAt {
        WakeAt {
            state: Rc::clone(&self.state),
            at,
            armed: false,
        }
    }

    /// Drive `work` to completion on the virtual clock.
    pub fn run<T>(&self, work: impl Future<Output = T>) -> (T, Usage) {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let flag = Arc::new(Flag(AtomicBool::new(true)));
        let waker = Waker::from(Arc::clone(&flag));
        let mut cx = Context::from_waker(&waker);
        let mut work = pin!(work);
        let value = loop {
            if flag.0.swap(false, Ordering::Relaxed) {
                if let Poll::Ready(value) = work.as_mut().poll(&mut cx) {
                    break value;
                }
                continue;
            }
            let mut s = self.state.borrow_mut();
            let Reverse(timer) = s
                .timers
                .pop()
                .expect("a pending simulation always has a timer outstanding");
            s.now = timer.at;
            match timer.action {
                Action::Wake(waker) => {
                    drop(s);
                    waker.wake();
                }
                Action::FreeWorker => s.free_worker(),
            }
        };
        let s = self.state.borrow();
        let usage = Usage {
            ms: s.now as f64 / 1e6,
            calls: s.calls.clone(),
            peak_in_flight: s.peak,
            summed_call_ms: s.summed as f64 / 1e6,
        };
        (value, usage)
    }
}

struct WakeAt {
    state: Rc<RefCell<State>>,
    at: u64,
    armed: bool,
}

impl Future for WakeAt {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let at = self.at;
        if self.state.borrow().now >= at {
            return Poll::Ready(());
        }
        if !self.armed {
            self.armed = true;
            let waker = cx.waker().clone();
            self.state.borrow_mut().at(at, Action::Wake(waker));
        }
        Poll::Pending
    }
}

struct WaitForSlot(Rc<Slot>);

impl Future for WaitForSlot {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0.granted.get() {
            return Poll::Ready(());
        }
        *self.0.waker.borrow_mut() = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for WaitForSlot {
    fn drop(&mut self) {
        self.0.abandoned.set(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::join_all;

    fn burst(workers: usize, lane: Lane, n: usize) -> Usage {
        let sim = Sim::new(workers, 100.0);
        let calls = (0..n).map(|i| {
            let sim = sim.clone();
            async move { sim.call("x", 50.0, i, lane, &Skip::default()).await }
        });
        sim.run(join_all(calls)).1
    }

    #[test]
    fn a_lone_worker_pays_every_round_trip() {
        assert_eq!(burst(1, Lane::Worker, 10).ms, 1.5);
    }

    #[test]
    fn more_workers_hide_latency_until_the_server_saturates() {
        // Two workers halve it. Beyond latency / service + 1 = 3 the server
        // is the bottleneck and extra workers buy nothing.
        assert!((burst(2, Lane::Worker, 100).ms - 7.5).abs() < 0.1);
        assert!((burst(3, Lane::Worker, 100).ms - 5.1).abs() < 0.1);
        assert_eq!(
            burst(64, Lane::Worker, 100).ms,
            burst(100, Lane::Async, 100).ms
        );
    }

    #[test]
    fn a_worker_is_not_leaked_by_skipped_work() {
        let sim = Sim::new(1, 10.0);
        let hit = Rc::new(Cell::new(false));
        let work = join_all((0..5).map(|i| {
            let (sim, hit) = (sim.clone(), Rc::clone(&hit));
            async move {
                let seen = Rc::clone(&hit);
                let skip = Skip::when(move || i > 0 && seen.get());
                let ran = sim.call("x", 1.0, i, Lane::Worker, &skip).await;
                hit.set(true);
                ran
            }
        }));
        let (ran, usage) = sim.run(work);
        assert_eq!(ran, [true, false, false, false, false]);
        assert_eq!(usage.total_calls(), 1);
    }
}
