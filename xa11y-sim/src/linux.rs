//! AT-SPI: one D-Bus round trip per field.

use crate::engine::{Lane, Sim, Skip};
use crate::op::{Answer, Op};
use crate::tree::SimTree;
use crate::walk::{self, Reads, Spread};
use futures_util::future::{join, join3, join5, join_all, LocalBoxFuture};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use xa11y_core::selector::{match_op, matches_simple, RoleMatch, SimpleSelector};
use xa11y_core::{Role, MAX_TREE_DEPTH};

#[derive(Clone, Debug, Deserialize)]
pub struct Costs {
    pub workers: usize,
    pub latency: f64,
    /// Service time of an ordinary method call.
    pub call: f64,
    /// `Name` makes Chromium compute the name.
    pub name: f64,
    pub get_text: f64,
    /// `Collection.GetMatches`: per node the application tests, and per
    /// reference it returns.
    pub match_visit: f64,
    pub match_ref: f64,
}

/// Departures from what xa11y 0.17 does. Production sets all of them: see
/// `strategies`.
#[derive(Clone, Copy, Default)]
pub struct Options {
    /// Keep reading ahead for as long as the walk needs, not for 60 ms.
    pub unbounded_prefetch: bool,
    /// Search this many nodes in order before asking for more at once.
    pub probe: Option<usize>,
    /// After the probe, believe a match the application reports and walk
    /// everything otherwise. Without it, read ahead over the rest.
    pub verified_pushdown: bool,
    /// Calls in flight, where the cost profile has a runner's thread count.
    pub workers: Option<usize>,
    /// Ask the application for the nodes with the selector's roles.
    pub role_pushdown: bool,
    /// `GetText(0, -1)` without a `CharacterCount` first.
    pub one_call_text: bool,
    /// Overlap tree and capture reads across parents, not just siblings.
    pub pipelined_dump: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Field {
    Children,
    Role,
    Name,
    Value,
    State,
    Description,
    Snapshot,
    Climb,
    Ancestor,
}

struct Provider<'a> {
    sim: &'a Sim,
    tree: &'a SimTree,
    costs: &'a Costs,
    options: Options,
    known: RefCell<HashSet<(usize, Field)>>,
}

