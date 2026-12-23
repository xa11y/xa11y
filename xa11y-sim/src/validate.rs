//! Comparison with, and fitting to, recorded CI measurements.

use crate::op::Op;
use crate::tree::SimTree;
use crate::{strategies, Platform, Profiles};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
pub struct Recorded {
    pub name: String,
    op: String,
    query: Option<String>,
    pub ms: f64,
    calls: BTreeMap<String, u64>,
}

#[derive(Deserialize)]
pub struct Recording {
    pub source: String,
    /// The strategy that models the version recorded.
    pub strategy: String,
    #[serde(default)]
    linux: Vec<Recorded>,
    #[serde(default)]
    macos: Vec<Recorded>,
    #[serde(default)]
    windows: Vec<Recorded>,
}

pub struct Row<'a> {
    pub recorded: &'a Recorded,
    pub ms: f64,
    pub calls: u64,
}

impl Recorded {
    /// Calls that reach the application. A cached UIA element answers
    /// `GetRuntimeId` itself, in about a microsecond.
    pub fn total_calls(&self) -> u64 {
        let native = self
            .calls
            .iter()
            .filter(|(name, _)| *name != "GetRuntimeId");
        native.map(|(_, count)| count).sum()
    }
}

impl Recording {
    /// Every checked-in run, with what it is used for.
    pub fn all() -> Result<[(&'static str, Self); 4], String> {
        Ok([
            ("fitted", Self::fit()?),
            ("held out", Self::holdout()?),
            ("current", Self::current()?),
            ("Windows before", Self::windows_before()?),
        ])
    }

    /// Windows before it read Chromium windows whole. The run was of a later
    /// version than 0.17, which differs in descendant queries only, so the
    /// recording leaves that one out.
    pub fn windows_before() -> Result<Self, String> {
        Self::parse(include_str!("../recorded/windows-before.json"))
    }

    /// What production does now. Never fitted automatically: `calibrate` uses
    /// `fit` alone.
    pub fn current() -> Result<Self, String> {
        Self::parse(include_str!("../recorded/current.json"))
    }

    /// The run of 0.17 `calibrate` fits.
    pub fn fit() -> Result<Self, String> {
        Self::parse(include_str!("../recorded/fit.json"))
    }

    /// A run on slower machines from an earlier commit, never fitted.
    pub fn holdout() -> Result<Self, String> {
        Self::parse(include_str!("../recorded/holdout.json"))
    }

    fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| format!("recording: {e}"))
    }

    fn rows(&self, platform: Platform) -> &[Recorded] {
        match platform {
            Platform::Linux => &self.linux,
            Platform::MacOS => &self.macos,
            Platform::WindowsChromium => &self.windows,
            Platform::WindowsQt | Platform::WindowsWpf => &[],
        }
    }

    pub fn compare(&self, platform: Platform, profiles: &Profiles) -> Result<Vec<Row<'_>>, String> {
        let tree = SimTree::library(platform.flavor());
        let mut known = strategies(platform).into_iter();
        let model = known
            .find(|s| s.name == self.strategy)
            .ok_or("nothing models the recorded version")?;
        self.rows(platform)
            .iter()
            .map(|recorded| {
                let op = Op::parse(&recorded.op, recorded.query.as_deref())?;
                let (_, usage) = model.simulate(platform, &tree, profiles, &op)?;
                Ok(Row {
                    recorded,
                    ms: usage.ms,
                    calls: usage.total_calls(),
                })
            })
            .collect()
    }
}

/// How much slower the recorded machine was than the profile's, overall.
pub fn machine_speed(rows: &[Row]) -> f64 {
    let logs = rows.iter().map(|r| (r.recorded.ms / r.ms).ln());
    (logs.sum::<f64>() / rows.len() as f64).exp()
}

/// The costs a recording can say something about, in a fixed order.
fn knobs(platform: Platform, p: &mut Profiles) -> Vec<&mut f64> {
    match platform {
        Platform::Linux => {
            let c = &mut p.linux;
            // Not `call`: only one-at-a-time and pipelined timings together
            // separate it from latency, and no recording has the second.
            vec![&mut c.latency, &mut c.name, &mut c.get_text]
        }
        Platform::MacOS => {
            let c = &mut p.macos;
            vec![
                &mut c.latency,
                &mut c.attribute,
                &mut c.batch,
                &mut c.batched,
                &mut c.actions,
            ]
        }
        Platform::WindowsChromium | Platform::WindowsQt | Platform::WindowsWpf => Vec::new(),
    }
}

/// Search for the costs that best reproduce the fitting run, in relative
/// error, by coordinate descent from the current profile.
///
/// Nine totals cannot separate five costs: latency trades against service
/// time almost freely. A small penalty on leaving the starting values keeps
/// the ones the data does not constrain where they were, instead of at zero.
pub fn calibrate(platform: Platform, start: &Profiles) -> Result<Profiles, String> {
    const PULL: f64 = 0.02;
    let recording = Recording::fit()?;
    let mut best = start.clone();
    let origin: Vec<f64> = knobs(platform, &mut best).iter().map(|c| **c).collect();
    if origin.is_empty() {
        return Err("there is no recording to fit Windows to".into());
    }
    let score = |p: &mut Profiles| -> Result<f64, String> {
        let moved = knobs(platform, p)
            .iter()
            .zip(&origin)
            .map(|(cost, from)| (**cost / from).ln().powi(2))
            .sum::<f64>();
        let rows = recording.compare(platform, p)?;
        let square = |r: &Row| (r.ms / r.recorded.ms).ln().powi(2);
        Ok(rows.iter().map(square).sum::<f64>() + PULL * moved)
    };
    let mut lowest = score(&mut best)?;
    let mut step = 1.4;
    while step > 1.02 {
        let mut improved = false;
        for knob in 0..origin.len() {
            for factor in [step, 1.0 / step] {
                let mut next = best.clone();
                *knobs(platform, &mut next)[knob] *= factor;
                let total = score(&mut next)?;
                if total < lowest - 1e-4 {
                    (best, lowest, improved) = (next, total, true);
                }
            }
        }
        if !improved {
            step = f64::sqrt(step);
        }
    }
    Ok(best)
}
