//! AX: Mach messages, each carrying one attribute or a named batch.

use crate::engine::{Lane, Sim, Skip};
use crate::linux::role_matches;
use crate::op::{Answer, Op};
use crate::tree::SimTree;
use crate::walk::{self, Reads, Spread};
use futures_util::future::{join_all, LocalBoxFuture};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::HashSet;
use xa11y_core::selector::{match_op, matches_simple, SimpleSelector};
use xa11y_core::Role;

#[derive(Clone, Debug, Deserialize)]
pub struct Costs {
    pub workers: usize,
    pub latency: f64,
    /// Service time of `CopyAttributeValue`.
    pub attribute: f64,
    /// `CopyMultipleAttributeValues`: per message, and per attribute in it.
    pub batch: f64,
    pub batched: f64,
    pub actions: f64,
}

/// Departures from what xa11y 0.17 does. Production sets all of them.
#[derive(Clone, Copy, Default)]
pub struct Options {
    /// Fetch the attributes a name comes from in the batch that identifies
    /// a child, when the selector needs every child's name.
    pub batch_names: bool,
    /// Fetch `AXChildren` in the batch that describes a node in `tree()`.
    pub batch_children: bool,
    /// Snapshot a captured child with one batch rather than a role batch,
    /// a full batch and a child-list read, within the capture's budget.
    pub one_batch_capture: bool,
    /// Snapshot hits concurrently.
    pub parallel_hits: bool,
}

struct Provider<'a> {
    sim: &'a Sim,
    tree: &'a SimTree,
    costs: &'a Costs,
    options: Options,
    /// Nodes whose child list arrived in the batch that listed them.
    listed: RefCell<HashSet<usize>>,
    named: RefCell<HashSet<usize>>,
    all_names: bool,
}

const SNAPSHOT_ATTRIBUTES: usize = 30;
const NAME_ATTRIBUTES: usize = 3;

impl Provider<'_> {
    async fn attribute(&self, node: usize, skip: &Skip) -> bool {
        let cost = self.costs.attribute;
        self.sim
            .call("CopyAttribute", cost, node, Lane::Worker, skip)
            .await
    }

    async fn batch(&self, node: usize, attributes: usize) {
        let cost = self.costs.batch + self.costs.batched * attributes as f64;
        let skip = Skip::default();
        self.sim
            .call("CopyMultiple", cost, node, Lane::Worker, &skip)
            .await;
    }

    async fn snapshot(&self, node: usize) {
        self.batch(node, SNAPSHOT_ATTRIBUTES).await;
        self.actions(node).await;
    }

    async fn actions(&self, node: usize) {
        let skip = Skip::default();
        self.sim
            .call("CopyActions", self.costs.actions, node, Lane::Worker, &skip)
            .await;
        if self.tree.role(node) == Role::Window {
            // Settability and close-button probes.
            for _ in 0..8 {
                self.attribute(node, &skip).await;
            }
        }
    }

    /// `listed_children`: the child list, one batch per child, and the check
    /// that drops cells a column repeats.
    async fn children(&self, parent: usize, attributes: usize, skip: &Skip) -> bool {
        let node = &self.tree.nodes[parent];
        let known = self.listed.borrow().contains(&parent);
        if !known && !self.attribute(parent, skip).await {
            return false;
        }
        let batches = node.children.iter().chain(&node.repeats);
        join_all(batches.map(|child| self.batch(*child, attributes))).await;
        if !node.repeats.is_empty() {
            let skip = Skip::default();
            self.attribute(parent, &skip).await;
            join_all(node.repeats.iter().map(|cell| async move {
                for _ in 0..3 {
                    self.attribute(*cell, &Skip::default()).await;
                }
            }))
            .await;
        }
        true
    }

    /// `AXTitle`, then a static text's `AXValue`, then `AXDescription`, each
    /// its own message until one is not empty.
    async fn name(&self, node: usize, skip: &Skip) {
        if self.all_names && self.options.batch_names || !self.named.borrow_mut().insert(node) {
            return;
        }
        let data = &self.tree.nodes[node].data;
        self.attribute(node, skip).await;
        if data.role == Role::StaticText || data.name.is_none() {
            self.attribute(node, skip).await;
        }
    }

    async fn dump(&self) -> Vec<usize> {
        let fields = 5 + usize::from(self.options.batch_children);
        for parent in 0..self.tree.len() {
            self.children(parent, fields, &Skip::default()).await;
            for child in &self.tree.nodes[parent].children {
                if self.options.batch_children {
                    self.listed.borrow_mut().insert(*child);
                }
                if self.tree.role(*child) == Role::Window {
                    self.snapshot(*child).await;
                }
            }
        }
        (0..self.tree.len()).collect()
    }

    async fn capture(&self, budget: usize) -> Vec<usize> {
        let mut order = vec![0];
        let mut at = 0;
        while at < order.len() && order.len() < budget {
            let parent = order[at];
            at += 1;
            let children = &self.tree.nodes[parent].children;
            let take = children.len().min(budget - order.len());
            if self.options.one_batch_capture {
                // The child list came with the parent, so chrome and repeated
                // cells are recognised from the same batch.
                if at == 1 {
                    self.attribute(parent, &Skip::default()).await;
                }
                if children.len() > take {
                    // Roles decide which children the budget is spent on.
                    join_all(children.iter().map(|child| self.batch(*child, 2))).await;
                }
                join_all(children[..take].iter().map(|child| async move {
                    self.batch(*child, SNAPSHOT_ATTRIBUTES + 1).await;
                    self.actions(*child).await;
                }))
                .await;
                let repeats = &self.tree.nodes[parent].repeats;
                join_all(repeats.iter().map(|cell| self.batch(*cell, 3))).await;
            } else {
                self.children(parent, 2, &Skip::default()).await;
                join_all(children.iter().map(|child| self.snapshot(*child))).await;
            }
            order.extend(&children[..take]);
        }
        order
    }
}

