//! Overlapping native reads across parents.
//!
//! The application answers on one thread, but a blocking call also costs its
//! round trip. With only a few calls in flight the application idles between
//! them, so walks run on a pool sized for waiting and not for computing, and
//! `tree()` and `capture()` read the parents they are about to visit together.

use super::{
    carry_deadline, join_carrying_deadline, role_has_value, AccessibleRef, AncestorMemo,
    LinuxProvider, QueryReads,
};
use rayon::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use xa11y_core::provider::TraversalReader;
use xa11y_core::{Deadline, ElementData, Error, Result, Role};

/// Calls in flight. On Chromium 16 keeps the application busy, and 32 is no
/// faster.
const IN_FLIGHT: usize = 16;
/// Nodes one read-ahead of `tree()` may cover, well inside the handle cache.
const TREE_NODES: usize = 8192;
/// Core refuses a deeper tree (`TREE_DEPTH_LIMIT`).
const TREE_DEPTH: usize = 128;
/// Parents whose children `capture()` reads together, at most.
const CAPTURE_PARENTS: usize = 64;

fn pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(IN_FLIGHT)
            .thread_name(|i| format!("xa11y-atspi-{i}"))
            .build()
            .inspect_err(|e| log::warn!("no AT-SPI read pool, using rayon's own: {e}"))
            .ok()
    })
    .as_ref()
}

/// Whether this thread should hand its walk to [`overlapped`]. False on the
/// pool, and when there is none.
pub(super) fn off_pool() -> bool {
    pool().is_some_and(|pool| pool.current_thread_index().is_none())
}

/// Run `f` where rayon's joins and iterators overlap [`IN_FLIGHT`] calls,
/// whatever the core count, under the caller's deadline.
pub(super) fn overlapped<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    let deadline = Deadline::current();
    match pool() {
        Some(pool) => pool.install(move || Deadline::scope_opt(deadline, f)),
        None => f(),
    }
}

type Children = Result<Vec<ElementData>>;

/// One `tree()` read-ahead, shared by its branches.
struct TreeAhead {
    ready: Mutex<HashMap<u64, Children>>,
    left: AtomicUsize,
    /// A read failed for a reason other than the node being gone. Leave the
    /// rest to the walk, which stops at the first such failure.
    failed: AtomicBool,
}

/// `capture()` visits parents in the order it was given them, so the next
/// ones are known.
#[derive(Default)]
struct CaptureAhead {
    /// Returned nodes not yet asked about, and the levels below each.
    queue: VecDeque<(ElementData, usize)>,
    ready: VecDeque<(u64, Result<Listed>)>,
    parents: usize,
}

/// A parent's snapshots within the budget, and the children beyond it.
struct Listed {
    pid: Option<u32>,
    snapshots: Vec<ElementData>,
    rest: Vec<(AccessibleRef, Option<u32>)>,
}

