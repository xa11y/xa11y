//! Random selectors against random trees, through the real AT-SPI provider.
//!
//! The trees are served over a socket by a fake application, so this checks the
//! provider's own traversal, which core's mock-based tests never run, and it
//! needs no desktop. The server also counts calls: query cost is asserted as a
//! number of round trips, which does not vary between machines as time does.
//!
//! `XA11Y_RANDOM_SEED` and `XA11Y_RANDOM_TREES` run other and more cases.
//! `XA11Y_RANDOM_TREE` names a JSON file of nested `{role, name, children}`, as
//! `Element.tree()` returns, to search instead of a random tree.

use super::*;
use xa11y_core::random_trees::{RandomSelector, Rng, Tree};
use xa11y_core::SelectorGroup;
use zbus::zvariant::OwnedObjectPath;

const BUS: &str = "org.test.Random";

/// Times each (node, method) was called.
type Calls = Arc<Mutex<HashMap<(usize, &'static str), usize>>>;

struct Node {
    index: usize,
    parent: Option<usize>,
    children: Vec<usize>,
    role: u32,
    name: String,
    /// The words of a label that has no name of its own, as in WebKitGTK.
    text: Option<Text>,
    has_text: bool,
    calls: Calls,
}

struct Text(String);

#[zbus::interface(name = "org.a11y.atspi.Text")]
impl Text {
    fn get_text(&self, _start: i32, _end: i32) -> &str {
        &self.0
    }
    #[zbus(property)]
    fn character_count(&self) -> i32 {
        self.0.chars().count() as i32
    }
}

fn path(index: usize) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("/node/{index}")).expect("test path")
}

impl Node {
    fn count(&self, method: &'static str) {
        let mut calls = self.calls.lock().expect("no test panics holding this");
        *calls.entry((self.index, method)).or_default() += 1;
    }
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Node {
    fn get_children(&self) -> Vec<(String, OwnedObjectPath)> {
        self.count("GetChildren");
        let children = self.children.iter();
        children.map(|child| (BUS.into(), path(*child))).collect()
    }
    fn get_role(&self) -> u32 {
        self.count("GetRole");
        self.role
    }
    fn get_role_name(&self) -> &str {
        self.count("GetRoleName");
        ""
    }
    fn get_state(&self) -> Vec<u32> {
        self.count("GetState");
        // Enabled, sensitive, showing and visible.
        vec![1 << 8 | 1 << 24 | 1 << 25 | 1 << 30, 0]
    }
    fn get_interfaces(&self) -> Vec<&str> {
        self.count("GetInterfaces");
        let mut interfaces = vec!["org.a11y.atspi.Accessible"];
        interfaces.extend(self.has_text.then_some("org.a11y.atspi.Text"));
        interfaces
    }
    #[zbus(property)]
    fn name(&self) -> &str {
        self.count("Name");
        &self.name
    }
    #[zbus(property)]
    fn description(&self) -> &str {
        self.count("Description");
        ""
    }
    #[zbus(property)]
    fn parent(&self) -> (String, OwnedObjectPath) {
        self.count("Parent");
        match self.parent {
            Some(parent) => (BUS.into(), path(parent)),
            None => (
                String::new(),
                OwnedObjectPath::try_from("/org/a11y/atspi/null").expect("test path"),
            ),
        }
    }
}

/// The AT-SPI number for `role`, or `None` where the provider derives it from
/// more than the number.
fn role_number(role: Role) -> Option<u32> {
    (0..=130).find(|number| try_map_atspi_role_number(*number) == Some(role))
}

/// Serve `tree`, whose unmappable roles become groups, and connect to it.
fn serve(tree: &mut Tree) -> (Connection, LinuxProvider, ElementData, Calls) {
    let calls = Calls::default();
    let mut parents = vec![None; tree.nodes.len()];
    for (parent, children) in tree.children.iter().enumerate() {
        for child in children {
            parents[*child] = Some(parent);
        }
    }
    let nodes: Vec<Node> = (0..tree.nodes.len())
        .map(|index| {
            let data = &mut tree.nodes[index];
            // Roles that take more than a number: a nested application is
            // flattened, a menu is told from a menu item by its actions, and a
            // text area from a text field by its state.
            let simple = !matches!(data.role, Role::Application | Role::Menu | Role::TextArea);
            let role = role_number(data.role).filter(|_| simple || index == 0);
            if role.is_none() {
                data.role = Role::Group;
            }
            let name = data.name.clone().unwrap_or_default();
            let unnamed = data.role == Role::StaticText && !name.is_empty() && index % 2 == 0;
            let (name, text) = match unnamed {
                true => (String::new(), Some(Text(name))),
                false => (name, None),
            };
            Node {
                index,
                parent: parents[index],
                children: tree.children[index].clone(),
                role: role
                    .or_else(|| role_number(Role::Group))
                    .expect("group maps"),
                name,
                text,
                has_text: false,
                calls: Arc::clone(&calls),
            }
        })
        .collect();

    let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("socket pair");
    let server = std::thread::spawn(move || {
        let mut builder = zbus::blocking::connection::Builder::async_io_unix_stream(theirs)
            .server(zbus::Guid::generate())
            .expect("server GUID")
            .p2p();
        for mut node in nodes {
            if let Some(text) = node.text.take() {
                builder = builder.serve_at(path(node.index), text).expect("text");
                node.has_text = true;
            }
            builder = builder.serve_at(path(node.index), node).expect("node");
        }
        builder.build().expect("server connection")
    });
    let connection = zbus::blocking::connection::Builder::async_io_unix_stream(ours)
        .p2p()
        .build()
        .expect("client connection");
    let server = server.join().expect("server thread");
    let provider = LinuxProvider {
        a11y_bus: Mutex::new(connection),
        handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
        action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
        window_manager: WindowManager::new(),
        gtk4: Gtk4Geometry::default(),
    };
    let root = AccessibleRef {
        bus_name: BUS.into(),
        path: path(0).to_string(),
    };
    let root = provider.build_element_data(&root, None);
    (server, provider, root, calls)
}

/// Run `selector` every way a locator can, and compare with the contract.
fn check(
    tree: &Tree,
    provider: &LinuxProvider,
    root: &ElementData,
    calls: &Calls,
    selector: &str,
) -> std::result::Result<usize, String> {
    let group = SelectorGroup::parse(selector).expect("generated selectors are valid");
    let expected = tree.expected(&group, xa11y_core::MAX_TREE_DEPTH);
    let index_of = |element: &ElementData| -> usize {
        let path = element.stable_id.as_deref().expect("the object path");
        path.rsplit('/')
            .next()
            .and_then(|n| n.parse().ok())
            .expect("a node path")
    };
    let find = |limit| -> std::result::Result<Vec<usize>, String> {
        let found = provider.find_elements_group(root, &group, limit, None);
        Ok(found
            .map_err(|e| e.to_string())?
            .iter()
            .map(index_of)
            .collect())
    };
    calls.lock().expect("no panic holding this").clear();
    let all = find(None)?;
    // One walk that reads what the selector names, then a snapshot of each
    // match, which may repeat what the walk knew. A node asked more often is
    // being searched again; only a snapshot reads the description.
    let calls = std::mem::take(&mut *calls.lock().expect("no panic holding this"));
    for ((node, method), times) in &calls {
        if *times > 2 {
            return Err(format!("asked node {node} for {method} {times} times"));
        }
        if *method == "Description" && !expected.contains(node) {
            return Err(format!("took a snapshot of node {node}, which is no match"));
        }
    }
    let count = |limit| {
        provider
            .count_elements_group(root, &group, limit, None)
            .map_err(|e| e.to_string())
    };
    let got = (all, find(Some(1))?, count(None)?, count(Some(1))?);
    let first: Vec<usize> = expected.iter().take(1).copied().collect();
    let want = (expected.clone(), first.clone(), expected.len(), first.len());
    if got != want {
        return Err(format!(
            "(all, first, count, exists) is {got:?}, not {want:?}"
        ));
    }
    Ok(expected.len())
}

fn setting(name: &str, default: u64) -> u64 {
    let value = std::env::var(name).ok().filter(|value| !value.is_empty());
    value.map_or(default, |value| {
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name} must be a number, not {value:?}"))
    })
}