impl Provider<'_> {
    async fn call(&self, op: &'static str, node: usize, skip: &Skip) -> bool {
        let service = match op {
            "Name" => self.costs.name,
            "GetText" => self.costs.get_text,
            _ => self.costs.call,
        };
        let lane = if self.options.pipelined_dump {
            Lane::Async
        } else {
            Lane::Worker
        };
        self.sim.call(op, service, node, lane, skip).await
    }

    async fn must(&self, op: &'static str, node: usize) {
        self.call(op, node, &Skip::default()).await;
    }

    /// Claim a query-local field. True if it still has to be read.
    fn claim(&self, node: usize, field: Field) -> bool {
        self.known.borrow_mut().insert((node, field))
    }

    /// Read a field once per query. False only if `skip` prevented it.
    async fn field(&self, op: &'static str, node: usize, field: Field, skip: &Skip) -> bool {
        if !self.claim(node, field) {
            return true;
        }
        let read = self.call(op, node, skip).await;
        if !read {
            self.known.borrow_mut().remove(&(node, field));
        }
        read
    }

    async fn value(&self, node: usize) {
        if !self.claim(node, Field::Value) {
            return;
        }
        self.must("GetInterfaces", node).await;
        self.text(node).await;
    }

    async fn text(&self, node: usize) {
        if !self.options.one_call_text {
            self.must("CharacterCount", node).await;
        }
        let data = &self.tree.nodes[node].data;
        // An unlabelled or static node has text. A labelled empty cell has none.
        if data.role != Role::TableCell || data.name.is_none() || self.options.one_call_text {
            self.must("GetText", node).await;
        }
    }

    /// Why a hidden node is hidden: probe ancestors up to one that shows.
    async fn climb(&self, node: usize) {
        let mut at = node;
        while self.tree.nodes[at].hidden {
            if !self.claim(at, Field::Climb) {
                return;
            }
            self.must("Get", at).await;
            let Some(parent) = self.tree.nodes[at].parent else {
                return;
            };
            if self.tree.nodes[parent].hidden && self.claim(parent, Field::Ancestor) {
                self.must("GetRole", parent).await;
                self.must("GetState", parent).await;
            }
            at = parent;
        }
    }

    /// `read_element_data_in`: every field of one element.
    async fn snapshot(&self, node: usize) {
        let role = self.tree.role(node);
        let skip = Skip::default();
        join(
            async {
                self.must("GetRoleName", node).await;
                self.field("GetRole", node, Field::Role, &skip).await;
            },
            self.must("GetInterfaces", node),
        )
        .await;
        join5(
            async {
                self.field("Name", node, Field::Name, &skip).await;
                if has_value(role) {
                    self.text(node).await;
                }
            },
            async {
                self.field("Description", node, Field::Description, &skip)
                    .await;
                if matches!(
                    role,
                    Role::Group | Role::Link | Role::TableRow | Role::Table | Role::Landmark
                ) {
                    self.must("GetAttributes", node).await;
                }
                if role == Role::Link {
                    self.must("GetURI", node).await;
                }
                if role == Role::TableCell {
                    self.must("Get", node).await;
                    self.must("GetRowColumnSpan", node).await;
                }
            },
            self.must("GetState", node),
            self.must("GetExtents", node),
            async {
                if matches!(
                    role,
                    Role::Button | Role::Link | Role::CheckBox | Role::Switch
                ) {
                    self.must("NActions", node).await;
                    self.must("GetName", node).await;
                    self.must("GetName", node).await;
                }
            },
        )
        .await;
        self.climb(node).await;
    }

    fn unread_filters<'s>(
        &self,
        node: usize,
        simple: &'s SimpleSelector,
    ) -> impl Iterator<Item = &'s str> {
        // Names the matcher reads, in order, up to the first that rejects.
        let data = self.tree.nodes[node].data.clone();
        let mut rejected = !role_matches(simple, data.role);
        simple.filters.iter().map_while(move |f| {
            if rejected {
                return None;
            }
            let value = match f.attr.as_str() {
                "name" => data.name.as_deref(),
                "value" => data.value.as_deref(),
                _ => return Some(f.attr.as_str()),
            };
            rejected = !match_op(&f.op, &f.value, value);
            Some(f.attr.as_str())
        })
    }

    /// `query_prefetch`: wildcard hints, then an adaptive pipeline of child
    /// lists, roles and any names the selector needs of every node.
    async fn prefetch(&self, clauses: &[&SimpleSelector], budget_us: f64) {
        self.must("GetInterfaces", 0).await;
        let hints = 512.min(self.tree.len() - 1);
        let service = hints as f64 * (self.costs.match_visit + self.costs.match_ref);
        let skip = Skip::default();
        self.sim
            .call("GetMatches", service, 0, Lane::Async, &skip)
            .await;
        let need_name = needs_every_name(clauses);
        let mut queue: VecDeque<usize> = (1..=hints).collect();
        let mut seen: HashSet<usize> = (0..=hints).collect();
        let deadline = self.sim.now_us() + budget_us;
        let work = async {
            let mut reads = FuturesUnordered::new();
            let (mut size, mut quick) = (4usize, 0usize);
            loop {
                while reads.len() < size && self.sim.now_us() < deadline - 8_000.0 {
                    let Some(node) = queue.pop_front() else { break };
                    reads.push(async move {
                        let start = self.sim.now_us();
                        self.pipeline(node, need_name).await;
                        (node, self.sim.now_us() - start)
                    });
                }
                let Some((node, elapsed)) = reads.next().await else {
                    break;
                };
                if elapsed >= 12_000.0 {
                    (size, quick) = ((size / 2).max(2), 0);
                } else if elapsed <= 4_000.0 {
                    quick += 1;
                    if quick >= size {
                        (size, quick) = ((size + 2).min(32), 0);
                    }
                } else {
                    quick = 0;
                }
                self.claim(node, Field::Children);
                self.claim(node, Field::Role);
                if need_name {
                    self.claim(node, Field::Name);
                }
                for child in &self.tree.nodes[node].children {
                    if seen.len() < 8192 && seen.insert(*child) {
                        queue.push_back(*child);
                    }
                }
            }
        };
        futures_util::pin_mut!(work);
        let cutoff = self.sim.sleep(budget_us);
        futures_util::pin_mut!(cutoff);
        futures_util::future::select(work, cutoff).await;
    }

    async fn pipeline(&self, node: usize, name: bool) {
        join3(
            self.ahead("GetRole", node),
            self.ahead("GetChildren", node),
            async {
                if name {
                    self.ahead("Name", node).await;
                }
            },
        )
        .await;
    }

    async fn ahead(&self, op: &'static str, node: usize) {
        let service = match op {
            "Name" => self.costs.name,
            "GetText" => self.costs.get_text,
            _ => self.costs.call,
        };
        let skip = Skip::default();
        self.sim.call(op, service, node, Lane::Async, &skip).await;
    }

    /// Candidates by role from the application, names in pipelined batches,
    /// then parent links to prove each reported hit is under the root.
    async fn pushdown(&self, op: &Op) -> Result<Vec<usize>, String> {
        let group = op.group().ok_or("not a query")?;
        let last = |i: usize| &group.clauses[i].segments.last().expect("validated").simple;
        let tails: Vec<_> = (0..group.clauses.len()).map(last).collect();
        let head = match group.clauses.as_slice() {
            [clause] if clause.segments.len() == 2 => Some(&clause.segments[0].simple),
            _ => None,
        };
        self.must("GetInterfaces", 0).await;
        let mut found: Vec<usize> = (1..self.tree.len())
            .filter(|n| tails.iter().any(|t| role_matches(t, self.tree.role(*n))))
            .collect();
        let bare = head.is_none()
            && tails
                .iter()
                .all(|t| t.filters.is_empty() && t.nth.is_none());
        let mut visited = self.tree.len();
        if let (true, Some(limit)) = (bare, op.limit()) {
            found.truncate(limit);
            visited = found.last().map_or(visited, |last| last + 1);
        }
        let service =
            visited as f64 * self.costs.match_visit + found.len() as f64 * self.costs.match_ref;
        let skip = Skip::default();
        self.sim
            .call("GetMatches", service, 0, Lane::Async, &skip)
            .await;
        let mut hits = Vec::new();
        let mut rest = found.as_slice();
        let mut batch = 32;
        // With no ordinal and one hit wanted, stop at the first batch with it.
        let one =
            op.limit() == Some(1) && head.is_none() && tails[0].nth.is_none() && tails.len() == 1;
        let needs_name = tails.iter().any(|t| !t.filters.is_empty());
        while !rest.is_empty() && !(one && !hits.is_empty()) {
            let (now, later) = rest.split_at(batch.min(rest.len()));
            join_all(now.iter().map(|node| async move {
                // GetRole again: a native role can map to several of ours.
                let name = async {
                    if needs_name && self.claim(*node, Field::Name) {
                        self.ahead("Name", *node).await;
                    }
                };
                let role = async {
                    if self.claim(*node, Field::Role) {
                        self.ahead("GetRole", *node).await;
                    }
                };
                join(role, name).await;
            }))
            .await;
            for node in now {
                for (clause, tail) in tails.iter().enumerate() {
                    if matches_simple(&self.tree.nodes[*node].data, tail) {
                        hits.push((clause, *node));
                    }
                }
            }
            rest = later;
            batch = (batch * 2).min(256);
        }
        if let Some(head) = head {
            let nodes: Vec<usize> = hits.iter().map(|(_, node)| *node).collect();
            self.climb_all(&nodes, true).await;
            // Production's order: by outermost anchor, then document order.
            let anchor = |node: usize| {
                let up = std::iter::successors(self.tree.nodes[node].parent, |n| {
                    self.tree.nodes[*n].parent
                });
                up.filter(|n| *n != 0 && matches_simple(&self.tree.nodes[*n].data, head))
                    .last()
            };
            hits = nodes
                .into_iter()
                .filter_map(|node| Some((anchor(node)?, node)))
                .collect();
            hits.sort_unstable();
            hits.iter_mut().for_each(|(tag, _)| *tag = 0);
        }
        // Clause ordinals of a flat union count per clause, in this order.
        let hits = walk::select(hits, &tails, op.limit());
        if head.is_none() {
            self.climb_all(&hits, false).await;
        }
        if op.hydrates() {
            join_all(hits.iter().map(|hit| self.snapshot(*hit))).await;
        }
        Ok(hits)
    }

    /// Read the parent links from `nodes` to the root, a level at a time and
    /// each ancestor once, with what an ancestor's selector needs.
    async fn climb_all(&self, nodes: &[usize], identify: bool) {
        join_all(nodes.iter().map(|n| self.ahead("Get", *n))).await;
        let mut proven = HashSet::new();
        let mut level = nodes.to_vec();
        loop {
            level = level
                .iter()
                .filter_map(|n| self.tree.nodes[*n].parent)
                .filter(|n| *n != 0 && proven.insert(*n))
                .collect();
            if level.is_empty() {
                return;
            }
            join_all(level.iter().map(|n| async move {
                join(self.ahead("Get", *n), async {
                    if identify {
                        join(self.ahead("GetRole", *n), self.ahead("Name", *n)).await;
                    }
                })
                .await;
            }))
            .await;
        }
    }

    /// `tree()`: depth first, one parent at a time.
    async fn dump(&self) -> Vec<usize> {
        for parent in 0..self.tree.len() {
            self.must("GetChildren", parent).await;
            let children = &self.tree.nodes[parent].children;
            join_all(children.iter().map(|c| self.must("GetRole", *c))).await;
            join_all(children.iter().map(|&child| async move {
                join(self.must("Name", child), async {
                    if has_value(self.tree.role(child)) {
                        self.value(child).await;
                    }
                })
                .await;
            }))
            .await;
        }
        (0..self.tree.len()).collect()
    }

    /// `tree()` with every parent's reads in one bounded pipeline.
    async fn dump_pipelined(&self) -> Vec<usize> {
        let mut queue = VecDeque::from([0usize]);
        let mut reads = FuturesUnordered::new();
        let mut order = Vec::new();
        loop {
            while reads.len() < self.sim.workers() {
                let Some(node) = queue.pop_front() else { break };
                reads.push(async move {
                    self.pipeline(node, true).await;
                    if has_value(self.tree.role(node)) {
                        self.ahead("GetInterfaces", node).await;
                        if !self.options.one_call_text {
                            self.ahead("CharacterCount", node).await;
                        }
                        self.ahead("GetText", node).await;
                    }
                    node
                });
            }
            let Some(node) = reads.next().await else {
                break;
            };
            order.push(node);
            queue.extend(&self.tree.nodes[node].children);
        }
        order.sort_unstable();
        order
    }

    /// `capture()`: breadth first, stopping at the node budget. Production
    /// takes one parent at a time and reads every listed child's role before
    /// applying the budget.
    async fn capture(&self, budget: usize) -> Vec<usize> {
        let mut order = vec![0];
        let mut at = 0;
        while at < order.len() && order.len() < budget {
            let parent = order[at];
            at += 1;
            self.must("GetChildren", parent).await;
            let children = &self.tree.nodes[parent].children;
            let take = children.len().min(budget - order.len());
            join_all(children.iter().map(|c| self.must("GetRole", *c))).await;
            children.iter().for_each(|c| {
                self.claim(*c, Field::Role);
            });
            join_all(children[..take].iter().map(|c| self.snapshot(*c))).await;
            order.extend(&children[..take]);
        }
        order
    }

    /// `capture()` with a whole level's reads overlapped. Of a child the budget
    /// excludes only the role is read: a nested application is not a child.
    async fn capture_pipelined(&self, budget: usize) -> Vec<usize> {
        let mut order = vec![0];
        let mut level = 0..1;
        while !level.is_empty() && order.len() < budget {
            let parents = order[level].to_vec();
            join_all(parents.iter().map(|p| self.must("GetChildren", *p))).await;
            let start = order.len();
            let children = parents.iter().flat_map(|p| &self.tree.nodes[*p].children);
            order.extend(children.clone().take(budget - start));
            join_all(children.map(|c| async {
                if self.claim(*c, Field::Role) {
                    self.must("GetRole", *c).await;
                }
            }))
            .await;
            join_all(order[start..].iter().map(|c| self.snapshot(*c))).await;
            level = start..order.len();
        }
        order
    }
}