impl LinuxProvider {
    /// The reader behind `tree()`, a depth-first walk. The first parent it is
    /// asked about brings the subtree below it.
    pub(super) fn tree_ahead(&self) -> TraversalReader<'_> {
        let ready: RefCell<HashMap<u64, Children>> = RefCell::default();
        Box::new(move |parent, levels, _| {
            let known = ready.borrow_mut().remove(&parent.handle);
            let children = match known {
                Some(children) => children,
                None => {
                    let ahead = TreeAhead {
                        ready: Mutex::default(),
                        left: AtomicUsize::new(TREE_NODES),
                        failed: AtomicBool::new(false),
                    };
                    let children = overlapped(|| {
                        // Prime the per-application answer the text reads use.
                        // Unreadable, they take the path every toolkit supports.
                        if let Ok(node) = self.get_cached(parent.handle) {
                            if let Err(e) = self.application_toolkit(&node.bus_name) {
                                log::debug!("toolkit of {} unread: {e}", node.bus_name);
                            }
                        }
                        self.read_tree(parent, levels, &ahead, &[])
                    });
                    let read = ahead.ready.into_inner().unwrap_or_else(|e| e.into_inner());
                    ready.borrow_mut().extend(read);
                    children
                }
            }?;
            Ok((children.len(), Box::new(children.into_iter())))
        })
    }

    /// Read `parent`'s children, and leave their descendants in `ahead`.
    fn read_tree(
        &self,
        parent: &ElementData,
        levels: usize,
        ahead: &TreeAhead,
        ancestors: &[u64],
    ) -> Children {
        let children = self.tree_children(parent).inspect_err(|e| {
            if !matches!(e, Error::ElementStale { .. }) {
                ahead.failed.store(true, Ordering::Relaxed);
            }
        })?;
        if levels <= 1 || ancestors.len() >= TREE_DEPTH {
            return Ok(children);
        }
        let path = [ancestors, &[parent.handle]].concat();
        children
            .par_iter()
            .for_each(carry_deadline(|child: &ElementData| {
                let spend = |left: usize| left.checked_sub(1);
                if ahead.failed.load(Ordering::Relaxed)
                    || path.contains(&child.handle)
                    || ahead
                        .left
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, spend)
                        .is_err()
                {
                    return;
                }
                let below = self.read_tree(child, levels - 1, ahead, &path);
                ahead
                    .ready
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(child.handle, below);
            }));
        Ok(children)
    }

    /// Children projected to the fields a `TreeNode` holds.
    fn tree_children(&self, parent: &ElementData) -> Children {
        let refs = self.element_child_refs(parent, None)?;
        Ok(refs
            .into_par_iter()
            .map(carry_deadline(
                |(node, number): (AccessibleRef, Option<u32>)| {
                    let reads = QueryReads::default();
                    let number = number.unwrap_or_else(|| self.get_role_number(&node).unwrap_or(0));
                    let role = self.resolve_role_with_number(&node, number, &reads);
                    let (name, value) = join_carrying_deadline(
                        || self.get_name(&node).ok().filter(|s| !s.is_empty()),
                        || {
                            if role_has_value(role) {
                                self.query_value(&node, &reads).map(str::to_owned)
                            } else {
                                None
                            }
                        },
                    );
                    // Internal DFS frame only. Neither actions nor window
                    // bindings are exposed by TreeNode.
                    let mut data = ElementData::for_role(role);
                    data.name =
                        xa11y_core::text::strip_bidi_opt(name.or_else(|| {
                            (role == Role::StaticText).then(|| value.clone()).flatten()
                        }));
                    data.value = xa11y_core::text::strip_bidi_opt(value);
                    data.pid = parent.pid;
                    data.handle = self.cache_element(node, role);
                    data
                },
            ))
            .collect())
    }

    /// The reader behind `capture()`, a breadth-first walk.
    pub(super) fn capture_ahead(&self) -> TraversalReader<'_> {
        let memo = Arc::new(AncestorMemo::default());
        let state: RefCell<CaptureAhead> = RefCell::default();
        Box::new(move |parent, levels, budget| {
            let mut state = state.borrow_mut();
            // The walk skips a parent it found to be a cycle or too deep.
            let read = match state.ready.iter().position(|(h, _)| *h == parent.handle) {
                Some(at) => {
                    state.ready.drain(..at);
                    state.ready.pop_front().map(|(_, read)| read)
                }
                None => None,
            };
            let read = match read {
                Some(read) => read,
                None => {
                    state.ready.clear();
                    let queued = state.queue.iter();
                    if let Some(at) = queued.map(|q| q.0.handle).position(|h| h == parent.handle) {
                        state.queue.drain(..=at);
                    }
                    // Start small: a small budget is often met by the first.
                    let more = state.parents.min(budget).min(state.queue.len());
                    state.parents = (state.parents * 2).clamp(1, CAPTURE_PARENTS);
                    let mut parents = vec![parent.clone()];
                    parents.extend(state.queue.drain(..more).map(|(node, _)| node));
                    let mut reads = overlapped(|| self.read_parents(&parents, budget, &memo));
                    let first = reads.pop_front().map(|(_, read)| read);
                    state.ready = reads;
                    // `read_parents` answers for every parent within budget.
                    first.unwrap_or_else(|| Err(Error::platform(-1, "no children were read")))
                }
            }?;
            if levels > 1 {
                let below = read
                    .snapshots
                    .iter()
                    .cloned()
                    .map(|node| (node, levels - 1));
                state.queue.extend(below);
            }
            let total = read.snapshots.len() + read.rest.len();
            let (pid, memo) = (read.pid, Arc::clone(&memo));
            // The tail is demanded only if cycle detection frees a prefix slot.
            let tail = read
                .rest
                .into_iter()
                .map(move |(node, role)| self.build_element_data_in(&node, pid, &memo, role));
            Ok((total, Box::new(read.snapshots.into_iter().chain(tail))))
        })
    }

    /// List every parent's children, then snapshot as many as the budget
    /// admits in walk order. Parents past the budget are left out.
    fn read_parents(
        &self,
        parents: &[ElementData],
        budget: usize,
        memo: &AncestorMemo,
    ) -> VecDeque<(u64, Result<Listed>)> {
        let lists: Vec<_> = parents
            .par_iter()
            .map(carry_deadline(|parent: &ElementData| {
                self.element_child_refs(parent, None)
            }))
            .collect();
        let mut left = budget;
        let mut planned = Vec::new();
        for (parent, list) in parents.iter().zip(lists) {
            if left == 0 {
                break;
            }
            let split = list.map(|mut refs| {
                let rest = refs.split_off(left.min(refs.len()));
                left -= refs.len();
                (refs, rest)
            });
            planned.push((parent, split));
        }
        planned
            .into_par_iter()
            .map(carry_deadline(
                |(parent, split): (&ElementData, Result<_>)| {
                    let listed = split.map(|(refs, rest): (Vec<_>, _)| Listed {
                        pid: parent.pid,
                        snapshots: self.build_child_snapshots(&refs, parent.pid, memo),
                        rest,
                    });
                    (parent.handle, listed)
                },
            ))
            .collect::<Vec<_>>()
            .into()
    }
}
