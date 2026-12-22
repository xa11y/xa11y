//! Operations, their results, and the answer each strategy must reproduce.

use crate::tree::SimTree;
use xa11y_core::selector::find_elements_in_tree_group;
use xa11y_core::SelectorGroup;

#[derive(Clone, Debug)]
pub enum Op {
    /// `Locator::element`: the first match, as a full snapshot.
    First(SelectorGroup),
    /// `Locator::exists`: a count bounded at one.
    Exists(SelectorGroup),
    Count(SelectorGroup),
    /// Every match, as full snapshots.
    Elements(SelectorGroup),
    /// The recursive role/name/value tree.
    Tree,
    /// A breadth-first snapshot of at most this many nodes.
    Capture(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Nodes(Vec<usize>),
    Count(usize),
}

impl Op {
    pub fn parse(op: &str, query: Option<&str>) -> Result<Self, String> {
        let group = || {
            let query = query.ok_or_else(|| format!("--op {op} needs --query"))?;
            let group = SelectorGroup::parse(query).map_err(|e| e.to_string())?;
            group.validate().map_err(|e| e.to_string())?;
            Ok::<_, String>(group)
        };
        Ok(match op {
            "first" => Self::First(group()?),
            "exists" => Self::Exists(group()?),
            "count" => Self::Count(group()?),
            "elements" => Self::Elements(group()?),
            "tree" => Self::Tree,
            "capture" => Self::Capture(usize::MAX),
            _ => match op.strip_prefix("capture:") {
                Some(n) => Self::Capture(n.parse().map_err(|e| format!("{op}: {e}"))?),
                None => {
                    return Err(format!(
                        "unknown op {op:?}: expected first, exists, count, elements, tree, \
                         capture or capture:N"
                    ))
                }
            },
        })
    }

    pub fn group(&self) -> Option<&SelectorGroup> {
        match self {
            Self::First(g) | Self::Exists(g) | Self::Count(g) | Self::Elements(g) => Some(g),
            Self::Tree | Self::Capture(_) => None,
        }
    }

    pub fn limit(&self) -> Option<usize> {
        matches!(self, Self::First(_) | Self::Exists(_)).then_some(1)
    }

    /// Whether matches must be returned as complete snapshots.
    pub fn hydrates(&self) -> bool {
        matches!(self, Self::First(_) | Self::Elements(_))
    }

    pub fn answer(&self, matches: Vec<usize>) -> Answer {
        if self.hydrates() {
            Answer::Nodes(matches)
        } else {
            Answer::Count(matches.len())
        }
    }

    /// The right answer, from core's reference resolver.
    pub fn oracle(&self, tree: &SimTree) -> Result<Answer, String> {
        let Some(group) = self.group() else {
            return Ok(match self {
                Self::Capture(n) => {
                    let mut order = vec![0];
                    let mut at = 0;
                    while at < order.len() && order.len() < *n {
                        order.extend(&tree.nodes[order[at]].children);
                        at += 1;
                    }
                    order.truncate(*n);
                    Answer::Nodes(order)
                }
                _ => Answer::Nodes((0..tree.len()).collect()),
            });
        };
        let hits = find_elements_in_tree_group(
            |parent| {
                let children = &tree.nodes[parent.map_or(0, |p| p.handle as usize - 1)].children;
                Ok(children
                    .iter()
                    .map(|id| tree.nodes[*id].data.clone())
                    .collect())
            },
            Some(&tree.nodes[0].data),
            group,
            self.limit(),
            None,
        )
        .map_err(|e| e.to_string())?;
        Ok(self.answer(hits.iter().map(|hit| hit.handle as usize - 1).collect()))
    }
}
