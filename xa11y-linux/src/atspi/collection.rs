//! Read ahead for exhaustive AT-SPI walks. Collection supplies addresses only.
//! The walk still starts at its actual root and visits real GetChildren edges,
//! including children in other processes, in the provider's document order.

use super::{
    carry_deadline, try_map_atspi_role_number, AccessibleRef, ApplicationToolkit, LinuxProvider,
    QueryMatch, QueryReads, QueryWalk,
};
use futures_util::{stream::FuturesUnordered, StreamExt};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicIsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xa11y_core::selector::{RoleMatch, SimpleSelector};
use xa11y_core::{Deadline, Error, Result, Role};
use zbus::zvariant::OwnedObjectPath;

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const MAX_HINTS: usize = 512;
const IN_FLIGHT_NODES: usize = 32;
/// How long reading ahead continues whatever the application's pace, and the
/// longest it waits for a single reply.
const PATIENCE: Duration = Duration::from_millis(60);
/// A window at least this wide overlaps enough calls to beat the walk itself.
const PRODUCTIVE_NODES: usize = 8;
/// Visits a first-match walk makes before asking the application for the
/// nodes with the selector's roles. On a page of 4,350 nodes, 8 to 32 found both
/// early and late hits soonest.
const PROBE_VISITS: isize = 16;

// Per discovery pass. Sample a full window before increasing pressure.
struct Window {
    size: usize,
    quick: usize,
}

impl Window {
    fn observe(&mut self, latency: Duration, complete: bool) {
        if !complete || latency >= Duration::from_millis(12) {
            self.size = (self.size / 2).max(2);
            self.quick = 0;
        } else if latency <= Duration::from_millis(4) {
            self.quick += 1;
            if self.quick >= self.size {
                self.size = (self.size + 2).min(IN_FLIGHT_NODES);
                self.quick = 0;
            }
        } else {
            self.quick = 0;
        }
    }
}

/// Created for exactly one walk. A repeated edge or overlapping clause
/// reuses the same cells; failed speculative reads leave a cell empty.
#[derive(Default)]
pub(super) struct QueryCache {
    nodes: Mutex<HashMap<AccessibleRef, Arc<QueryReads>>>,
}

struct PrefetchedNode {
    role: Option<u32>,
    name: Option<String>,
    children: Option<Vec<AccessibleRef>>,
}

impl QueryCache {
    pub(super) fn reads(&self, node: &AccessibleRef) -> Arc<QueryReads> {
        let mut nodes = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reads) = nodes.get(node) {
            xa11y_core::read_metrics::hit();
            return Arc::clone(reads);
        }
        let reads = Arc::new(QueryReads::default());
        nodes.insert(node.clone(), Arc::clone(&reads));
        reads
    }

    // Empty Chromium leaves still need the window diagnostic. Most
    // already have a role from the walk, so avoid another GetRole.
    pub(super) fn role_hint(&self, node: &AccessibleRef) -> Option<xa11y_core::Role> {
        let reads = self.reads(node);
        reads.role.get().copied().or_else(|| {
            reads
                .role_number
                .get()
                .copied()
                .flatten()
                .and_then(super::try_map_atspi_role_number)
        })
    }

    pub(super) fn children(
        &self,
        provider: &LinuxProvider,
        node: &AccessibleRef,
    ) -> Result<Option<Vec<AccessibleRef>>> {
        self.reads(node)
            .children
            .get_or_init(|| provider.live_atspi_children(node))
            .clone()
    }
}

impl LinuxProvider {
    pub(super) fn query_prefetch(&self, root: &AccessibleRef, walk: &QueryWalk<'_>) -> QueryCache {
        let result = QueryCache::default();
        if walk.limit.is_some()
            || walk.max_depth != xa11y_core::MAX_TREE_DEPTH
            || xa11y_core::Deadline::current().is_some()
            || root.bus_name == "org.a11y.atspi.Registry"
        {
            return result;
        }
        // Reading ahead is speculative, so an unreachable or slow object must
        // not hold the query up. Only completed observations are used.
        if let Err(e) = self.prefetch_nodes(root, walk, &result) {
            // Discovery is optional. The authoritative reads on reachable nodes
            // below still diagnose an inaccessible, stale or unresponsive root.
            log::debug!(
                "Collection discovery unavailable on {}{}: {e}; walking child links",
                root.bus_name,
                root.path
            );
        }
        result
    }

