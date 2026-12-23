//! Role search and read-ahead against a peer with enough nodes to use them.

use super::*;
use std::sync::atomic::AtomicUsize;
use xa11y_core::capture::CaptureOptions;
use zbus::zvariant::OwnedObjectPath;

const BUS: &str = "org.test.Page";
const GROUPS: usize = 30;
const BUTTONS: usize = 30;
const NODES: usize = 1 + GROUPS * (1 + BUTTONS);

type Reference = (String, OwnedObjectPath);

fn reference(path: String) -> Reference {
    (BUS.into(), path.try_into().expect("valid path"))
}

fn path(id: usize) -> String {
    format!("/n{id}")
}

/// Node 0 is the application. Each group is followed by its buttons.
fn parent_of(id: usize) -> usize {
    (id - 1) / (BUTTONS + 1) * (BUTTONS + 1) + 1
}

fn is_group(id: usize) -> bool {
    id % (BUTTONS + 1) == 1
}

fn children_of(id: usize) -> Vec<usize> {
    match id {
        0 => (0..GROUPS).map(|g| 1 + g * (BUTTONS + 1)).collect(),
        _ if is_group(id) => (id + 1..=id + BUTTONS).collect(),
        _ => Vec::new(),
    }
}

#[derive(Default)]
struct Calls {
    children: AtomicUsize,
    matches: AtomicUsize,
}

struct Node {
    id: usize,
    calls: Arc<Calls>,
    detached: bool,
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Node {
    fn get_role(&self) -> u32 {
        match self.id {
            0 => ATSPI_ROLE_APPLICATION,
            id if is_group(id) => 39,
            _ => 43,
        }
    }
    fn get_children(&self) -> Vec<Reference> {
        self.calls.children.fetch_add(1, Ordering::SeqCst);
        let children = children_of(self.id).into_iter();
        children.map(|id| reference(path(id))).collect()
    }
    fn get_interfaces(&self) -> Vec<&str> {
        vec!["org.a11y.atspi.Accessible", "org.a11y.atspi.Collection"]
    }
    #[zbus(property)]
    fn name(&self) -> String {
        format!("Node {}", self.id)
    }
    #[zbus(property)]
    fn parent(&self) -> Reference {
        reference(match self.id {
            _ if self.detached => "/org/a11y/atspi/null".into(),
            id if id == 0 || is_group(id) => path(0),
            id => path(parent_of(id)),
        })
    }
}

/// Answers every search with these nodes.
struct Matches(Vec<usize>, Arc<Calls>);

#[zbus::interface(name = "org.a11y.atspi.Collection")]
impl Matches {
    #[allow(
        clippy::type_complexity,
        reason = "The AT-SPI match rule's wire signature."
    )]
    fn get_matches(
        &self,
        _rule: (
            Vec<i32>,
            i32,
            HashMap<String, String>,
            i32,
            Vec<i32>,
            i32,
            Vec<String>,
            i32,
            bool,
        ),
        _sort: u32,
        _count: i32,
        _traverse: bool,
    ) -> Vec<Reference> {
        self.1.matches.fetch_add(1, Ordering::SeqCst);
        self.0.iter().map(|id| reference(path(*id))).collect()
    }
}

struct Page {
    _server: Connection,
    app: xa11y_core::App,
    calls: Arc<Calls>,
}

fn page(toolkit: ApplicationToolkit, answer: Vec<usize>, detached: bool) -> Page {
    let calls = Arc::new(Calls::default());
    let (server_socket, client_socket) =
        std::os::unix::net::UnixStream::pair().expect("socket pair");
    let served = Arc::clone(&calls);
    let server = std::thread::spawn(move || {
        let mut builder = zbus::blocking::connection::Builder::async_io_unix_stream(server_socket)
            .server(zbus::Guid::generate())
            .expect("server GUID")
            .p2p()
            .serve_at(path(0), Matches(answer, Arc::clone(&served)))
            .expect("collection");
        for id in 0..NODES {
            let node = Node {
                id,
                calls: Arc::clone(&served),
                detached,
            };
            builder = builder.serve_at(path(id), node).expect("node");
        }
        builder.build().expect("server connection")
    });
    let connection = zbus::blocking::connection::Builder::async_io_unix_stream(client_socket)
        .p2p()
        .build()
        .expect("client connection");
    let provider = Arc::new(LinuxProvider {
        a11y_bus: Mutex::new(connection),
        handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
        action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
        window_manager: WindowManager::new(),
        gtk4: Gtk4Geometry::default(),
    });
    let toolkits = &provider.gtk4.toolkits;
    toolkits
        .lock()
        .expect("toolkits")
        .insert(BUS.into(), toolkit);
    let server = server.join().expect("server thread");
    let root = AccessibleRef {
        bus_name: BUS.into(),
        path: path(0),
    };
    let root = provider.build_element_data(&root, None);
    Page {
        _server: server,
        app: xa11y_core::App::from_data(provider, root),
        calls,
    }
}

fn buttons() -> Vec<usize> {
    (1..NODES).filter(|id| !is_group(*id)).collect()
}

const LAST: &str = r#"button[name="Node 930"]"#;

fn first(page: &Page, selector: &str) -> Option<String> {
    let element = page.app.locator(selector).first().element();
    element.ok().and_then(|e| e.name.clone())
}

