//! `cargo run --release -p xa11y-sim -- help`

use std::process::ExitCode;
use xa11y_sim::engine::Usage;
use xa11y_sim::op::Op;
use xa11y_sim::tree::SimTree;
use xa11y_sim::validate::{calibrate, machine_speed, Recording};
use xa11y_sim::{strategies, Platform, Profiles};

const HELP: &str = "\
Estimate what an xa11y query costs on each platform, per strategy.

  run --op OP [--query SELECTOR] [--tree TREE] [--platform PLATFORM]
      [--profile FILE] [--calls]
  suite [--platform PLATFORM]    the desktop performance queries
  validate                       compare with recorded CI runs
  calibrate                      refit the Linux and macOS costs

  OP        first, exists, count, elements, tree, capture, capture:N
  TREE      library (default), form, wide:N, deep:N,
            uniform:NODES,FANOUT,SPARSITY, or a JSON file of nested
            {role, name, value, children}
  PLATFORM  linux, macos, windows-qt, windows-wpf, or all (default)
";

struct Args {
    tree: String,
    op: Option<String>,
    query: Option<String>,
    platforms: Vec<Platform>,
    profiles: Profiles,
    calls: bool,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut out = Args {
        tree: "library".into(),
        op: None,
        query: None,
        platforms: Platform::ALL.to_vec(),
        profiles: Profiles::builtin()?,
        calls: false,
    };
    while let Some(flag) = args.next() {
        if flag == "--calls" {
            out.calls = true;
            continue;
        }
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--tree" => out.tree = value,
            "--op" => out.op = Some(value),
            "--query" => out.query = Some(value),
            "--profile" => {
                let text = std::fs::read_to_string(&value).map_err(|e| format!("{value}: {e}"))?;
                out.profiles = Profiles::parse(&text)?;
            }
            "--platform" if value == "all" => {}
            "--platform" => {
                let known = Platform::ALL.into_iter().find(|p| p.name() == value);
                out.platforms = vec![known.ok_or_else(|| format!("unknown platform {value:?}"))?];
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(out)
}

/// Print one table per platform. False if any strategy got the answer wrong.
fn table(args: &Args, op: &Op) -> Result<bool, String> {
    let mut right = true;
    for &platform in &args.platforms {
        let tree = SimTree::parse(&args.tree, platform.flavor())?;
        let expected = op.oracle(&tree)?;
        println!("{} ({}, {} nodes)", platform.name(), tree.label, tree.len());
        let mut baseline: Option<Usage> = None;
        for strategy in strategies(platform) {
            if !strategy.applies(op) {
                continue;
            }
            let (answer, usage) = strategy.simulate(platform, &tree, &args.profiles, op)?;
            let base = baseline.get_or_insert_with(|| usage.clone());
            let verdict = if answer == expected {
                ""
            } else {
                right = false;
                "  WRONG ANSWER"
            };
            println!(
                "  {:<19} {:>9.1} ms {:>7} calls {:>6.2}x  {:<12} {}{verdict}",
                strategy.name,
                usage.ms,
                usage.total_calls(),
                base.ms / usage.ms,
                format!("{:?}", strategy.basis).to_lowercase(),
                strategy.summary,
            );
            if args.calls {
                for (name, count) in &usage.calls {
                    println!("      {name:<20} {count:>7}");
                }
            }
        }
    }
    Ok(right)
}

const SUITE: [(&str, Option<&str>); 9] = [
    ("first", Some(r#"button[name="OK"]"#)),
    ("first", Some(r#"button[name="End of library"]"#)),
    ("exists", Some(r#"button[name="Missing track"]"#)),
    ("count", Some(r#"button[name*="Play track"]"#)),
    ("first", Some(r#"[name="Album 594"] button"#)),
    ("elements", Some(r#"button[name*="Play track"], link"#)),
    ("tree", None),
    ("capture:32", None),
    ("capture", None),
];

fn validate(profiles: &Profiles) -> Result<(), String> {
    for (label, recording) in [
        ("fitted", Recording::fit()?),
        ("held out", Recording::holdout()?),
    ] {
        println!("{label}: {}", recording.source);
        for platform in [Platform::Linux, Platform::MacOS] {
            let rows = recording.compare(platform, profiles)?;
            let speed = machine_speed(&rows);
            println!("  {} (machine {speed:.2}x the profile)", platform.name());
            println!(
                "    {:<18} {:>9} {:>9} {:>6} {:>9} {:>9}",
                "", "recorded", "simulated", "error", "calls", "simulated"
            );
            for row in rows {
                let ms = row.ms * speed;
                println!(
                    "    {:<18} {:>9.1} {:>9.1} {:>5.0}% {:>9} {:>9}",
                    row.recorded.name,
                    row.recorded.ms,
                    ms,
                    100.0 * (ms / row.recorded.ms - 1.0),
                    row.recorded.calls.values().sum::<u64>(),
                    row.calls,
                );
            }
        }
    }
    println!("Windows has no large-tree recording; see README.md.");
    Ok(())
}

fn main_inner() -> Result<bool, String> {
    let mut argv = std::env::args().skip(1);
    let command = argv.next().unwrap_or_else(|| "help".into());
    let args = parse(argv)?;
    match command.as_str() {
        "help" | "--help" | "-h" => print!("{HELP}"),
        "run" => {
            let op = args.op.as_deref().ok_or("run needs --op")?;
            return table(&args, &Op::parse(op, args.query.as_deref())?);
        }
        "suite" => {
            let mut right = true;
            for (op, query) in SUITE {
                println!("\n{op} {}", query.unwrap_or_default());
                right &= table(&args, &Op::parse(op, query)?)?;
            }
            return Ok(right);
        }
        "validate" => validate(&args.profiles)?,
        "calibrate" => {
            let fit = |platform| calibrate(platform, &args.profiles);
            let (linux, macos) = std::thread::scope(|scope| {
                let linux = scope.spawn(|| fit(Platform::Linux));
                let macos = fit(Platform::MacOS);
                let linux = linux.join().map_err(|_| "the Linux fit panicked");
                (linux, macos)
            });
            println!("{:#?}\n{:#?}", linux??.linux, macos?.macos);
        }
        _ => return Err(format!("unknown command {command:?}\n\n{HELP}")),
    }
    Ok(true)
}

fn main() -> ExitCode {
    match main_inner() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            eprintln!("xa11y-sim: {message}");
            ExitCode::from(2)
        }
    }
}
