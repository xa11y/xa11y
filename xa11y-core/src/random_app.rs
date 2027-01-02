//! Check a provider against a real application with a random tree.
//!
//! The test starts itself again as the application, which each platform writes
//! with its own accessibility interface. Both processes make the same tree from
//! the seed, so what the platform reports can be compared with what was made.

use crate::provider::TraversalReader;
use crate::random_trees::{check_selectors, seeds, Rng, Tree};
use crate::{ElementData, Provider, SelectorGroup, MAX_TREE_DEPTH};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Holds the seed in the process that is the application.
const APP: &str = "XA11Y_RANDOM_APP";

/// Begins what the application says, to tell it from the test harness's own
/// output.
const SAYS: &str = "random app: ";

/// The window's node. Node 0 is the application itself.
pub const WINDOW: usize = 1;

/// The most often one query may list one node's children. Some paths look
/// ahead or start again with a better plan, a fixed number of times. Searching
/// below each match has no such limit.
const MOST_LISTINGS: usize = 4;

/// What the application made from a seed shows.
#[non_exhaustive]
pub struct App {
    pub seed: u64,
    pub tree: Tree,
    /// Each node's parent.
    pub parents: Vec<usize>,
    listed: Vec<AtomicUsize>,
}

impl App {
    /// The application to be, in the process that is one. Everywhere else, and
    /// so in the test, there is none.
    pub fn from_env() -> Option<Arc<Self>> {
        let seed = std::env::var(APP).ok()?;
        let seed = seed.parse().expect("the test passes a number");
        let (_, tree) = random_app(seed);
        let mut parents = vec![0; tree.nodes.len()];
        for (parent, children) in tree.children.iter().enumerate() {
            for child in children {
                parents[*child] = parent;
            }
        }
        let listed = parents.iter().map(|_| AtomicUsize::new(0)).collect();
        Some(Arc::new(Self {
            seed,
            tree,
            parents,
            listed,
        }))
    }

    /// Note that the platform asked for the children of `node`.
    pub fn count_listing(&self, node: usize) {
        self.listed[node].fetch_add(1, Ordering::Relaxed);
    }

    /// Say that the window is up, and answer the test until it ends.
    pub fn ready(self: Arc<Self>) {
        println!("{SAYS}0");
        std::thread::spawn(move || {
            for line in std::io::stdin().lines() {
                line.expect("the test sends text");
                let counts = self.listed.iter().map(|n| n.swap(0, Ordering::Relaxed));
                println!("{SAYS}{}", counts.max().unwrap_or(0));
            }
            std::process::exit(0);
        });
    }
}

fn random_app(seed: u64) -> (Rng, Tree) {
    let mut rng = Rng::new(seed);
    let size = 1 + rng.below(40);
    let tree = Tree::random_app(&mut rng, size);
    (rng, tree)
}

struct RunningApp {
    process: Child,
    pipes: Mutex<(ChildStdin, BufReader<ChildStdout>)>,
}

impl Drop for RunningApp {
    fn drop(&mut self) {
        // It may have ended by itself, and then there is nothing to do.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl RunningApp {
    fn start(seed: u64) -> Self {
        let mut process = Command::new(std::env::current_exe().expect("this test's path"))
            .args(["--include-ignored", "--nocapture", "--test-threads=1"])
            .env(APP, seed.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the test starts itself as the app");
        let input = process.stdin.take().expect("piped above");
        let output = BufReader::new(process.stdout.take().expect("piped above"));
        let app = Self {
            process,
            pipes: Mutex::new((input, output)),
        };
        app.hear(&mut app.pipes.lock().expect("nobody else has it").1);
        app
    }

    fn hear(&self, output: &mut BufReader<ChildStdout>) -> usize {
        loop {
            let mut line = String::new();
            let read = output.read_line(&mut line).expect("the app writes text");
            assert_ne!(read, 0, "the app ended; see its error above");
            // The harness may have begun the line.
            if let Some((_, said)) = line.split_once(SAYS) {
                return said.trim().parse().expect("the app says a number");
            }
        }
    }

    /// How often the children of any one node were listed since the last call.
    fn most_listed(&self) -> usize {
        let mut pipes = self.pipes.lock().unwrap_or_else(|e| e.into_inner());
        writeln!(pipes.0).expect("the app is listening");
        self.hear(&mut pipes.1)
    }
}

struct Live<'a, P> {
    provider: &'a P,
    /// The node an element is, from what the application gave it.
    identify: fn(&ElementData) -> Option<usize>,
    tree: Tree,
    app: RunningApp,
}

impl<P: Provider> Live<'_, P> {
    fn index_of(&self, element: &ElementData) -> usize {
        (self.identify)(element).unwrap_or_else(|| panic!("not one of ours: {element:?}"))
    }

