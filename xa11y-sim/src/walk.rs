//! The parallel traversals the AT-SPI and AX providers share, written once
//! over each platform's reads. They mirror `collect_matching_refs_group` /
//! `collect_matching_ax_group` and `first_query_match` / `first_live_match`,
//! and use core's own `Descendant` for ancestor budgets and result order.

use crate::engine::Skip;
use crate::op::Op;
use crate::tree::SimTree;
use futures_util::future::{join_all, LocalBoxFuture};
use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use xa11y_core::path_query::{Branch, Hit, PathQuery};
use xa11y_core::query_plan::{plan_query, Descendant, Query, QueryOutput, ReadStrategy};
use xa11y_core::selector::SimpleSelector;
use xa11y_core::{SelectorGroup, MAX_TREE_DEPTH};

/// The native reads one platform needs to walk and match.
pub trait Reads {
    fn tree(&self) -> &SimTree;
    /// Pay to enumerate a node's children. False if `skip` made it unnecessary.
    fn list<'a>(&'a self, parent: usize, skip: &'a Skip) -> LocalBoxFuture<'a, bool>;
    /// Whatever a listed child needs before it can be matched.
    fn identify<'a>(&'a self, node: usize, skip: &'a Skip) -> LocalBoxFuture<'a, bool>;
    /// Read what `simple` inspects, stopping where the matcher would.
    fn matches<'a>(
        &'a self,
        node: usize,
        simple: &'a SimpleSelector,
        skip: &'a Skip,
    ) -> LocalBoxFuture<'a, bool>;
    /// Extra work for an ancestor that anchors a descendant query.
    fn anchor(&self, node: usize) -> LocalBoxFuture<'_, ()>;
    /// Accept a hit: a liveness probe for a count, a snapshot otherwise.
    fn accept(&self, node: usize, hydrate: bool) -> LocalBoxFuture<'_, ()>;
}

/// How an ordered first-match search spreads over siblings.
#[derive(Clone, Copy)]
pub struct Spread {
    /// Lists up to this long are searched one at a time.
    pub sequential: usize,
    /// Search every sibling at once instead of trying the first alone.
    pub eager: bool,
    /// Rayon's first exponential block, which is its thread count.
    pub block: usize,
}

/// First hit in order among `items`, abandoning later items not yet begun.
async fn find_first<'a, T>(
    items: &'a [usize],
    search: &(dyn Fn(usize, Skip) -> LocalBoxFuture<'a, Option<T>> + 'a),
) -> Option<T> {
    let best = Rc::new(Cell::new(usize::MAX));
    let found = join_all(items.iter().enumerate().map(|(i, node)| {
        let (best, seen) = (Rc::clone(&best), Rc::clone(&best));
        let run = search(*node, Skip::when(move || seen.get() < i));
        async move {
            let hit = run.await;
            if hit.is_some() {
                best.set(best.get().min(i));
            }
            hit
        }
    }))
    .await;
    found.into_iter().flatten().next()
}

pub fn first_match<'a, R: Reads>(
    reads: &'a R,
    parent: usize,
    clauses: &'a [&'a SimpleSelector],
    depth: u32,
    spread: Spread,
    hydrate: bool,
    skip: Skip,
) -> LocalBoxFuture<'a, Option<usize>> {
    Box::pin(async move {
        if depth > MAX_TREE_DEPTH {
            return None;
        }
        if !reads.list(parent, &skip).await {
            return None;
        }
        let search = move |node: usize, skip: Skip| -> LocalBoxFuture<'a, Option<usize>> {
            Box::pin(async move {
                if !reads.identify(node, &skip).await {
                    return None;
                }
                for simple in clauses {
                    if reads.matches(node, simple, &skip).await {
                        reads.accept(node, hydrate).await;
                        return Some(node);
                    }
                }
                first_match(reads, node, clauses, depth + 1, spread, hydrate, skip).await
            })
        };
        let children: &'a [usize] = &reads.tree().nodes[parent].children;
        let head = match (spread.eager, children.len() <= spread.sequential) {
            (true, _) => 0,
            (false, true) => children.len(),
            (false, false) => 1.min(children.len()),
        };
        for child in &children[..head] {
            if let Some(hit) = search(*child, Skip::default()).await {
                return Some(hit);
            }
        }
        let mut rest = &children[head..];
        let mut block = if spread.eager {
            rest.len()
        } else {
            spread.block
        };
        while !rest.is_empty() {
            let (now, later) = rest.split_at(block.min(rest.len()));
            if let Some(hit) = find_first(now, &search).await {
                return Some(hit);
            }
            rest = later;
            block *= 2;
        }
        None
    })
}

type Hits = Vec<(usize, usize)>;

/// One walk over the subtree, tagging each hit with its clause (or, for a
/// descendant path, with its anchor's depth).
pub fn collect<'a, R: Reads>(
    reads: &'a R,
    parent: usize,
    clauses: &'a [&'a SimpleSelector],
    depth: u32,
    limit: Option<usize>,
    path: Option<Descendant<'a>>,
) -> LocalBoxFuture<'a, Hits> {
    Box::pin(async move {
        if depth > MAX_TREE_DEPTH && path.and_then(|p| p.target(depth)).is_none() {
            return Vec::new();
        }
        let skip = Skip::default();
        reads.list(parent, &skip).await;
        let children = &reads.tree().nodes[parent].children;
        join_all(children.iter().map(|child| reads.identify(*child, &skip))).await;
        let batches = join_all(children.iter().map(|&child| async move {
            let skip = Skip::default();
            let mut hits = Vec::new();
            let mut next = path;
            for (clause, simple) in clauses.iter().enumerate() {
                let head = depth <= MAX_TREE_DEPTH && reads.matches(child, simple, &skip).await;
                let emit = match path {
                    None => head,
                    Some(p) => {
                        if head {
                            reads.anchor(child).await;
                            next = Some(p.anchored(depth));
                        }
                        match p.target(depth) {
                            Some(tail) => reads.matches(child, tail, &skip).await,
                            None => false,
                        }
                    }
                };
                if emit {
                    let tag = path.and_then(|p| p.anchor(depth)).unwrap_or(clause);
                    hits.push((tag, child));
                }
            }
            hits.extend(collect(reads, child, clauses, depth + 1, limit, next).await);
            hits
        }))
        .await;
        let mut hits: Hits = batches.into_iter().flatten().collect();
        // As in the providers, a limit trims the merge rather than the walk.
        hits.truncate(limit.unwrap_or(usize::MAX));
        if path.is_some() {
            Descendant::merge(depth, &mut hits);
        }
        hits
    })
}