    fn prefetch_nodes(
        &self,
        root: &AccessibleRef,
        walk: &QueryWalk<'_>,
        result: &QueryCache,
    ) -> Result<()> {
        let hints = Deadline::after(PATIENCE).scope(|| self.collection_hints(root))?;
        if hints.is_empty() {
            return Ok(());
        }
        let conn = self.connection()?;
        let started = Instant::now();
        let deadline = Deadline::current();
        async_io::block_on(async {
            let mut seen = HashSet::from([root.clone()]);
            let mut queue: VecDeque<_> = hints
                .into_iter()
                .filter(|node| seen.insert(node.clone()))
                .collect();
            let mut reads = FuturesUnordered::new();
            let mut window = Window { size: 4, quick: 0 };
            loop {
                // Past the first moments, go on only while the application
                // keeps up. A slow one is left to the ordinary walk.
                while reads.len() < window.size
                    && (started.elapsed() < PATIENCE || window.size >= PRODUCTIVE_NODES)
                    && deadline.as_ref().is_none_or(|d| !d.is_expired())
                {
                    let Some(node) = queue.pop_front() else { break };
                    reads.push(read_node(conn.inner(), node, walk.clauses));
                }
                // The walk repeats whatever a stalled application leaves
                // unanswered, and reports it.
                let stalled = async {
                    async_io::Timer::after(PATIENCE).await;
                    None
                };
                let next = futures_lite::future::or(reads.next(), stalled).await;
                let Some((node, record, elapsed)) = next else {
                    break;
                };
                window.observe(elapsed, record.role.is_some() && record.children.is_some());
                // Follow actual edges across parents as replies arrive. Never
                // issue speculative calls outside the original application.
                for child in record.children.iter().flatten() {
                    if seen.len() >= 8192 {
                        break;
                    }
                    if child.bus_name == root.bus_name
                        && !child.is_null()
                        && seen.insert(child.clone())
                    {
                        queue.push_back(child.clone());
                    }
                }
                let fields = result.reads(&node);
                if let Some(role) = record.role {
                    let _ = fields.role_number.set(Some(role));
                }
                if let Some(name) = record.name {
                    let _ = fields.name.set((!name.is_empty()).then_some(name));
                }
                if let Some(children) = record.children {
                    let _ = fields.children.set(Ok(Some(children)));
                }
            }
        });
        Ok(())
    }

    fn collection_hints(&self, root: &AccessibleRef) -> Result<Vec<AccessibleRef>> {
        // Empty sets with MATCH_ALL admit every role, including unknown and
        // toolkit-refined roles. A truncated packet simply gives fewer hints.
        self.collection_nodes(root, None, MAX_HINTS)
    }