    /// Compare the tree below `node` with ours, and keep what was found.
    fn check_tree(
        &self,
        what: &str,
        node: usize,
        found: ElementData,
        read: &dyn Fn(&ElementData) -> Vec<ElementData>,
        elements: &mut Vec<Option<ElementData>>,
    ) {
        let below = &self.tree.children[node];
        let children = read(&found);
        let shape = |data: &ElementData| (data.role, data.name.clone());
        let got: Vec<_> = children.iter().map(shape).collect();
        let want: Vec<_> = below.iter().map(|n| shape(&self.tree.nodes[*n])).collect();
        let tree = &self.tree.children;
        assert_eq!(got, want, "{what}: children of node {node} in {tree:?}");
        elements[node] = Some(found);
        for (child, data) in below.iter().zip(children) {
            self.check_tree(what, *child, data, read, elements);
        }
    }

    /// Every way of reading the whole tree gives the one that was made. Returns
    /// its elements by node.
    fn check_reads(&self, app: &ElementData) -> Vec<ElementData> {
        let mut elements = vec![None; self.tree.nodes.len()];
        let whole = |reader: Option<TraversalReader<'_>>, what, elements: &mut Vec<_>| {
            let Some(reader) = reader else { return };
            let read = |parent: &ElementData| {
                let (_, children) = reader(parent, usize::MAX, usize::MAX).expect(what);
                children.collect()
            };
            self.check_tree(what, 0, app.clone(), &read, elements);
        };
        whole(self.provider.tree_reader(), "tree()", &mut elements);
        whole(self.provider.traversal_reader(), "capture()", &mut elements);
        let read = |parent: &ElementData| self.provider.get_children(Some(parent)).expect("list");
        self.check_tree("children()", 0, app.clone(), &read, &mut elements);
        let elements: Vec<_> = elements.into_iter().flatten().collect();
        for (node, element) in elements.iter().enumerate().skip(WINDOW) {
            assert_eq!(self.index_of(element), node, "identity of {element:?}");
        }
        // Else the limit on listings would hold whatever a query did.
        assert_ne!(self.app.most_listed(), 0, "the app counts no listings");
        elements
    }

    /// Run `selector` below `root` every way a locator can, and compare with
    /// the contract.
    fn check(&self, root: usize, element: &ElementData, selector: &str) -> Result<usize, String> {
        let group = SelectorGroup::parse(selector).expect("generated selectors are valid");
        let mut matched = 0;
        for depth in [None, Some(1)] {
            let expected = self
                .tree
                .expected(root, &group, depth.unwrap_or(MAX_TREE_DEPTH));
            let first: Vec<usize> = expected.iter().take(1).copied().collect();
            let place = format!("below node {root} to depth {depth:?}");
            self.app.most_listed();
            let cost = |what: &str| match self.app.most_listed() {
                times if times > MOST_LISTINGS => Err(format!(
                    "{what} {place} listed the children of one node {times} times"
                )),
                _ => Ok(()),
            };
            // Twice, because a query's first run can change how the next is done.
            for (what, limit, want) in [
                ("elements()", None, &expected),
                ("elements() again", None, &expected),
                ("element()", Some(1), &first),
            ] {
                let found = self
                    .provider
                    .find_elements_group(element, &group, limit, depth)
                    .map_err(|e| format!("{what} {place}: {e}"))?;
                let got: Vec<usize> = found.iter().map(|data| self.index_of(data)).collect();
                if got != *want {
                    return Err(format!("{what} {place} is {got:?}, not {want:?}"));
                }
                cost(what)?;
            }
            for (what, limit, want) in [
                ("count()", None, expected.len()),
                ("exists()", Some(1), first.len()),
            ] {
                let got = self
                    .provider
                    .count_elements_group(element, &group, limit, depth)
                    .map_err(|e| format!("{what} {place}: {e}"))?;
                if got != want {
                    return Err(format!("{what} {place} is {got}, not {want}"));
                }
                cost(what)?;
            }
            matched = matched.max(expected.len());
        }
        Ok(matched)
    }
}

/// Check `provider` on `trees` applications, or those the environment asks for.
/// `identify` tells which node an element is, from what the application gave it.
///
/// # Panics
///
/// On the first difference between what was made and what was found.
pub fn check_provider<P: Provider>(
    provider: &P,
    trees: u64,
    identify: fn(&ElementData) -> Option<usize>,
) {
    let seeds = seeds(trees);
    let mut answered = 0;
    for seed in seeds.clone() {
        // Shown when the test fails.
        println!("seed {seed}");
        let (mut rng, tree) = random_app(seed);
        let app = RunningApp::start(seed);
        let live = Live {
            provider,
            identify,
            tree,
            app,
        };
        // A window takes a moment to be listed after it is shown.
        let deadline = Instant::now() + Duration::from_secs(20);
        let app = loop {
            let app = provider.app_by_pid(live.app.process.id());
            match app.and_then(|app| Ok((provider.get_children(Some(&app))?.len(), app))) {
                Ok((1, app)) => break app,
                other if Instant::now() > deadline => panic!("the app is not listed: {other:?}"),
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let elements = live.check_reads(&app);
        // The application, its window, and something inside that.
        for root in [0, WINDOW, 2 + rng.below(elements.len() - 2)] {
            answered += check_selectors(&mut rng, &live.tree, seed, 6, |selector| {
                live.check(root, &elements[root], selector)
            });
        }
    }
    assert!(
        answered > seeds.count() * 4,
        "only {answered} selectors matched anything"
    );
}