fn has_value(role: Role) -> bool {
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

pub fn role_matches(simple: &SimpleSelector, role: Role) -> bool {
    match &simple.role {
        None => true,
        Some(RoleMatch::Normalized(want)) => *want == role,
        // Platform role names are not modelled.
        Some(RoleMatch::Platform(_)) => false,
    }
}

fn needs_every_name(clauses: &[&SimpleSelector]) -> bool {
    clauses
        .iter()
        .any(|c| c.role.is_none() && c.filters.iter().any(|f| f.attr == "name"))
}

/// Whether every clause ends in a role the application can filter by.
pub fn can_push_down(op: &Op) -> bool {
    op.group().is_some_and(|group| {
        let named = |s: &SimpleSelector| s.filters.iter().all(|f| f.attr == "name");
        let tail = |s: &SimpleSelector| {
            named(s) && matches!(s.role, Some(RoleMatch::Normalized(role)) if role != Role::Unknown)
        };
        walk::is_flat(group) && walk::heads(group).into_iter().all(tail)
            || xa11y_core::query_plan::Descendant::compile(group, MAX_TREE_DEPTH).is_some()
                && tail(&group.clauses[0].segments[1].simple)
    })
}

impl Reads for Provider<'_> {
    fn tree(&self) -> &SimTree {
        self.tree
    }

    fn list<'a>(&'a self, parent: usize, skip: &'a Skip) -> LocalBoxFuture<'a, bool> {
        Box::pin(self.field("GetChildren", parent, Field::Children, skip))
    }

    fn identify<'a>(&'a self, node: usize, skip: &'a Skip) -> LocalBoxFuture<'a, bool> {
        Box::pin(self.field("GetRole", node, Field::Role, skip))
    }

    fn matches<'a>(
        &'a self,
        node: usize,
        simple: &'a SimpleSelector,
        skip: &'a Skip,
    ) -> LocalBoxFuture<'a, bool> {
        Box::pin(async move {
            for attr in self.unread_filters(node, simple) {
                match attr {
                    "name" => {
                        self.field("Name", node, Field::Name, skip).await;
                    }
                    "value" => self.value(node).await,
                    "role" => {}
                    "description" => {
                        self.field("Description", node, Field::Description, skip)
                            .await;
                    }
                    "enabled" | "visible" | "focused" | "selected" | "checked" | "expanded" => {
                        self.field("GetState", node, Field::State, skip).await;
                    }
                    _ => {
                        if self.claim(node, Field::Snapshot) {
                            self.snapshot(node).await;
                        }
                    }
                }
            }
            matches_simple(&self.tree.nodes[node].data, simple)
        })
    }

    fn anchor(&self, _: usize) -> LocalBoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn accept(&self, node: usize, hydrate: bool) -> LocalBoxFuture<'_, ()> {
        Box::pin(async move {
            if hydrate {
                self.snapshot(node).await;
            }
        })
    }
}

