//! Query planning shared by native providers. Planning only inspects the parsed
//! selector and caller-supplied facts. It neither reads nor retains UI data.

use crate::SelectorGroup;

/// State copied down a DFS branch for a two-stage descendant query.
/// Each matching ancestor starts a fresh relative depth budget.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Descendant<'a> {
    head: &'a crate::selector::SimpleSelector,
    tail: &'a crate::selector::SimpleSelector,
    anchors: u64,
    max: u32,
}

impl<'a> Descendant<'a> {
    pub fn compile(group: &'a SelectorGroup, max: u32) -> Option<Self> {
        if max >= u64::BITS {
            return None;
        }
        let [clause] = group.clauses.as_slice() else {
            return None;
        };
        let [head, tail] = clause.segments.as_slice() else {
            return None;
        };
        if tail.combinator != crate::selector::Combinator::Descendant
            || [head, tail].iter().any(|s| {
                s.simple.nth.is_some()
                    || s.simple
                        .filters
                        .iter()
                        .any(|f| !matches!(f.attr.as_str(), "name" | "role"))
            })
        {
            return None;
        }
        Some(Self {
            head: &head.simple,
            tail: &tail.simple,
            anchors: 0,
            max,
        })
    }

    /// What the query returns.
    pub fn tail(self) -> &'a crate::selector::SimpleSelector {
        self.tail
    }

    /// Answer the query below `root` in one walk of `children`, in the order
    /// the general engine returns: by matching ancestor, then document order.
    /// An element listed twice under one handle is returned once.
    pub fn resolve(
        self,
        root: &crate::ElementData,
        mut children: impl FnMut(Option<&crate::ElementData>) -> crate::Result<Vec<crate::ElementData>>,
    ) -> crate::Result<Vec<crate::ElementData>> {
        let hits = self.walk(root, 0, &mut children)?;
        let mut seen = std::collections::HashSet::new();
        Ok(hits
            .into_iter()
            .map(|(_, hit)| hit)
            .filter(|hit| seen.insert(hit.handle))
            .collect())
    }

    fn walk(
        self,
        parent: &crate::ElementData,
        depth: u32,
        children: &mut impl FnMut(Option<&crate::ElementData>) -> crate::Result<Vec<crate::ElementData>>,
    ) -> crate::Result<Vec<(usize, crate::ElementData)>> {
        let mut hits = Vec::new();
        if depth > self.max && self.anchor(depth).is_none() {
            return Ok(hits);
        }
        let listed = match children(Some(parent)) {
            // As `selector::skipping_removed`. Depth 0 is the caller's root.
            Err(crate::Error::ElementStale {
                reason: crate::StaleReason::Removed,
                ..
            }) if depth > 0 => Vec::new(),
            listed => listed?,
        };
        for child in listed {
            let mut below = self;
            if depth <= self.max && crate::selector::matches_simple(&child, self.head) {
                below = self.anchored(depth);
            }
            let anchor = self
                .anchor(depth)
                .filter(|_| crate::selector::matches_simple(&child, self.tail));
            let nested = below.walk(&child, depth + 1, children)?;
            hits.extend(anchor.map(|anchor| (anchor, child)));
            hits.extend(nested);
        }
        Self::merge(depth, &mut hits);
        Ok(hits)
    }

    pub fn target(self, depth: u32) -> Option<&'a crate::selector::SimpleSelector> {
        self.anchor(depth).map(|_| self.tail)
    }

    pub fn anchored(self, depth: u32) -> Self {
        Self {
            anchors: self.anchors | (1 << depth),
            ..self
        }
    }

    /// The earliest matching ancestor still in range owns this hit.
    pub fn anchor(self, depth: u32) -> Option<usize> {
        let first = depth.saturating_sub(self.max + 1);
        let active = self.anchors & u64::MAX.checked_shl(first).unwrap_or(0);
        (active != 0).then(|| active.trailing_zeros() as usize)
    }

    /// Earlier ancestors take precedence over nested anchors even if the
    /// latter reach deeper nodes first. Within a subtree, preserve DFS order
    /// for peers. At the root every tag becomes clause zero.
    pub fn merge<T>(depth: u32, hits: &mut [(usize, T)]) {
        for (tag, _) in &mut *hits {
            *tag = (*tag).min(depth as usize);
        }
        hits.sort_by_key(|(tag, _)| *tag);
    }
}

#[test]
fn descendant_budgets_are_local_to_each_branch() {
    let group = SelectorGroup::parse("group[name=\"Library\"] button").unwrap();
    let path = Descendant::compile(&group, 1).unwrap();
    let child = path.anchored(1);
    assert!(path.target(2).is_none());
    assert!(child.target(3).is_some());
    assert!(child.target(4).is_none());
    let nested = path.anchored(0).anchored(1);
    let mut hits = [
        (nested.anchor(3).unwrap(), "deep"),
        (nested.anchor(2).unwrap(), "later sibling"),
    ];
    Descendant::merge(1, &mut hits);
    Descendant::merge(0, &mut hits);
    assert_eq!(hits, [(0, "later sibling"), (0, "deep")]);
    assert!(Descendant::compile(&group, 64).is_none());
    for selector in [
        "group > button",
        "group:nth(2) button",
        "group button, link",
        "group button link",
    ] {
        assert!(Descendant::compile(&SelectorGroup::parse(selector).unwrap(), 1).is_none());
    }
}

