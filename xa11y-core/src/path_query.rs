//! Compound selectors answered in one walk.
//!
//! A provider walks the tree once and asks [`PathQuery::visit`] which parts of
//! the selector each node matches. The hits carry the node's path, so
//! combinators, `:nth` at any position, and the order of a union are worked out
//! afterwards in memory by [`PathQuery::select`], with no second read.
//!
//! Narrowing one match at a time cannot do this: it counts `:nth` within each
//! parent, and it only knows where a result's first ancestor was, not where the
//! result is.

use crate::selector::{Combinator, SelectorGroup, SimpleSelector};
use std::collections::HashSet;

/// Child indices from the search root down to a node. Comparing two of them
/// compares document order.
type Path = Vec<u32>;

struct Stage<'a> {
    clause: usize,
    /// `None` for a clause's first segment.
    combinator: Option<&'a Combinator>,
    simple: &'a SimpleSelector,
}

/// A selector group compiled for one walk.
#[doc(hidden)]
pub struct PathQuery<'a> {
    stages: Vec<Stage<'a>>,
    clauses: usize,
    max: u32,
}

/// What a branch of the walk has matched so far.
#[doc(hidden)]
#[derive(Clone)]
pub struct Branch {
    path: Path,
    /// For each stage, the depth of the nearest ancestor that matched it.
    nearest: Vec<Option<u32>>,
}

/// A node that matches one stage below a match of the stage before it.
#[doc(hidden)]
#[derive(Clone)]
pub struct Hit {
    stage: usize,
    path: Path,
}

impl<'a> PathQuery<'a> {
    /// `max` bounds the first segment from the root, and each descendant
    /// segment from the match above it. The group must be validated.
    pub fn compile(group: &'a SelectorGroup, max: u32) -> Self {
        let stages = group.clauses.iter().enumerate().flat_map(|(clause, c)| {
            c.segments.iter().enumerate().map(move |(i, s)| Stage {
                clause,
                combinator: (i > 0).then_some(&s.combinator),
                simple: &s.simple,
            })
        });
        Self {
            stages: stages.collect(),
            clauses: group.clauses.len(),
            max,
        }
    }