    /// `Collection.GetMatches` in canonical order: the nodes below `root` with
    /// any of `roles` (a bit set by role number), at most `count` (0 for all).
    /// Empty where the root has no `Collection` interface.
    fn collection_nodes(
        &self,
        root: &AccessibleRef,
        roles: Option<[i32; 4]>,
        count: usize,
    ) -> Result<Vec<AccessibleRef>> {
        const MATCH_ALL: i32 = 1;
        const MATCH_ANY: i32 = 2;
        if !self.get_interfaces(root)?.collection {
            return Ok(Vec::new());
        }
        let proxy = self.make_proxy(&root.bus_name, &root.path, "org.a11y.atspi.Collection")?;
        let rule = (
            vec![0i32; 2],
            MATCH_ALL,
            HashMap::<String, String>::new(),
            MATCH_ALL,
            roles.unwrap_or_default().to_vec(),
            if roles.is_some() {
                MATCH_ANY
            } else {
                MATCH_ALL
            },
            Vec::<String>::new(),
            MATCH_ALL,
            false,
        );
        let reply = proxy
            .call_method("GetMatches", &(rule, 1u32, count as i32, true))
            .map_err(|e| Error::platform(-1, format!("Collection.GetMatches failed: {e}")))?;
        let refs: Vec<(String, OwnedObjectPath)> = reply.body().deserialize().map_err(|e| {
            Error::platform(-1, format!("Collection.GetMatches decode failed: {e}"))
        })?;
        let mut seen = HashSet::new();
        Ok(refs
            .into_iter()
            .take(if count == 0 { usize::MAX } else { count })
            .filter(|(bus, _)| bus == &root.bus_name)
            .map(AccessibleRef::from)
            .filter(|r| !r.is_null() && seen.insert(r.clone()))
            .collect())
    }

    /// The first match, walking a little way and then, where the application
    /// can filter by role, asking it for candidates.
    ///
    /// Only a match is believed. An application that reports none may have
    /// left something out, so the walk then runs to the end and decides.
    pub(super) fn first_or_pushed_match(
        &self,
        root: &AccessibleRef,
        walk: &mut QueryWalk<'_>,
    ) -> Result<Option<QueryMatch>> {
        if let Some(roles) = self.pushed_roles(root, walk) {
            walk.probe = Some(AtomicIsize::new(PROBE_VISITS));
            let hit = self.first_query_match(root, 0, walk, None);
            let left = walk.probe.take().map_or(0, AtomicIsize::into_inner);
            // An abandoned walk may have missed an earlier match than the one
            // it returned. Its reads stay in the cache for what follows.
            if left >= 0 || hit.is_err() {
                return hit;
            }
            match self.pushed_match(root, roles, walk) {
                Ok(Some(hit)) => return Ok(Some(hit)),
                Ok(None) => {}
                Err(e) => log::debug!(
                    "role search on {}{} failed: {e}; walking child links",
                    root.bus_name,
                    root.path
                ),
            }
        }
        self.first_query_match(root, 0, walk, None)
    }