#[test]
fn a_node_removed_during_the_one_walk_has_no_children() {
    use crate::{ElementData, Error, Role, StaleReason};
    let group = SelectorGroup::parse("group button").unwrap();
    let node = |role, handle| {
        let mut data = ElementData::for_role(role);
        data.handle = handle;
        data
    };
    let find = |stale: u64, reason| {
        Descendant::compile(&group, 5)
            .unwrap()
            .resolve(&node(Role::Window, 1), |parent| {
                match parent.unwrap().handle {
                    handle if handle == stale => Err(Error::stale(reason, "node")),
                    1 => Ok(vec![node(Role::Group, 2)]),
                    2 => Ok(vec![node(Role::List, 3), node(Role::Button, 4)]),
                    _ => Ok(vec![]),
                }
            })
    };
    let found = find(3, StaleReason::Removed).unwrap();
    assert_eq!(found.iter().map(|d| d.handle).collect::<Vec<_>>(), [4]);
    for (stale, reason) in [(1, StaleReason::Removed), (3, StaleReason::Evicted)] {
        assert!(matches!(
            find(stale, reason),
            Err(Error::ElementStale { .. })
        ));
    }
}

/// One walk returns what the general engine does, whatever the nesting.
#[test]
fn descendant_walk_matches_the_general_engine() {
    use crate::selector::find_elements_in_tree_group;
    use crate::{ElementData, Role};
    // A repeatable shape with matches nested in matches: each node's parent
    // is an earlier one.
    let mut seed = 7usize;
    let mut next = |n: usize| {
        seed = (seed * 1_103_515_245 + 12_345) % (1 << 31);
        (seed >> 8) % n
    };
    let nodes: Vec<(usize, ElementData)> = (0..160)
        .map(|i| {
            let role = [Role::Group, Role::Button, Role::Link][next(3)];
            let mut data = ElementData::for_role(role);
            data.name = Some(format!("n{}", next(3)));
            data.handle = i as u64;
            (next(i.max(1)), data)
        })
        .collect();
    let children = |parent: Option<&ElementData>| {
        let parent = parent.map_or(0, |p| p.handle as usize);
        let below = nodes.iter().enumerate().skip(1);
        Ok(below
            .filter(|(_, (p, _))| *p == parent)
            .map(|(_, (_, data))| data.clone())
            .collect::<Vec<_>>())
    };
    let root = &nodes[0].1;
    let mut found = 0;
    for selector in [
        "group button",
        "group group",
        r#"[name="n1"] link"#,
        r#"group[name="n2"] [name="n2"]"#,
        "* button",
        "slider button",
    ] {
        let group = SelectorGroup::parse(selector).unwrap();
        for max in [0, 1, 2, 5, crate::MAX_TREE_DEPTH] {
            let handles =
                |hits: Vec<ElementData>| hits.iter().map(|h| h.handle).collect::<Vec<_>>();
            let path = Descendant::compile(&group, max).expect(selector);
            let one_walk = handles(path.resolve(root, children).unwrap());
            let general =
                find_elements_in_tree_group(children, Some(root), &group, None, Some(max)).unwrap();
            assert_eq!(one_walk, handles(general), "{selector}, depth {max}");
            found += one_walk.len();
        }
    }
    assert!(found > 100);
}

/// The result the executor owes its caller. Existence uses a bounded count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum QueryOutput {
    Elements,
    Count,
}

/// The ordinary resolver and the alternative that matches projected records.
/// For element output a projected executor must return complete, live matches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(
    clippy::exhaustive_enums,
    reason = "Providers must implement each selected strategy."
)]
pub enum ReadStrategy {
    ResolveElements,
    Projected,
}

/// Inputs shared by legality checks and cost estimates. Providers validate
/// hand-built selectors at their normal entry point before planning.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Query<'a> {
    pub group: &'a SelectorGroup,
    pub output: QueryOutput,
    pub limit: Option<usize>,
    estimated_costs: Option<(u64, u64)>,
}

impl<'a> Query<'a> {
    pub fn new(group: &'a SelectorGroup, output: QueryOutput, limit: Option<usize>) -> Self {
        Self {
            group,
            output,
            limit,
            estimated_costs: None,
        }
    }

    /// Relative costs inferred from a completed observation of the same query.
    /// Estimates rank eligible strategies; they never affect match evaluation.
    pub fn with_estimated_costs(mut self, resolve: u64, projected: u64) -> Self {
        self.estimated_costs = Some((resolve, projected));
        self
    }