#[test]
fn a_late_match_comes_from_the_application() {
    let page = page(ApplicationToolkit::Chromium, buttons(), false);
    assert_eq!(first(&page, LAST).as_deref(), Some("Node 930"));
    assert_eq!(page.calls.matches.load(Ordering::SeqCst), 1);
    let listed = page.calls.children.load(Ordering::SeqCst);
    assert!(listed < NODES * 3 / 4, "{listed} child lists read");
}

#[test]
fn an_early_match_does_not_ask_the_application() {
    let page = page(ApplicationToolkit::Chromium, buttons(), false);
    assert_eq!(first(&page, "button").as_deref(), Some("Node 2"));
    assert_eq!(page.calls.matches.load(Ordering::SeqCst), 0);
}

#[test]
fn only_a_match_is_believed() {
    // The application leaves the node out.
    let page = page(ApplicationToolkit::Chromium, vec![2, 3], false);
    assert_eq!(first(&page, LAST).as_deref(), Some("Node 930"));
    assert!(page.app.locator(LAST).exists().expect("exists"));
    assert_eq!(page.calls.matches.load(Ordering::SeqCst), 2);
    let absent = page.app.locator(r#"button[name="absent"]"#);
    assert!(!absent.exists().expect("exists"));
}

#[test]
fn a_match_outside_the_root_is_not_returned() {
    // Its parent links do not lead back here, so only the walk can vouch. It
    // lists every node before this one, the last.
    let page = page(ApplicationToolkit::Chromium, vec![930], true);
    page.calls.children.store(0, Ordering::SeqCst);
    assert_eq!(first(&page, LAST).as_deref(), Some("Node 930"));
    assert!(page.calls.children.load(Ordering::SeqCst) >= NODES - 1);
}

#[test]
fn other_toolkits_are_never_asked() {
    let page = page(ApplicationToolkit::Other, vec![2], false);
    assert_eq!(first(&page, LAST).as_deref(), Some("Node 930"));
    assert_eq!(page.calls.matches.load(Ordering::SeqCst), 0);
}

#[test]
fn siblings_searched_together_keep_order_and_stop_at_the_hit() {
    let page = page(ApplicationToolkit::Other, Vec::new(), false);
    // Later groups hold matches too, and are searched at the same time.
    for _ in 0..20 {
        assert_eq!(first(&page, r#"[name*="99"]"#).as_deref(), Some("Node 99"));
    }
    page.calls.children.store(0, Ordering::SeqCst);
    assert_eq!(
        first(&page, r#"[name="Node 70"]"#).as_deref(),
        Some("Node 70")
    );
    // The third group: at most the first five are read.
    assert!(page.calls.children.load(Ordering::SeqCst) <= 1 + 5 * (1 + BUTTONS));
}

#[test]
fn tree_reads_each_list_once_and_stops_at_the_depth() {
    let page = page(ApplicationToolkit::Chromium, Vec::new(), false);
    let element = page.app.as_element();
    for (depth, lists) in [(None, NODES), (Some(1), 1), (Some(2), 1 + GROUPS)] {
        page.calls.children.store(0, Ordering::SeqCst);
        let tree = element.tree(depth).expect("tree");
        assert_eq!(page.calls.children.load(Ordering::SeqCst), lists);
        assert_eq!(tree.children.len(), GROUPS);
        for (g, group) in tree.children.iter().enumerate() {
            let below = if depth == Some(1) { 0 } else { BUTTONS };
            assert_eq!(group.children.len(), below);
            for (i, button) in group.children.iter().enumerate() {
                let id = g * (BUTTONS + 1) + 2 + i;
                assert_eq!(button.name, Some(format!("Node {id}")));
            }
        }
    }
}

#[test]
fn capture_read_ahead_keeps_order_budget_and_depth() {
    let page = page(ApplicationToolkit::Chromium, Vec::new(), false);
    let element = page.app.as_element();
    let mut breadth = vec![0];
    for at in 0..NODES {
        breadth.extend(children_of(breadth[at]));
    }
    for budget in [1, 5, 31, 32, 100, NODES, NODES + 10] {
        page.calls.children.store(0, Ordering::SeqCst);
        let capture = element
            .capture(&CaptureOptions::new().max_nodes(budget))
            .expect("capture");
        // Nodes come back in document order, which is id order here.
        let mut expected = breadth[..budget.min(NODES)].to_vec();
        expected.sort_unstable();
        let names: Vec<_> = capture
            .nodes
            .iter()
            .map(|n| n.element.name.clone().expect("named"))
            .collect();
        let wanted: Vec<_> = expected.iter().map(|id| format!("Node {id}")).collect();
        assert_eq!(names, wanted, "budget {budget}");
        for (node, id) in capture.nodes.iter().zip(&expected) {
            if let Some(count) = node.children_count {
                assert_eq!(count, children_of(*id).len(), "budget {budget}, node {id}");
            }
        }
        if budget <= 32 {
            let listed = page.calls.children.load(Ordering::SeqCst);
            assert!(listed <= 3, "{listed} lists read for {budget} nodes");
        }
    }
    page.calls.children.store(0, Ordering::SeqCst);
    let shallow = element
        .capture(&CaptureOptions::new().max_depth(1))
        .expect("capture");
    assert_eq!(shallow.nodes.len(), 1 + GROUPS);
    assert_eq!(page.calls.children.load(Ordering::SeqCst), 1);
}