/// Apply per-clause ordinals, drop repeats, then apply the outer limit.
pub fn select(hits: Hits, clauses: &[&SimpleSelector], limit: Option<usize>) -> Vec<usize> {
    let mut position = vec![0; clauses.len().max(MAX_TREE_DEPTH as usize + 2)];
    let mut seen = HashSet::new();
    hits.into_iter()
        .filter(|(clause, node)| {
            position[*clause] += 1;
            let nth = clauses.get(*clause).and_then(|c| c.nth);
            nth.is_none_or(|nth| nth == position[*clause]) && seen.insert(*node)
        })
        .map(|(_, node)| node)
        .take(limit.unwrap_or(usize::MAX))
        .collect()
}

pub fn heads(group: &SelectorGroup) -> Vec<&SimpleSelector> {
    group
        .clauses
        .iter()
        .map(|clause| &clause.segments[0].simple)
        .collect()
}

pub fn is_flat(group: &SelectorGroup) -> bool {
    group
        .clauses
        .iter()
        .all(|clause| clause.segments.len() == 1)
}

/// The first-stage bound production would use, from the production planner.
pub fn first_stage_limit(op: &Op, projects: impl Fn(&str) -> bool) -> Option<usize> {
    let group = op.group()?;
    let output = if op.hydrates() {
        QueryOutput::Elements
    } else {
        QueryOutput::Count
    };
    let query = Query::new(group, output, op.limit());
    let alternative = (output == QueryOutput::Count && query.covered_by(projects, true))
        .then_some(ReadStrategy::Projected);
    plan_query(query, alternative).first_stage_limit
}

/// Resolve any query by walking. `sequential_hits` is macOS, which accepts
/// its hits one at a time; Linux hydrates them together.
pub async fn resolve<R: Reads>(
    reads: &R,
    op: &Op,
    bound: Option<usize>,
    spread: Spread,
    sequential_hits: bool,
) -> Result<Vec<usize>, String> {
    let group = op.group().ok_or("not a query")?;
    let clauses = heads(group);
    let path = Descendant::compile(group, MAX_TREE_DEPTH);
    let hits = if path.is_some() || is_flat(group) {
        if path.is_none() && op.limit() == Some(1) && clauses.iter().all(|c| c.nth.is_none()) {
            let skip = Skip::default();
            let hit = first_match(reads, 0, &clauses, 0, spread, op.hydrates(), skip).await;
            return Ok(hit.into_iter().collect());
        }
        let hits = collect(reads, 0, &clauses, 0, bound, path).await;
        select(hits, &clauses, op.limit())
    } else {
        let query = PathQuery::compile(group, MAX_TREE_DEPTH);
        let found = collect_paths(reads, 0, &query, query.root()).await;
        let (hits, nodes): (Vec<_>, Vec<_>) = found.into_iter().unzip();
        let chosen = query.select(&hits).into_iter().map(|i| nodes[i]);
        chosen.take(op.limit().unwrap_or(usize::MAX)).collect()
    };
    if op.hydrates() || sequential_hits {
        if sequential_hits {
            for hit in &hits {
                reads.accept(*hit, op.hydrates()).await;
            }
        } else {
            join_all(hits.iter().map(|hit| reads.accept(*hit, true))).await;
        }
    }
    Ok(hits)
}

/// Compound selectors outside `Descendant`: one walk that tags each node with
/// the parts of the selector it matches, as the providers' `collect_path_hits`.
fn collect_paths<'a, R: Reads>(
    reads: &'a R,
    parent: usize,
    query: &'a PathQuery<'a>,
    branch: Branch,
) -> LocalBoxFuture<'a, Vec<(Hit, usize)>> {
    Box::pin(async move {
        if !query.is_open(&branch) {
            return Vec::new();
        }
        let skip = Skip::default();
        reads.list(parent, &skip).await;
        let children = &reads.tree().nodes[parent].children;
        join_all(children.iter().map(|child| reads.identify(*child, &skip))).await;
        let branch = &branch;
        let batches = join_all(children.iter().enumerate().map(|(i, &child)| async move {
            let skip = Skip::default();
            // `visit` asks synchronously, so learn what it will ask, pay for
            // those reads, then visit with the answers.
            let mut asked = Vec::new();
            query.visit(branch, i, |simple| {
                asked.push(simple);
                false
            });
            let mut answers = Vec::new();
            for simple in asked {
                answers.push(reads.matches(child, simple, &skip).await);
            }
            let mut answers = answers.into_iter();
            let (next, hits) = query.visit(branch, i, |_| answers.next().unwrap_or(false));
            let mut found: Vec<_> = hits.into_iter().map(|hit| (hit, child)).collect();
            found.extend(collect_paths(reads, child, query, next).await);
            found
        }))
        .await;
        batches.into_iter().flatten().collect()
    })
}