    /// Bound for a native walk which collects every clause's first segment
    /// before narrowing and ordering its union. A streaming ordered-union
    /// executor can apply the outer limit directly instead.
    fn first_stage_limit(self) -> Option<usize> {
        let [clause] = self.group.clauses.as_slice() else {
            return None;
        };
        let first = clause.segments.first()?;
        let outer = self.limit.filter(|_| clause.segments.len() == 1);
        outer.max(first.simple.nth)
    }

    /// Can a flat projected walk evaluate every clause? The provider supplies
    /// the fields its records actually contain. Role matching, including
    /// platform roles, must already be supported by that walk.
    pub fn covered_by(self, supports_field: impl Fn(&str) -> bool, supports_nth: bool) -> bool {
        self.group.clauses.iter().all(|clause| {
            let [segment] = clause.segments.as_slice() else {
                return false;
            };
            (supports_nth || segment.simple.nth.is_none())
                && segment
                    .simple
                    .filters
                    .iter()
                    .all(|f| supports_field(&f.attr))
        })
    }
}

/// Physical choices consumed by native executors. The stage bound applies to
/// collectors that narrow and merge after their first traversal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ExecutionPlan {
    pub strategy: ReadStrategy,
    pub first_stage_limit: Option<usize>,
}

/// Plan a native query from the legal reads the provider offers for this
/// scope. All providers use the same production cost policy. An empty set
/// of alternatives still receives the shared traversal-limit analysis.
pub fn plan_query(
    query: Query<'_>,
    alternatives: impl IntoIterator<Item = ReadStrategy>,
) -> ExecutionPlan {
    choose_plan(query, alternatives, read_cost)
}

// Relative ranks retain the measured sparse/dense crossover. Replace this
// policy independently of which native reads are semantically eligible.
fn read_cost(query: Query<'_>, strategy: ReadStrategy) -> u64 {
    if let Some((resolve, projected)) = query.estimated_costs {
        return match strategy {
            ReadStrategy::ResolveElements => resolve,
            ReadStrategy::Projected => projected,
        };
    }
    match strategy {
        ReadStrategy::ResolveElements => 1,
        ReadStrategy::Projected => {
            let sparse = query.output == QueryOutput::Count
                || query.limit.is_some_and(|limit| limit <= 2)
                || query.group.clauses.iter().all(|clause| {
                    clause.segments[0]
                        .simple
                        .filters
                        .iter()
                        .any(|f| f.attr == "name")
                })
                || query.group.clauses.iter().all(|clause| {
                    matches!(
                        clause.segments[0].simple.role,
                        Some(crate::selector::RoleMatch::Normalized(
                            crate::Role::Window | crate::Role::Dialog
                        ))
                    )
                });
            if sparse {
                0
            } else {
                2
            }
        }
    }
}

/// Costs are comparable within a single query. Equal costs keep the ordinary resolver.
fn choose_plan<C: Ord>(
    query: Query<'_>,
    alternatives: impl IntoIterator<Item = ReadStrategy>,
    cost: impl Fn(Query<'_>, ReadStrategy) -> C,
) -> ExecutionPlan {
    let strategy = std::iter::once(ReadStrategy::ResolveElements)
        .chain(alternatives)
        .min_by_key(|strategy| cost(query, *strategy))
        .unwrap_or(ReadStrategy::ResolveElements);
    ExecutionPlan {
        strategy,
        first_stage_limit: query.first_stage_limit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_policy_only_ranks_legal_plans() {
        let group = SelectorGroup::parse("button[name='Save']").unwrap();
        let query = Query::new(&group, QueryOutput::Elements, Some(1));
        let cheap_projection = |_: Query<'_>, strategy| strategy == ReadStrategy::ResolveElements;
        assert_eq!(
            choose_plan(query, [ReadStrategy::Projected], cheap_projection).strategy,
            ReadStrategy::Projected
        );
        assert_eq!(
            choose_plan(query, [ReadStrategy::Projected], |_, s| s
                == ReadStrategy::Projected)
            .strategy,
            ReadStrategy::ResolveElements
        );
        assert_eq!(
            choose_plan(query, [ReadStrategy::Projected], |_, _| 0).strategy,
            ReadStrategy::ResolveElements
        );
        assert_eq!(
            choose_plan(query, [], cheap_projection).strategy,
            ReadStrategy::ResolveElements
        );
    }

    #[test]
    fn native_first_stage_respects_union_narrowing_and_ordinals() {
        for (selector, limit, expected) in [
            ("button", Some(2), Some(2)),
            ("window button", Some(2), None),
            ("window:nth(3) button", Some(1), Some(3)),
            ("button:nth(3)", None, Some(3)),
            ("button:nth(3)", Some(5), Some(5)),
            ("window, button:nth(3)", Some(1), None),
        ] {
            let group = SelectorGroup::parse(selector).unwrap();
            assert_eq!(
                plan_query(Query::new(&group, QueryOutput::Elements, limit), []).first_stage_limit,
                expected,
                "{selector}"
            );
        }
    }
}
