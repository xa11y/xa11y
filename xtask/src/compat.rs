//! Compatibility checks for the published Rust API.
//!
//! Two tools, because each misses what the other sees:
//!
//! * [`check_semver`] runs `cargo-semver-checks` against the last release.
//!   It knows which changes are breaking, but does not compare types: a
//!   parameter going from `Rect` to `impl Into<CaptureRegion>` passes.
//! * [`check_public_api`] compares the API with a committed snapshot that
//!   spells out every signature. It cannot judge a change, only show it, so a
//!   removed or altered line lands in the diff a reviewer reads.
//!
//! The policy they enforce is `docs/.../reference/compatibility.mdx`.

use std::path::Path;
use std::process::Command;

/// Pinned: a new release of either tool may add lints or reformat its output,
/// and that must not turn CI red without a commit here.
const SEMVER_CHECKS_VERSION: &str = "0.52.0";
const PUBLIC_API_VERSION: &str = "0.53.0";

/// `xa11y` re-exports `xa11y-core`, and neither tool follows a re-export into
/// another crate, so both are checked.
const PACKAGES: &[&str] = &["xa11y-core", "xa11y"];

const SNAPSHOT_DIR: &str = "bindings/public-api";

fn workspace_manifest(root: &Path) -> Result<toml::Value, String> {
    let path = root.join("Cargo.toml");
    let src = std::fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    toml::from_str(&src).map_err(|e| format!("could not parse {}: {e}", path.display()))
}

/// The current version, and the version `allow-breaking-since` names if any.
fn versions(manifest: &toml::Value) -> Result<(String, Option<String>), String> {
    let workspace = manifest.get("workspace").ok_or("no [workspace]")?;
    let version = workspace
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .ok_or("[workspace.package] has no version")?;
    let since = workspace
        .get("metadata")
        .and_then(|m| m.get("compat"))
        .and_then(|c| c.get("allow-breaking-since"))
        .and_then(|v| v.as_str());
    Ok((version.to_string(), since.map(String::from)))
}

/// Whether the next release is already committed to being a breaking one.
///
/// The marker names the release it breaks from, so it expires by itself: once
/// that release ships, the workspace version moves on and the check bites again.
fn breaking_allowed(version: &str, since: Option<&str>) -> bool {
    since == Some(version)
}

/// The smallest level that may carry a breaking change: Cargo and npm treat a
/// 0.x minor as incompatible, so before 1.0 that is enough.
fn breaking_level(version: &str) -> &'static str {
    if version.starts_with("0.") {
        "minor"
    } else {
        "major"
    }
}

fn installed(tool: &str, args: &[&str], version: &str) -> Result<(), String> {
    let out = Command::new("cargo").args(args).output();
    let found = match &out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    };
    if found.split_whitespace().any(|w| w == version) {
        return Ok(());
    }
    Err(format!(
        "{tool} {version} is required (found: {}).\n   \
         Install it with: cargo install {tool} --version {version} --locked",
        if found.trim().is_empty() {
            "none"
        } else {
            found.trim()
        }
    ))
}

/// Compare the API with the last release, whose tag is `v<workspace version>`.
pub fn check_semver(root: &Path) -> bool {
    match semver(root) {
        Ok(ok) => ok,
        Err(e) => {
            eprintln!("!! {e}");
            false
        }
    }
}

fn semver(root: &Path) -> Result<bool, String> {
    installed(
        "cargo-semver-checks",
        &["semver-checks", "--version"],
        SEMVER_CHECKS_VERSION,
    )?;
    let (version, since) = versions(&workspace_manifest(root)?)?;
    let tag = format!("v{version}");
    // The tag rather than crates.io: the release commit and its tag are pushed
    // together, while the registry catches up some minutes later.
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .map(|s| s.success())
            .map_err(|e| format!("could not run git: {e}"))
    };
    let tag_ref = format!("refs/tags/{tag}");
    if !git(&["rev-parse", "--quiet", "--verify", &tag_ref])? {
        let refspec = format!("{tag_ref}:{tag_ref}");
        if !git(&["fetch", "--depth", "1", "origin", &refspec])? {
            return Err(format!("no tag {tag} to compare with, here or on origin"));
        }
    }

    let mut args = vec![
        "semver-checks",
        "--baseline-rev",
        &tag,
        "--release-type",
        "minor",
    ];
    for p in PACKAGES {
        args.extend(["-p", p]);
    }
    let status = Command::new("cargo")
        .args(&args)
        .current_dir(root)
        .status()
        .map_err(|e| format!("could not run cargo semver-checks: {e}"))?;
    if status.success() {
        return Ok(true);
    }
    // 100 is "ran, and found a break"; anything else is a failure to run.
    if status.code() != Some(100) {
        return Err(format!("cargo semver-checks did not complete ({status})"));
    }
    if breaking_allowed(&version, since.as_deref()) {
        eprintln!(
            "   Breaking changes since {tag} are expected: Cargo.toml sets \
             `allow-breaking-since = \"{version}\"`, so the next release must be at least a {} one.",
            breaking_level(&version)
        );
        return Ok(true);
    }
    eprintln!(
        "!! The API breaks compatibility with {tag}, which needs a {level} release.\n   \
         Fix: keep the old API (deprecate it instead), or, once a maintainer has agreed to\n   \
         a {level} release, set `allow-breaking-since = \"{version}\"` under\n   \
         [workspace.metadata.compat] in Cargo.toml.",
        level = breaking_level(&version)
    );
    Ok(false)
}