pub async fn run(
    sim: &Sim,
    tree: &SimTree,
    costs: &Costs,
    op: &Op,
    options: Options,
) -> Result<Answer, String> {
    let provider = Provider {
        sim,
        tree,
        costs,
        options,
        known: RefCell::default(),
    };
    let group = match op {
        Op::Tree if options.pipelined_dump => {
            return Ok(Answer::Nodes(provider.dump_pipelined().await))
        }
        Op::Tree => return Ok(Answer::Nodes(provider.dump().await)),
        Op::Capture(n) if options.pipelined_dump => {
            return Ok(Answer::Nodes(provider.capture_pipelined(*n).await))
        }
        Op::Capture(n) => return Ok(Answer::Nodes(provider.capture(*n).await)),
        Op::First(g) | Op::Exists(g) | Op::Count(g) | Op::Elements(g) => g,
    };
    if options.role_pushdown {
        return provider.pushdown(op).await.map(|hits| op.answer(hits));
    }
    let clauses = walk::heads(group);
    let bound = walk::first_stage_limit(op, |_| true);
    let path = xa11y_core::query_plan::Descendant::compile(group, MAX_TREE_DEPTH).is_some();
    let first = !path
        && walk::is_flat(group)
        && op.limit() == Some(1)
        && clauses.iter().all(|c| c.nth.is_none());
    let budget = if options.unbounded_prefetch {
        1e12
    } else {
        60_000.0
    };
    if let (true, Some(nodes)) = (first, options.probe) {
        // The probe is an ordinary ordered search over a prefix. Its reads
        // stay in the query cache, so nothing is repeated afterwards.
        let hit = (1..tree.len().min(nodes)).find(|n| {
            clauses
                .iter()
                .any(|c| matches_simple(&tree.nodes[*n].data, c))
        });
        if hit.is_none() {
            let skip = Skip::default();
            let read = |node: usize| {
                let (provider, clauses, skip) = (&provider, &clauses, &skip);
                async move {
                    provider.list(node, skip).await;
                    provider.identify(node, skip).await;
                    for clause in clauses {
                        provider.matches(node, clause, skip).await;
                    }
                }
            };
            let prefix: Vec<usize> = (0..tree.len().min(nodes)).collect();
            // Read ahead takes over a probe that went one node at a time.
            let block = if options.verified_pushdown {
                sim.workers()
            } else {
                1
            };
            for block in prefix.chunks(block) {
                join_all(block.iter().map(|node| read(*node))).await;
            }
            if !options.verified_pushdown {
                provider.prefetch(&clauses, budget).await;
            } else if can_push_down(op) && tree.len() > nodes {
                let hits = provider.pushdown(op).await?;
                if !hits.is_empty() {
                    return Ok(op.answer(hits));
                }
            }
        }
    } else if !first && bound.is_none() {
        provider.prefetch(&clauses, budget).await;
    }
    let spread = Spread {
        sequential: 0,
        eager: !op.hydrates() && clauses.iter().all(|c| !c.filters.is_empty()),
        block: sim.workers(),
    };
    walk::resolve(&provider, op, bound, spread, false)
        .await
        .map(|hits| op.answer(hits))
}