    /// Every simple selector a node may be tested against.
    pub fn simples(&self) -> Vec<&'a SimpleSelector> {
        self.stages.iter().map(|stage| stage.simple).collect()
    }

    /// The branch at the search root, which is never a match itself.
    pub fn root(&self) -> Branch {
        Branch {
            path: Path::new(),
            nearest: vec![None; self.stages.len()],
        }
    }

    /// Whether a child of `branch` could match `stage`, `:nth` aside.
    fn reachable(&self, branch: &Branch, stage: usize) -> bool {
        let depth = branch.path.len() as u32;
        let above = |stage: usize| branch.nearest[stage - 1];
        match self.stages[stage].combinator {
            None | Some(Combinator::Root) => depth <= self.max,
            Some(Combinator::Child) => above(stage).is_some_and(|at| at + 1 == depth),
            Some(Combinator::Descendant) => {
                above(stage).is_some_and(|at| depth - at - 1 <= self.max)
            }
        }
    }

    /// Whether anything below `branch` could still match.
    pub fn is_open(&self, branch: &Branch) -> bool {
        (0..self.stages.len()).any(|stage| self.reachable(branch, stage))
    }

    /// Visit the child at `index`. `matches` is asked only about the parts of
    /// the selector this position can satisfy, and ignores `:nth`.
    pub fn visit(
        &self,
        branch: &Branch,
        index: usize,
        mut matches: impl FnMut(&'a SimpleSelector) -> bool,
    ) -> (Branch, Vec<Hit>) {
        let depth = branch.path.len() as u32;
        let mut next = branch.clone();
        next.path.push(index as u32);
        let mut hits = Vec::new();
        for (stage, part) in self.stages.iter().enumerate() {
            if self.reachable(branch, stage) && matches(part.simple) {
                next.nearest[stage] = Some(depth);
                hits.push(Hit {
                    stage,
                    path: next.path.clone(),
                });
            }
        }
        (next, hits)
    }

    /// Whether `hit` is counted by a `:nth`, so that a node which has since
    /// vanished must be taken out before [`select`](Self::select).
    pub fn is_counted(&self, hit: &Hit) -> bool {
        self.stages[hit.stage].simple.nth.is_some()
    }

    /// The hits that answer the query, as indices into `hits`, which must be
    /// in document order. One clause keeps the order of its combinators; a
    /// union is in document order.
    pub fn select(&self, hits: &[Hit]) -> Vec<usize> {
        let mut by_stage: Vec<Vec<usize>> = vec![Vec::new(); self.stages.len()];
        for (i, hit) in hits.iter().enumerate() {
            by_stage[hit.stage].push(i);
        }
        let mut answers: Vec<Vec<usize>> = vec![Vec::new(); self.clauses];
        for (stage, mut found) in self.stages.iter().zip(by_stage) {
            if let Some(combinator) = stage.combinator {
                found = self.below(&answers[stage.clause], combinator, &found, hits);
            }
            if let Some(nth) = stage.simple.nth {
                found = found.into_iter().skip(nth - 1).take(1).collect();
            }
            answers[stage.clause] = found;
        }
        if self.clauses == 1 {
            return answers.remove(0);
        }
        let mut union = answers.concat();
        union.sort_by(|a, b| hits[*a].path.cmp(&hits[*b].path));
        union.dedup_by(|a, b| hits[*a].path == hits[*b].path);
        union
    }

    /// `candidates` under each of `parents` in turn, each of them once.
    fn below(
        &self,
        parents: &[usize],
        combinator: &Combinator,
        candidates: &[usize],
        hits: &[Hit],
    ) -> Vec<usize> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for parent in parents {
            let parent = &hits[*parent].path;
            let deepest = match combinator {
                Combinator::Child => parent.len() + 1,
                _ => parent.len() + 1 + self.max as usize,
            };
            // A subtree is contiguous in document order.
            let start = candidates.partition_point(|c| hits[*c].path <= *parent);
            out.extend(
                candidates[start..]
                    .iter()
                    .take_while(|c| hits[**c].path.starts_with(parent))
                    .filter(|c| hits[**c].path.len() <= deepest && seen.insert(**c)),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random_trees::{RandomSelector, Rng, Tree};
    use crate::selector::{find_elements_in_tree_group, matches_simple};
    use crate::{ElementData, MAX_TREE_DEPTH};
    use std::cell::RefCell;

    fn walk(
        tree: &Tree,
        query: &PathQuery<'_>,
        node: usize,
        branch: &Branch,
        hits: &mut Vec<Hit>,
        nodes: &mut Vec<usize>,
    ) {
        if !query.is_open(branch) {
            return;
        }
        for (index, child) in tree.children[node].iter().enumerate() {
            let (next, found) =
                query.visit(branch, index, |s| matches_simple(&tree.nodes[*child], s));
            nodes.extend(found.iter().map(|_| *child));
            hits.extend(found);
            walk(tree, query, *child, &next, hits, nodes);
        }
    }

    fn path_query(tree: &Tree, group: &SelectorGroup, max: u32) -> Vec<usize> {
        let query = PathQuery::compile(group, max);
        let (mut hits, mut nodes) = (Vec::new(), Vec::new());
        walk(tree, &query, 0, &query.root(), &mut hits, &mut nodes);
        query.select(&hits).into_iter().map(|i| nodes[i]).collect()
    }

    fn general_engine(tree: &Tree, group: &SelectorGroup, max: u32) -> Vec<usize> {
        let read = RefCell::new(HashSet::new());
        let children = |parent: Option<&ElementData>| {
            let parent = parent.map_or(0, |p| p.handle as usize);
            assert!(read.borrow_mut().insert(parent), "read node {parent} twice");
            let below = tree.children[parent].iter();
            Ok(below.map(|i| tree.nodes[*i].clone()).collect::<Vec<_>>())
        };
        find_elements_in_tree_group(children, Some(&tree.nodes[0]), group, None, Some(max))
            .expect("the tree always answers")
            .iter()
            .map(|hit| hit.handle as usize)
            .collect()
    }

    /// Both resolvers give what the contract says, whatever the tree and the
    /// selector. A failure prints the seed's tree size, the selector and depth.
    #[test]
    fn resolvers_agree_with_the_contract_on_random_trees_and_selectors() {
        let mut rng = Rng::new(20_270_101);
        let mut answered = 0;
        for _ in 0..300 {
            let size = 2 + rng.below(40);
            let tree = Tree::random(&mut rng, size);
            for _ in 0..25 {
                let text = RandomSelector::new(&mut rng, &tree).to_string();
                let group = SelectorGroup::parse(&text).expect("generated selectors are valid");
                let max = [0, 1, 3, MAX_TREE_DEPTH][rng.below(4)];
                let expected = tree.expected(0, &group, max);
                let context = format!("{text} to depth {max} in {:?}", tree.children);
                assert_eq!(
                    path_query(&tree, &group, max),
                    expected,
                    "one walk: {context}"
                );
                assert_eq!(
                    general_engine(&tree, &group, max),
                    expected,
                    "core: {context}"
                );
                answered += usize::from(!expected.is_empty());
            }
        }
        // Most of a random test's value is in the queries that find something.
        assert!(answered > 2_000, "only {answered} queries matched anything");
    }

    #[test]
    fn a_node_is_tested_only_where_the_selector_can_reach_it() {
        let group = SelectorGroup::parse("list > button[value='x']").unwrap();
        let query = PathQuery::compile(&group, MAX_TREE_DEPTH);
        let mut asked = 0;
        let (outside, _) = query.visit(&query.root(), 0, |_| {
            asked += 1;
            false
        });
        query.visit(&outside, 0, |_| {
            asked += 1;
            false
        });
        assert_eq!(
            asked, 2,
            "the button part is never asked about outside a list"
        );
    }
}
