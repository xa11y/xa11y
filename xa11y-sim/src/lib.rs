//! A virtual-time cost model of xa11y's native queries.
//!
//! The planner, selector parser, matcher, descendant walk and result order
//! come from `xa11y-core`. What is modelled is the part that needs a desktop:
//! each provider's traversal, and what every native call costs. See
//! `README.md` for what that does and does not tell you.

pub mod engine;
pub mod linux;
pub mod macos;
pub mod op;
pub mod tree;
pub mod validate;
pub mod walk;
pub mod windows;

use engine::{Sim, Usage};
use op::{Answer, Op};
use serde::Deserialize;
use tree::{Flavor, SimTree};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOS,
    WindowsChromium,
    WindowsQt,
    WindowsWpf,
}

impl Platform {
    pub const ALL: [Self; 5] = [
        Self::Linux,
        Self::MacOS,
        Self::WindowsChromium,
        Self::WindowsQt,
        Self::WindowsWpf,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::MacOS => "macos",
            Self::WindowsChromium => "windows-chromium",
            Self::WindowsQt => "windows-qt",
            Self::WindowsWpf => "windows-wpf",
        }
    }

    pub fn flavor(self) -> Flavor {
        match self {
            Self::Linux => Flavor::Linux,
            Self::MacOS => Flavor::MacOS,
            Self::WindowsChromium | Self::WindowsQt | Self::WindowsWpf => Flavor::Windows,
        }
    }
}

/// Native-call costs per platform, in microseconds.
#[derive(Clone, Debug, Deserialize)]
pub struct Profiles {
    pub linux: linux::Costs,
    pub macos: macos::Costs,
    pub windows_chromium: windows::Costs,
    pub windows_qt: windows::Costs,
    pub windows_wpf: windows::Costs,
}

impl Profiles {
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| format!("profile: {e}"))
    }

    /// The checked-in profile: hosted CI runners, fitted by `calibrate`.
    pub fn builtin() -> Result<Self, String> {
        Self::parse(include_str!("../profiles.json"))
    }
}

/// How far to trust an estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basis {
    /// Production's own path, checked against recorded times and calls.
    Calibrated,
    /// New control flow over native calls whose cost is calibrated.
    Derived,
    /// Depends on a native call timed locally on one toolkit.
    Measured,
    /// Fitted to published timings of far smaller trees.
    Extrapolated,
    /// Depends on a native call nobody has timed.
    Assumed,
}

#[derive(Clone, Copy)]
enum Variant {
    Linux(linux::Options),
    MacOS(macos::Options),
    Windows(windows::Plan),
}

#[derive(Clone, Copy)]
pub struct Strategy {
    pub name: &'static str,
    pub summary: &'static str,
    pub basis: Basis,
    variant: Variant,
}

/// What the recordings in `recorded/` were made with. The strategies that
/// change one thing start from it.
pub const BEFORE: &str = "v0.17";

/// Every strategy for a platform. The first is what production does.
pub fn strategies(platform: Platform) -> Vec<Strategy> {
    let linux = |name, summary, basis, options| Strategy {
        name,
        summary,
        basis,
        variant: Variant::Linux(options),
    };
    let macos = |name, summary, basis, options| Strategy {
        name,
        summary,
        basis,
        variant: Variant::MacOS(options),
    };
    let windows = |name, summary, basis, plan| Strategy {
        name,
        summary,
        basis,
        variant: Variant::Windows(plan),
    };
    match platform {
        Platform::Linux => {
            let before = linux::Options::default();
            vec![
                linux(
                    "current",
                    "what production does on Chromium",
                    Basis::Measured,
                    linux::Options {
                        unbounded_prefetch: true,
                        // 16 visits below the window.
                        probe: Some(18),
                        verified_pushdown: true,
                        workers: Some(16),
                        one_call_text: true,
                        pipelined_dump: true,
                        ..before
                    },
                ),
                linux(BEFORE, "what 0.17 does", Basis::Calibrated, before),
                linux(
                    "unbounded-prefetch",
                    "read ahead past the 60 ms cap",
                    Basis::Derived,
                    linux::Options {
                        unbounded_prefetch: true,
                        ..before
                    },
                ),
                linux(
                    "probe-prefetch",
                    "first/exists: search 64 nodes in order, then read ahead",
                    Basis::Derived,
                    linux::Options {
                        unbounded_prefetch: true,
                        probe: Some(64),
                        ..before
                    },
                ),
                linux(
                    "one-call-text",
                    "GetText(0, -1) without CharacterCount",
                    Basis::Derived,
                    linux::Options {
                        one_call_text: true,
                        ..before
                    },
                ),
                linux(
                    "pipelined-dump",
                    "tree/capture: overlap parents, stop reading at the budget",
                    Basis::Derived,
                    linux::Options {
                        one_call_text: true,
                        pipelined_dump: true,
                        ..before
                    },
                ),
                linux(
                    "role-pushdown",
                    "Collection.GetMatches by role, then names of those nodes",
                    Basis::Measured,
                    linux::Options {
                        role_pushdown: true,
                        ..before
                    },
                ),
            ]
        }
        Platform::MacOS => {
            let before = macos::Options::default();
            vec![
                macos(
                    "current",
                    "what production does",
                    Basis::Derived,
                    macos::Options {
                        batch_names: true,
                        batch_children: true,
                        one_batch_capture: true,
                        parallel_hits: true,
                    },
                ),
                macos(BEFORE, "what 0.17 does", Basis::Calibrated, before),
                macos(
                    "batched-names",
                    "name fields in the listing batch when every name is needed",
                    Basis::Derived,
                    macos::Options {
                        batch_names: true,
                        ..before
                    },
                ),
                macos(
                    "children-in-batch",
                    "tree: AXChildren in the batch that lists a node",
                    Basis::Derived,
                    macos::Options {
                        batch_children: true,
                        ..before
                    },
                ),
                macos(
                    "one-batch-capture",
                    "capture: one batch per node, stopping at the budget",
                    Basis::Derived,
                    macos::Options {
                        one_batch_capture: true,
                        ..before
                    },
                ),
                macos(
                    "parallel-hits",
                    "snapshot matches concurrently",
                    Basis::Derived,
                    macos::Options {
                        parallel_hits: true,
                        ..before
                    },
                ),
            ]
        }
        Platform::WindowsChromium | Platform::WindowsQt | Platform::WindowsWpf => {
            let known = if platform == Platform::WindowsChromium {
                Basis::Calibrated
            } else {
                Basis::Extrapolated
            };
            vec![
                windows(
                    "current",
                    "what production does on a first run",
                    known,
                    windows::Plan::Production,
                ),
                windows(BEFORE, "what 0.17 does", known, windows::Plan::Before),
                windows(
                    "current-warm",
                    "the same with this query's hit count remembered",
                    known,
                    windows::Plan::Warm,
                ),
                windows(
                    "full-walk",
                    "every property of every child list",
                    known,
                    windows::Plan::Full,
                ),
                windows(
                    "projected-walk",
                    "role/name records per child list",
                    known,
                    windows::Plan::Projected,
                ),
                windows(
                    "packet",
                    "one role/name subtree packet, compound selectors too",
                    known,
                    windows::Plan::Packet,
                ),
                windows(
                    "condition-pushdown",
                    "FindAllBuildCache with the selector as a condition",
                    Basis::Assumed,
                    windows::Plan::Condition,
                ),
            ]
        }
    }
}