impl Reads for Provider<'_> {
    fn tree(&self) -> &SimTree {
        self.tree
    }

    fn list<'a>(&'a self, parent: usize, skip: &'a Skip) -> LocalBoxFuture<'a, bool> {
        Box::pin(async move {
            // A typed empty list from the parent's batch needs no message.
            let node = &self.tree.nodes[parent];
            let known = self.listed.borrow().contains(&parent);
            if known && node.children.is_empty() && node.repeats.is_empty() {
                return true;
            }
            let names = if self.all_names && self.options.batch_names {
                NAME_ATTRIBUTES
            } else {
                0
            };
            let read = self.children(parent, 3 + names, skip).await;
            self.listed.borrow_mut().extend(&node.children);
            read
        })
    }

    fn identify<'a>(&'a self, _: usize, _: &'a Skip) -> LocalBoxFuture<'a, bool> {
        // Role and subrole arrived with the listing.
        Box::pin(async { true })
    }

    fn matches<'a>(
        &'a self,
        node: usize,
        simple: &'a SimpleSelector,
        skip: &'a Skip,
    ) -> LocalBoxFuture<'a, bool> {
        Box::pin(async move {
            let data = &self.tree.nodes[node].data;
            let fast = |f: &str| matches!(f, "role" | "name" | "value" | "description" | "enabled");
            if !simple.filters.iter().all(|f| fast(&f.attr)) {
                self.snapshot(node).await;
                return matches_simple(data, simple);
            }
            if !role_matches(simple, data.role) {
                return false;
            }
            for f in &simple.filters {
                let value = match f.attr.as_str() {
                    "name" => {
                        self.name(node, skip).await;
                        data.name.as_deref()
                    }
                    "value" => {
                        self.attribute(node, skip).await;
                        data.value.as_deref()
                    }
                    "enabled" => {
                        self.attribute(node, skip).await;
                        Some(if data.states.enabled { "true" } else { "false" })
                    }
                    "description" => {
                        self.name(node, skip).await;
                        self.attribute(node, skip).await;
                        data.description.as_deref()
                    }
                    _ => Some(data.role.to_snake_case()),
                };
                if !match_op(&f.op, &f.value, value) {
                    return false;
                }
            }
            true
        })
    }

    fn anchor(&self, node: usize) -> LocalBoxFuture<'_, ()> {
        Box::pin(self.batch(node, 2))
    }

    fn accept(&self, node: usize, hydrate: bool) -> LocalBoxFuture<'_, ()> {
        Box::pin(async move {
            if hydrate {
                self.snapshot(node).await;
            } else {
                self.batch(node, 2).await;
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
    let all_names = op.group().is_some_and(|group| {
        walk::heads(group)
            .iter()
            .any(|c| c.role.is_none() && c.filters.iter().any(|f| f.attr == "name"))
    });
    let provider = Provider {
        sim,
        tree,
        costs,
        options,
        listed: RefCell::default(),
        named: RefCell::default(),
        all_names,
    };
    match op {
        Op::Tree => return Ok(Answer::Nodes(provider.dump().await)),
        Op::Capture(n) => return Ok(Answer::Nodes(provider.capture(*n).await)),
        _ => {}
    }
    let bound = walk::first_stage_limit(op, |f| matches!(f, "role" | "name"));
    let spread = Spread {
        sequential: 16,
        eager: false,
        block: costs.workers,
    };
    walk::resolve(&provider, op, bound, spread, !options.parallel_hits)
        .await
        .map(|hits| op.answer(hits))
}
