//! UIA: one client thread, and requests that can carry many elements.
//!
//! Costs are per node rather than per property: they are fitted to published
//! end-to-end timings, which do not separate the two.

use crate::engine::{Lane, Sim, Skip};
use crate::op::{Answer, Op};
use crate::tree::SimTree;
use serde::Deserialize;
use std::cell::Cell;
use xa11y_core::query_plan::{plan_query, Descendant, Query, QueryOutput, ReadStrategy};
use xa11y_core::selector::{find_elements_in_tree_group, Selector};
use xa11y_core::MAX_TREE_DEPTH;

#[derive(Clone, Debug, Deserialize)]
pub struct Costs {
    pub latency: f64,
    /// Enumerating the application's windows.
    pub windows: f64,
    /// Visiting a node with a full, projected or whole-window request.
    pub full: f64,
    pub projected: f64,
    pub packet: f64,
    /// Re-reading one projected hit in full, with its scroll ancestry.
    pub hydrate: f64,
    /// Evaluating a property condition inside the application. Assumed: no
    /// measurement of `FindAll` with a selective condition exists yet.
    pub condition: f64,
    /// Listing a parent's children costs this much more per child, on top of
    /// `full` or `projected`.
    #[serde(default)]
    pub full_child: f64,
    #[serde(default)]
    pub projected_child: f64,
    /// Whether production probes four child lists before asking for a
    /// packet. WPF finishes the child walk instead.
    pub probes: bool,
    /// Visiting a node with a whole-window request for every property.
    pub packet_full: f64,
    /// Whether 0.17 could read this toolkit's windows whole.
    pub packets_in_017: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// What xa11y 0.17 picks, with no history for this query.
    Before,
    /// Whatever production picks on a repeat of the query: its probe is paced
    /// by an earlier packet, and left out if it found nothing last time.
    Production,
    /// The same with the cardinality of an earlier run of the query.
    Warm,
    Full,
    Projected,
    /// A packet for every role/name query, compound ones included.
    Packet,
    /// Let UIA evaluate the condition beside the provider.
    Condition,
}

/// Fields a projected record carries (`uia_query_plan` in `uia.rs`).
fn projects(attr: &str) -> bool {
    matches!(
        attr,
        "name" | "role" | "class_name" | "control_type_id" | "enabled"
    )
}

/// Whether projected records can decide membership, compound or not.
pub fn metadata_only(op: &Op) -> bool {
    op.group().is_some_and(|g| {
        let mut segments = g.clauses.iter().flat_map(|c| &c.segments);
        segments.all(|s| s.simple.filters.iter().all(|f| projects(&f.attr)))
    })
}

/// The capture budget from which production reads windows whole.
const WHOLE_WINDOW_BUDGET: usize = 1000;

struct Provider<'a> {
    sim: &'a Sim,
    tree: &'a SimTree,
    costs: &'a Costs,
}