impl Strategy {
    /// Whether this strategy changes anything for `op`, so that a table does
    /// not list the current plan under several names.
    pub fn applies(&self, op: &Op) -> bool {
        if ["current", BEFORE].contains(&self.name) {
            return true;
        }
        let query = op.group().is_some();
        let dump = !query;
        let every_name = op.group().is_some_and(|g| {
            walk::heads(g)
                .iter()
                .any(|c| c.role.is_none() && c.filters.iter().any(|f| f.attr == "name"))
        });
        match self.variant {
            Variant::Linux(o) => {
                if o.role_pushdown {
                    linux::can_push_down(op)
                } else if o.probe.is_some() {
                    query && op.limit() == Some(1) && op.group().is_some_and(walk::is_flat)
                } else if o.unbounded_prefetch {
                    let first = op.limit() == Some(1) && op.group().is_some_and(walk::is_flat);
                    query && !first
                } else if o.pipelined_dump {
                    dump
                } else if o.one_call_text {
                    dump || op.hydrates() && op.limit().is_none()
                } else {
                    true
                }
            }
            Variant::MacOS(o) => {
                if o.batch_names {
                    every_name
                } else if o.batch_children {
                    matches!(op, Op::Tree)
                } else if o.one_batch_capture {
                    matches!(op, Op::Capture(_))
                } else if o.parallel_hits {
                    op.hydrates() && op.limit().is_none()
                } else {
                    true
                }
            }
            Variant::Windows(plan) => match plan {
                windows::Plan::Production | windows::Plan::Before => true,
                windows::Plan::Warm => op.hydrates() && op.limit().is_none(),
                windows::Plan::Full => query,
                windows::Plan::Projected | windows::Plan::Packet | windows::Plan::Condition => {
                    windows::metadata_only(op)
                }
            },
        }
    }

    pub fn simulate(
        &self,
        platform: Platform,
        tree: &SimTree,
        profiles: &Profiles,
        op: &Op,
    ) -> Result<(Answer, Usage), String> {
        let (answer, usage) = match self.variant {
            Variant::Linux(options) => {
                let costs = &profiles.linux;
                let sim = Sim::new(options.workers.unwrap_or(costs.workers), costs.latency);
                sim.run(linux::run(&sim, tree, costs, op, options))
            }
            Variant::MacOS(options) => {
                let costs = &profiles.macos;
                let sim = Sim::new(costs.workers, costs.latency);
                sim.run(macos::run(&sim, tree, costs, op, options))
            }
            Variant::Windows(plan) => {
                let costs = match platform {
                    Platform::WindowsChromium => &profiles.windows_chromium,
                    Platform::WindowsQt => &profiles.windows_qt,
                    _ => &profiles.windows_wpf,
                };
                let sim = Sim::new(1, costs.latency);
                sim.run(windows::run(&sim, tree, costs, op, plan))
            }
        };
        Ok((answer?, usage))
    }
}