/// Refuse a release level too small for the breaking changes recorded.
pub fn check_release_level(root: &Path, args: &[String]) -> bool {
    let Some(level) = args.first() else {
        eprintln!("!! usage: cargo xtask check-release-level <patch|minor|major|release>");
        return false;
    };
    let (version, since) = match workspace_manifest(root).and_then(|m| versions(&m)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("!! {e}");
            return false;
        }
    };
    if level_ok(level, &version, since.as_deref()) {
        println!("  level `{level}` from {version} is allowed");
        return true;
    }
    eprintln!(
        "!! Cargo.toml records breaking changes since {version}, so the next release is at \
         least a {} one, not `{level}`.",
        breaking_level(&version)
    );
    false
}

/// `release` publishes the current version unbumped, so it may not carry a
/// break recorded against that version. Finishing a failed breaking release is
/// fine: its bump has already expired the marker.
fn level_ok(level: &str, version: &str, since: Option<&str>) -> bool {
    level == "major" || level == breaking_level(version) || !breaking_allowed(version, since)
}

/// Compare the public API with its committed snapshot, or rewrite the
/// snapshot with `--bless`.
pub fn check_public_api(root: &Path, args: &[String]) -> bool {
    let bless = args.iter().any(|a| a == "--bless");
    match public_api(root, bless) {
        Ok(ok) => ok,
        Err(e) => {
            eprintln!("!! {e}");
            false
        }
    }
}

fn public_api(root: &Path, bless: bool) -> Result<bool, String> {
    installed(
        "cargo-public-api",
        &["public-api", "--version"],
        PUBLIC_API_VERSION,
    )?;
    let mut ok = true;
    for package in PACKAGES {
        let out = Command::new("cargo")
            .args(["+nightly", "public-api", "-p", package, "-sss"])
            .current_dir(root)
            .output()
            .map_err(|e| format!("could not run cargo public-api: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "cargo public-api -p {package} failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let current = String::from_utf8_lossy(&out.stdout).into_owned();
        let rel = format!("{SNAPSHOT_DIR}/{package}.txt");
        let path = root.join(&rel);
        if bless {
            std::fs::write(&path, &current).map_err(|e| format!("could not write {rel}: {e}"))?;
            println!("  wrote {rel}");
            continue;
        }
        let saved =
            std::fs::read_to_string(&path).map_err(|e| format!("could not read {rel}: {e}"))?;
        let (removed, added) = diff(&saved, &current);
        if removed.is_empty() && added.is_empty() {
            println!("  {rel} is up to date");
            continue;
        }
        ok = false;
        eprintln!("!! The public API of {package} differs from {rel}:");
        for line in &removed {
            eprintln!("   - {line}");
        }
        for line in &added {
            eprintln!("   + {line}");
        }
    }
    if !ok {
        eprintln!(
            "   A `-` line is an item removed or changed, which breaks callers unless the new\n   \
             signature accepts everything the old one did.\n   \
             Fix: if every change is intended, run `cargo xtask check-public-api --bless`\n   \
             and commit the result."
        );
    }
    Ok(ok)
}

/// Lines only in `old`, and lines only in `new`.
fn diff<'a>(old: &'a str, new: &'a str) -> (Vec<&'a str>, Vec<&'a str>) {
    use std::collections::BTreeSet;
    let (a, b): (BTreeSet<&str>, BTreeSet<&str>) = (old.lines().collect(), new.lines().collect());
    (
        a.difference(&b).copied().collect(),
        b.difference(&a).copied().collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_breaking_marker_expires_with_the_release_it_names() {
        assert!(breaking_allowed("0.17.2", Some("0.17.2")));
        assert!(!breaking_allowed("1.0.0", Some("0.17.2")));
        assert!(!breaking_allowed("1.0.0", None));
    }

    #[test]
    fn recorded_breaks_only_ship_in_a_release_that_may_carry_them() {
        // Before 1.0 a minor may break; from 1.0 only a major.
        for (version, level, ok) in [
            ("0.17.2", "patch", false),
            ("0.17.2", "minor", true),
            ("0.17.2", "major", true),
            ("0.17.2", "release", false),
            ("1.2.0", "patch", false),
            ("1.2.0", "minor", false),
            ("1.2.0", "major", true),
            ("10.0.0", "minor", false),
        ] {
            assert_eq!(
                level_ok(level, version, Some(version)),
                ok,
                "{version} {level}"
            );
        }
        // The marker has expired: any level will do.
        assert!(level_ok("patch", "0.18.0", Some("0.17.2")));
        assert!(level_ok("release", "0.18.0", Some("0.17.2")));
    }

    #[test]
    fn versions_reads_the_marker_from_workspace_metadata() {
        let manifest: toml::Value = toml::from_str(
            "[workspace.package]\nversion = \"1.2.3\"\n\
             [workspace.metadata.compat]\nallow-breaking-since = \"1.2.3\"\n",
        )
        .expect("fixture parses");
        assert_eq!(
            versions(&manifest),
            Ok(("1.2.3".to_string(), Some("1.2.3".to_string())))
        );
    }

    #[test]
    fn a_changed_signature_is_a_removal_and_an_addition() {
        let (removed, added) = diff("fn a(u8)\nfn b()\n", "fn a(u16)\nfn b()\n");
        assert_eq!((removed, added), (vec!["fn a(u8)"], vec!["fn a(u16)"]));
    }
}
