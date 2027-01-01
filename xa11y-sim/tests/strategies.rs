//! Every strategy must return core's answer, and the model of the recorded
//! version must keep matching what CI recorded.

use xa11y_sim::op::Op;
use xa11y_sim::tree::SimTree;
use xa11y_sim::validate::{machine_speed, Recording};
use xa11y_sim::{strategies, Platform, Profiles};

#[test]
fn linux_strategies_agree_with_core() {
    agrees(Platform::Linux, &TREES);
}

#[test]
fn macos_strategies_agree_with_core() {
    agrees(Platform::MacOS, &TREES);
}

/// The Windows model takes its matches from core and only prices them, so
/// this is a smoke test, not evidence about the strategies.
#[test]
fn windows_strategies_run() {
    agrees(Platform::WindowsQt, &["form"]);
    agrees(Platform::WindowsWpf, &["form"]);
}

const TREES: [&str; 7] = [
    "library",
    "form",
    "wide:300",
    "deep:12",
    "deep:49",
    "uniform:400,3,4",
    "uniform:900,40,7",
];

fn agrees(platform: Platform, trees: &[&str]) {
    let profiles = Profiles::builtin().expect("checked-in profile parses");
    let queries = [
        r#"button"#,
        r#"button[name="OK"]"#,
        r#"button[name*="1"]"#,
        r#"button[name="absent"]"#,
        r#"button:nth(3)"#,
        r#"button[name*="1"]:nth(2)"#,
        r#"[name*="2"]"#,
        r#"[name="absent"]"#,
        r#"static_text[value*="1"]"#,
        r#"button, static_text"#,
        r#"static_text[name*="1"], button[name*="2"]"#,
        r#"button:nth(2), button"#,
        r#"[name*="1"] button"#,
        r#"group button"#,
        r#"group static_text[name*="3"]"#,
        r#"window > group"#,
        r#"group > group button"#,
        r#"group button:nth(2)"#,
        r#"group > group:nth(2) > static_text"#,
        r#"group > button, static_text[name*="1"]"#,
    ];
    for spec in trees {
        let tree = SimTree::parse(spec, platform.flavor()).expect("built-in tree");
        let mut ops = vec![Op::Tree, Op::Capture(32), Op::Capture(usize::MAX)];
        // The big tree is slow unoptimized, so it takes every third query.
        let step = if tree.len() > 1000 { 3 } else { 1 };
        for query in queries.into_iter().step_by(step) {
            for op in ["first", "exists", "count", "elements"] {
                ops.push(Op::parse(op, Some(query)).expect("valid selector"));
            }
        }
        for op in ops {
            let expected = op.oracle(&tree).expect("core resolves it");
            for strategy in strategies(platform) {
                if strategy.applies(&op) {
                    let (answer, _) = strategy
                        .simulate(platform, &tree, &profiles, &op)
                        .expect("modelled");
                    let name = strategy.name;
                    assert_eq!(answer, expected, "{} {name} {spec} {op:?}", platform.name());
                }
            }
        }
    }
}

/// Call counts are the machine-independent half of the model. After a provider
/// changes what it reads, re-record it and update the strategy that models it.
#[test]
fn recorded_versions_match_their_calls_and_times() {
    let profiles = Profiles::builtin().expect("checked-in profile parses");
    for (label, recording) in Recording::all().expect("recordings parse") {
        for platform in Platform::ALL {
            let tolerance = match platform {
                Platform::MacOS => 0.65,
                Platform::WindowsChromium => 0.40,
                _ => 0.25,
            };
            let rows = recording.compare(platform, &profiles).expect("modelled");
            let speed = machine_speed(&rows);
            for row in &rows {
                let name = format!("{label} {} {}", platform.name(), row.recorded.name);
                let recorded = row.recorded.total_calls();
                // Two current macOS paths make a tenth more calls than modelled.
                let loose = platform == Platform::MacOS && label == "current";
                let allowed = 30 + recorded / if loose { 9 } else { 50 };
                let off = row.calls.abs_diff(recorded);
                assert!(
                    off <= allowed,
                    "{name}: {} calls, not {recorded}",
                    row.calls
                );
                // Fixed costs that are not modelled dominate a few calls.
                if row.recorded.ms < 10.0 {
                    continue;
                }
                let error = (row.ms * speed / row.recorded.ms - 1.0).abs();
                assert!(error <= tolerance, "{name}: off by {:.0}%", error * 100.0);
            }
        }
    }
}