    /// The role numbers to ask for, if the selector's roles decide enough and
    /// the toolkit is Chromium, the only one whose `GetMatches` was checked for
    /// document order.
    fn pushed_roles(&self, root: &AccessibleRef, walk: &QueryWalk<'_>) -> Option<[i32; 4]> {
        let wanted = walk
            .clauses
            .iter()
            .map(|clause| match &clause.role {
                Some(RoleMatch::Normalized(role)) if *role != Role::Unknown => Some(*role),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        if walk.max_depth != xa11y_core::MAX_TREE_DEPTH
            || root.bus_name == "org.a11y.atspi.Registry"
        {
            return None;
        }
        match self.application_toolkit(&root.bus_name) {
            Ok(ApplicationToolkit::Chromium) => {}
            Ok(_) => return None,
            Err(e) => {
                log::debug!("toolkit of {} unread: {e}", root.bus_name);
                return None;
            }
        }
        let mut set = [0i32; 4];
        for number in 0..128u32 {
            if wanted.iter().any(|role| may_be(number, *role)) {
                set[number as usize / 32] |= (1u32 << (number % 32)) as i32;
            }
        }
        Some(set)
    }

    fn pushed_match(
        &self,
        root: &AccessibleRef,
        roles: [i32; 4],
        walk: &QueryWalk<'_>,
    ) -> Result<Option<QueryMatch>> {
        let nodes = self.collection_nodes(root, Some(roles), 0)?;
        let hit = nodes
            .par_iter()
            .by_exponential_blocks()
            .find_map_first(carry_deadline(|node: &AccessibleRef| {
                let reads = walk.cache.reads(node);
                walk.clauses
                    .iter()
                    .any(|simple| self.matches_ref(node, simple, walk.pid, &reads, &walk.ancestors))
                    .then(|| QueryMatch {
                        aref: node.clone(),
                        reads,
                    })
            }));
        let Some(hit) = hit else { return Ok(None) };
        // Prove that the walk would have reached it.
        let mut at = hit.aref.clone();
        for _ in 0..=walk.max_depth {
            at = self.read_parent_ref(&at)?;
            if at == *root {
                return Ok(Some(hit));
            }
            if at.is_null() {
                break;
            }
        }
        Ok(None)
    }
}

/// Whether a node with this role number can have the normalized `role`. An
/// unmapped number is decided by role name, and text fields and menus by
/// their state and actions, so those are never ruled out by number.
fn may_be(number: u32, role: Role) -> bool {
    let family = |role| match role {
        Role::TextField | Role::TextArea => Role::TextArea,
        Role::Menu | Role::MenuItem => Role::Menu,
        other => other,
    };
    try_map_atspi_role_number(number).is_none_or(|mapped| family(mapped) == family(role))
}

/// Whether the walk will read this node's name, given its role number.
fn wants_name(clauses: &[&SimpleSelector], number: Option<u32>) -> bool {
    clauses.iter().any(|clause| {
        clause.filters.iter().any(|f| f.attr == "name")
            && match (&clause.role, number) {
                (Some(RoleMatch::Normalized(role)), Some(number)) => may_be(number, *role),
                (Some(_), _) => false,
                (None, _) => true,
            }
    })
}

async fn read_node(
    conn: &zbus::Connection,
    node: AccessibleRef,
    clauses: &[&SimpleSelector],
) -> (AccessibleRef, PrefetchedNode, Duration) {
    let started = Instant::now();
    let identity = || xa11y_core::read_metrics::key((node.bus_name.as_str(), node.path.as_str()));
    let target = &node;
    let call = |method: &'static str| async move {
        let _guard = xa11y_core::read_metrics::call(method, identity);
        conn.call_method(
            Some(target.bus_name.as_str()),
            target.path.as_str(),
            Some(ACCESSIBLE),
            method,
            &(),
        )
        .await
    };
    // Unread fields stay absent in this speculative record. A reachable
    // node then takes the normal read and error path for that field.
    let name = async {
        let _guard = xa11y_core::read_metrics::call("Name", identity);
        conn.call_method(
            Some(target.bus_name.as_str()),
            target.path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(ACCESSIBLE, "Name"),
        )
        .await
        .and_then(|m| m.body().deserialize::<zbus::zvariant::OwnedValue>())
        .ok()
        .and_then(|v| String::try_from(v).ok())
    };
    let role = async {
        let reply = call("GetRole").await;
        reply.and_then(|m| m.body().deserialize::<u32>()).ok()
    };
    // Without a role to go by, every name is wanted: do not wait for one.
    let (children, (role, name)) = futures_lite::future::zip(call("GetChildren"), async {
        if wants_name(clauses, None) {
            futures_lite::future::zip(role, name).await
        } else {
            let role = role.await;
            let wanted = role.is_some() && wants_name(clauses, role);
            (role, if wanted { name.await } else { None })
        }
    })
    .await;
    let children = children
        .and_then(|m| m.body().deserialize::<Vec<(String, OwnedObjectPath)>>())
        .ok()
        .map(|refs| refs.into_iter().map(AccessibleRef::from).collect());
    (
        node,
        PrefetchedNode {
            role,
            name,
            children,
        },
        started.elapsed(),
    )
}

#[test]
fn pressure_adapts_within_bounds() {
    let mut w = Window { size: 4, quick: 0 };
    for _ in 0..2000 {
        w.observe(Duration::from_millis(1), true);
    }
    assert_eq!(w.size, IN_FLIGHT_NODES);
    w.observe(Duration::ZERO, false);
    assert_eq!(w.size, IN_FLIGHT_NODES / 2);
    for _ in 0..10 {
        w.observe(Duration::from_millis(20), true);
    }
    assert_eq!(w.size, 2);
}