impl Provider<'_> {
    async fn call(&self, op: &'static str, service: f64, node: usize) {
        let service = (service - self.costs.latency).max(0.0);
        let skip = Skip::default();
        self.sim.call(op, service, node, Lane::Worker, &skip).await;
    }

    /// Resolve with core's own engine, reporting which parents it read.
    fn trace(&self, op: &Op) -> Result<(Vec<usize>, usize), String> {
        let group = op.group().ok_or("not a query")?;
        let reads = Cell::new(0);
        let hits = find_elements_in_tree_group(
            |parent| {
                reads.set(reads.get() + 1);
                let at = parent.map_or(0, |p| p.handle as usize - 1);
                let children = &self.tree.nodes[at].children;
                Ok(children
                    .iter()
                    .map(|id| self.tree.nodes[*id].data.clone())
                    .collect())
            },
            Some(&self.tree.nodes[0].data),
            group,
            op.limit(),
            None,
        )
        .map_err(|e| e.to_string())?;
        let hits = hits.iter().map(|h| h.handle as usize - 1).collect();
        // The first read is the window enumeration.
        Ok((hits, reads.get() - 1))
    }

    async fn list(&self, op: &'static str, cost: f64, parent: usize) {
        let each = if op == "FullChildren" {
            self.costs.full_child
        } else {
            self.costs.projected_child
        };
        let children = self.tree.nodes.get(parent).map_or(0, |n| n.children.len());
        self.call(op, cost + each * children as f64, parent).await;
    }

    async fn walk(&self, op: &'static str, cost: f64, lists: usize) {
        self.call("Windows", self.costs.windows, 0).await;
        for parent in 1..=lists {
            self.list(op, cost, parent).await;
        }
    }

    /// Whether reading `lists` child lists takes longer than a probe may.
    fn probe_fails(&self, allowance: f64, lists: usize) -> bool {
        let list = |parent: usize| {
            let children = self.tree.nodes.get(parent).map_or(0, |n| n.children.len());
            self.costs.projected + self.costs.projected_child * children as f64
        };
        lists > 4 && (1..lists).map(list).sum::<f64>() >= allowance
    }

    /// Read child lists until the walk is done or its allowance is spent. True
    /// if the rest of the window is still unread.
    async fn probe(&self, before: bool, lists: usize) -> bool {
        // `probe_allowance` in `uia.rs`: a quarter of a slow earlier packet.
        let packet = self.costs.packet * (self.tree.len() - 1) as f64;
        let paced = !before && packet >= 50_000.0;
        let allowance = if paced { packet / 4.0 } else { 0.0 };
        if !before && self.probe_fails(allowance, lists) {
            return true;
        }
        self.call("Windows", self.costs.windows, 0).await;
        let started = self.sim.now_us();
        for parent in 1..=lists {
            if parent > 4 && self.sim.now_us() - started >= allowance {
                return true;
            }
            self.list("ProjectedChildren", self.costs.projected, parent)
                .await;
        }
        false
    }

    /// Every property of a whole window in one call.
    async fn whole_window(&self) {
        self.call("Windows", self.costs.windows, 0).await;
        let service = self.costs.packet_full * (self.tree.len() - 1) as f64;
        self.call("SubtreePacket", service, 1).await;
    }

    async fn packet(&self) {
        self.call("Windows", self.costs.windows, 0).await;
        let nodes = self.tree.len() - 1;
        self.call("SubtreePacket", self.costs.packet * nodes as f64, 1)
            .await;
    }

    async fn finish(&self, op: &Op, hits: Vec<usize>) -> Answer {
        if op.hydrates() {
            for hit in &hits {
                self.call("Hydrate", self.costs.hydrate, *hit).await;
            }
        }
        op.answer(hits)
    }

    async fn run(&self, op: &Op, plan: Plan) -> Result<Answer, String> {
        let costs = self.costs;
        let nodes = self.tree.len();
        let group = match op {
            // A tree keeps role, name and value, about what a query reads.
            Op::Tree if plan != Plan::Before => {
                self.packet().await;
                return op.oracle(self.tree);
            }
            Op::Capture(WHOLE_WINDOW_BUDGET..) if plan != Plan::Before => {
                self.whole_window().await;
                return op.oracle(self.tree);
            }
            Op::Tree => {
                self.walk("FullChildren", costs.full, nodes - 1).await;
                return op.oracle(self.tree);
            }
            Op::Capture(budget) => {
                self.call("Windows", costs.windows, 0).await;
                let answer = op.oracle(self.tree)?;
                // Breadth first. The window enumeration listed the root's.
                let mut order = self.tree.nodes[0].children.clone();
                let mut at = 0;
                while order.len() + 1 < *budget && at < order.len() {
                    self.list("FullChildren", costs.full, order[at]).await;
                    order.extend(&self.tree.nodes[order[at]].children);
                    at += 1;
                }
                return Ok(answer);
            }
            Op::First(g) | Op::Exists(g) | Op::Count(g) | Op::Elements(g) => g,
        };
        let output = if op.hydrates() {
            QueryOutput::Elements
        } else {
            QueryOutput::Count
        };
        let mut query = Query::new(group, output, op.limit());
        let eligible = query.covered_by(projects, output == QueryOutput::Count);
        let (hits, lists) = self.trace(op)?;
        if plan == Plan::Warm && op.limit().is_none() && op.hydrates() {
            // `QueryCosts` in `uia.rs`, fed what the last run counted.
            let (n, h) = (nodes as u64, hits.len() as u64);
            query = if costs.probes {
                query.with_estimated_costs(n, 4 * h)
            } else {
                query.with_estimated_costs(4390 * n, 1780 * n + 7156 * h)
            };
        }
        let chosen = plan_query(query, eligible.then_some(ReadStrategy::Projected)).strategy;
        let bounded = op.limit().is_some();
        let path = Descendant::compile(group, MAX_TREE_DEPTH).is_some();
        let before = plan == Plan::Before;
        // A list of every match of selectors without a path or `:nth`.
        let single = |c: &Selector| c.segments.len() == 1 && c.segments[0].simple.nth.is_none();
        let exhaustive = !bounded && group.clauses.iter().all(single);
        let plan = match plan {
            Plan::Production | Plan::Warm if path => Plan::Packet,
            Plan::Before if !costs.packets_in_017 && chosen == ReadStrategy::Projected => {
                Plan::Projected
            }
            Plan::Before if !costs.packets_in_017 => Plan::Full,
            Plan::Before => Plan::Production,
            other => other,
        };
        match plan {
            Plan::Production | Plan::Warm if chosen == ReadStrategy::Projected => {
                if bounded && !costs.probes {
                    self.walk("ProjectedChildren", costs.projected, lists).await;
                } else if !bounded || self.probe(before, lists).await {
                    self.packet().await;
                }
                Ok(self.finish(op, hits).await)
            }
            // A cold role list on Qt counts its hits before choosing.
            Plan::Production if costs.probes && costs.packets_in_017 && eligible && !bounded => {
                self.packet().await;
                if 4 * hits.len() <= nodes {
                    return Ok(self.finish(op, hits).await);
                }
                self.walk("FullChildren", costs.full, lists).await;
                Ok(op.answer(hits))
            }
            Plan::Production | Plan::Warm if exhaustive && !before => {
                self.whole_window().await;
                Ok(op.answer(hits))
            }
            Plan::Before | Plan::Production | Plan::Warm | Plan::Full => {
                self.walk("FullChildren", costs.full, lists).await;
                Ok(op.answer(hits))
            }
            Plan::Projected => {
                self.walk("ProjectedChildren", costs.projected, lists).await;
                Ok(self.finish(op, hits).await)
            }
            Plan::Packet => {
                self.packet().await;
                Ok(self.finish(op, hits).await)
            }
            Plan::Condition => {
                self.call("Windows", costs.windows, 0).await;
                let last = if bounded { hits.first() } else { None };
                let tested = last.copied().unwrap_or(nodes - 1) as f64;
                let carried = hits.len() as f64 * costs.packet;
                self.call("FindAllCondition", tested * costs.condition + carried, 1)
                    .await;
                Ok(self.finish(op, hits).await)
            }
        }
    }
}

pub async fn run(
    sim: &Sim,
    tree: &SimTree,
    costs: &Costs,
    op: &Op,
    plan: Plan,
) -> Result<Answer, String> {
    Provider { sim, tree, costs }.run(op, plan).await
}
