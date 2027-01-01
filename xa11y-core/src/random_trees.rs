//! Random trees and selectors, with a resolver to check the real ones against.
//!
//! [`Tree::expected`] is the selector contract from the reference docs written
//! as directly as possible. It shares only the test of a single node with the
//! resolvers, so a mistake in how they traverse, count, or order cannot also be
//! in here. Keep it slow and obvious.

use crate::selector::{matches_simple, Combinator, SelectorGroup};
use crate::{ElementData, Role};

/// Repeatable pseudo-random numbers.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// A number from 0 up to but not including `n`.
    pub fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % n
    }

    pub fn pick<'t, T>(&mut self, from: &'t [T]) -> &'t T {
        &from[self.below(from.len())]
    }
}

/// A tree of snapshots. Node 0 is the search root, and a node's `handle` is
/// its index.
#[non_exhaustive]
pub struct Tree {
    pub nodes: Vec<ElementData>,
    pub children: Vec<Vec<usize>>,
}

/// The shape `Element.tree()` and `xa11y tree --json` write, as far as
/// selectors need it.
#[derive(serde::Deserialize)]
struct Snapshot {
    role: String,
    name: Option<String>,
    #[serde(default)]
    children: Vec<Snapshot>,
}

impl Tree {
    fn add(&mut self, parent: Option<usize>, role: Role, name: Option<String>) -> usize {
        let index = self.nodes.len();
        let mut data = ElementData::for_role(role);
        data.name = name;
        data.handle = index as u64;
        self.nodes.push(data);
        self.children.push(Vec::new());
        if let Some(parent) = parent {
            self.children[parent].push(index);
        }
        index
    }

    /// Few roles and names, so that matches nest inside matches.
    pub fn random(rng: &mut Rng, size: usize) -> Self {
        let mut tree = Tree {
            nodes: Vec::new(),
            children: Vec::new(),
        };
        for i in 0..size {
            // Half the time a recent parent, for depth, else any, for width.
            let parent = i.checked_sub(1).map(|last| {
                let back = if rng.below(2) == 0 { i.min(3) } else { i };
                last - rng.below(back)
            });
            let role = *rng.pick(&[Role::Group, Role::List, Role::Button, Role::StaticText]);
            let name = rng.pick(&["a", "b", "ab"]).to_string();
            tree.add(parent, role, Some(name));
        }
        tree
    }

    /// Load a captured tree.
    pub fn from_json(json: &str) -> Result<Self, String> {
        fn add(tree: &mut Tree, parent: Option<usize>, node: Snapshot) -> Result<(), String> {
            let role = Role::from_snake_case(&node.role)
                .ok_or_else(|| format!("unknown role {:?}", node.role))?;
            let index = tree.add(parent, role, node.name);
            node.children
                .into_iter()
                .try_for_each(|child| add(tree, Some(index), child))
        }
        let mut tree = Tree {
            nodes: Vec::new(),
            children: Vec::new(),
        };
        let root = serde_json::from_str(json).map_err(|e| e.to_string())?;
        add(&mut tree, None, root)?;
        Ok(tree)
    }

    fn preorder(&self, node: usize, depth: u32, out: &mut Vec<(usize, u32)>) {
        for child in &self.children[node] {
            out.push((*child, depth));
            self.preorder(*child, depth + 1, out);
        }
    }

    /// The nodes `group` must return, in order.
    pub fn expected(&self, group: &SelectorGroup, max_depth: u32) -> Vec<usize> {
        let mut document = Vec::new();
        self.preorder(0, 0, &mut document);
        let mut union = Vec::new();
        for clause in &group.clauses {
            let mut parents = vec![0];
            for segment in &clause.segments {
                let mut next = Vec::new();
                for parent in parents {
                    let mut below = Vec::new();
                    self.preorder(parent, 0, &mut below);
                    for (node, depth) in below {
                        let near = match segment.combinator {
                            Combinator::Child => depth == 0,
                            _ => depth <= max_depth,
                        };
                        if near
                            && matches_simple(&self.nodes[node], &segment.simple)
                            && !next.contains(&node)
                        {
                            next.push(node);
                        }
                    }
                }
                if let Some(nth) = segment.simple.nth {
                    next = next.get(nth - 1).copied().into_iter().collect();
                }
                parents = next;
            }
            union.extend(parents);
        }
        if group.clauses.len() > 1 {
            union.sort_by_key(|node| document.iter().position(|(n, _)| n == node));
            union.dedup();
        }
        union
    }
}

/// One part of a random selector, such as ` > list[name="a"]:nth(2)`.
#[derive(Clone)]
struct Part {
    combinator: &'static str,
    role: &'static str,
    filter: Option<String>,
    nth: Option<usize>,
}

/// A selector that can look for a smaller one with the same problem.
#[derive(Clone)]
pub struct RandomSelector(Vec<Vec<Part>>);

impl std::fmt::Display for RandomSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, clause) in self.0.iter().enumerate() {
            f.write_str(if i > 0 { ", " } else { "" })?;
            for (i, part) in clause.iter().enumerate() {
                f.write_str(if i > 0 { part.combinator } else { "" })?;
                f.write_str(part.role)?;
                f.write_str(part.filter.as_deref().unwrap_or(""))?;
                if let Some(nth) = part.nth {
                    write!(f, ":nth({nth})")?;
                }
            }
        }
        Ok(())
    }
}

impl RandomSelector {
    /// Made of what `tree` contains, so that it often matches.
    pub fn new(rng: &mut Rng, tree: &Tree) -> Self {
        let clauses = 1 + rng.below(5) / 3;
        Self((0..clauses).map(|_| Self::clause(rng, tree)).collect())
    }

    fn clause(rng: &mut Rng, tree: &Tree) -> Vec<Part> {
        let parts = 1 + rng.below(4);
        let parts = (0..parts).map(|_| {
            let node = rng.pick(&tree.nodes);
            // A quoted value cannot contain its own quote.
            let name = node.name.as_deref().unwrap_or("");
            let quotable = !name.is_empty() && !name.contains(['"', '\\']);
            let op = rng.pick(&["=", "*=", "^=", "$="]);
            Part {
                combinator: rng.pick(&[" ", " > "]),
                role: match rng.below(3) {
                    0 => "*",
                    _ => node.role.to_snake_case(),
                },
                filter: (rng.below(4) == 0 && quotable).then(|| format!("[name{op}\"{name}\"]")),
                nth: (rng.below(3) == 0).then(|| 1 + rng.below(4)),
            }
        });
        parts.collect()
    }

    /// Every selector one step simpler than this one.
    fn simpler(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for c in 0..self.0.len() {
            let mut edit = |change: &dyn Fn(&mut Vec<Vec<Part>>)| {
                let mut clauses = self.0.clone();
                change(&mut clauses);
                out.push(Self(clauses));
            };
            if self.0.len() > 1 {
                edit(&|all| drop(all.remove(c)));
            }
            for p in 0..self.0[c].len() {
                if self.0[c].len() > 1 {
                    edit(&|all| drop(all[c].remove(p)));
                }
                if self.0[c][p].filter.is_some() {
                    edit(&|all| all[c][p].filter = None);
                }
                if self.0[c][p].nth.is_some() {
                    edit(&|all| all[c][p].nth = None);
                }
            }
        }
        out
    }

    /// The simplest selector reachable from this failing one that `fails`.
    pub fn shrink(mut self, mut fails: impl FnMut(&str) -> bool) -> Self {
        while let Some(simpler) = self
            .simpler()
            .into_iter()
            .find(|selector| fails(&selector.to_string()))
        {
            self = simpler;
        }
        self
    }
}