/// Check 20 random selectors on one random tree, or on the captured tree that
/// `XA11Y_RANDOM_TREE` names. Returns how many matched.
fn check_seed(seed: u64) -> u64 {
    let mut rng = Rng::new(seed);
    let mut tree = match std::env::var("XA11Y_RANDOM_TREE") {
        Ok(file) => {
            let json = std::fs::read_to_string(&file).expect("the captured tree is readable");
            Tree::from_json(&json).expect("the captured tree is valid")
        }
        Err(_) => {
            let size = 2 + rng.below(40);
            Tree::random(&mut rng, size)
        }
    };
    let (_server, provider, root, calls) = serve(&mut tree);
    let mut answered = 0;
    for _ in 0..20 {
        let selector = RandomSelector::new(&mut rng, &tree);
        let check = |selector: &str| check(&tree, &provider, &root, &calls, selector);
        match check(&selector.to_string()) {
            Ok(found) => answered += u64::from(found > 0),
            Err(problem) => {
                let least = selector.clone().shrink(|s| check(s).is_err()).to_string();
                let least_problem = check(&least).err().unwrap_or_default();
                panic!(
                    "{least}: {least_problem}\nfound as {selector}: {problem}\n\
                     rerun with XA11Y_RANDOM_SEED={seed} XA11Y_RANDOM_TREES=1\n\
                     children: {:?}",
                    tree.children
                )
            }
        }
    }
    answered
}

#[test]
fn random_selectors_match_the_contract_on_random_trees() {
    let first = setting("XA11Y_RANDOM_SEED", 20_270_101);
    let trees = setting("XA11Y_RANDOM_TREES", 12);
    let threads = 4;
    let answered: u64 = std::thread::scope(|scope| {
        let work = |thread| (first + thread..first + trees).step_by(threads as usize);
        let running: Vec<_> = (0..threads)
            .map(|thread| scope.spawn(move || work(thread).map(check_seed).sum::<u64>()))
            .collect();
        let finished = running.into_iter().map(|thread| thread.join());
        finished
            .map(|sum| sum.unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .sum()
    });
    assert!(
        answered > trees * 4,
        "only {answered} selectors matched anything"
    );
}
