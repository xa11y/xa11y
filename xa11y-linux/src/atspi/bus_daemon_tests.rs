//! Registry reads against a real `dbus-daemon`. A p2p fake cannot show what
//! the bus answers when an application leaves with a call to it pending.

use std::io::BufRead;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use super::*;

const ROOT: &str = "/org/a11y/atspi/accessible/root";

/// Served by every connection from the start. `build` then waits until the
/// connection is listening for calls, which adding an object later does not: a
/// call that came first would be lost.
const LISTENING: (&str, App) = ("/listening", App);

struct TestBus {
    daemon: Child,
    dir: PathBuf,
    address: String,
}

impl TestBus {
    fn start(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("xa11y-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("bus directory");
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>"#,
                dir.join("socket").display()
            ),
        )
        .expect("bus config");
        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("these tests need dbus-daemon on PATH");
        let mut address = String::new();
        std::io::BufReader::new(daemon.stdout.take().expect("daemon stdout"))
            .read_line(&mut address)
            .expect("daemon address");
        Self {
            daemon,
            dir,
            address: address.trim().to_string(),
        }
    }

    fn connect(&self) -> Connection {
        zbus::blocking::connection::Builder::address(self.address.as_str())
            .expect("bus address")
            .method_timeout(ATSPI_METHOD_TIMEOUT)
            .serve_at(LISTENING.0, LISTENING.1)
            .expect("first object")
            .build()
            .expect("bus connection")
    }

    /// A connection plus a second handle on its socket, so a test can close
    /// it the way a process exit does.
    fn connect_closable(&self) -> (Connection, UnixStream) {
        let socket = UnixStream::connect(self.dir.join("socket")).expect("bus socket");
        let handle = socket.try_clone().expect("socket handle");
        let connection = zbus::blocking::connection::Builder::async_io_unix_stream(socket)
            .serve_at(LISTENING.0, LISTENING.1)
            .expect("first object")
            .build()
            .expect("bus connection");
        (connection, handle)
    }

    fn provider(&self) -> LinuxProvider {
        LinuxProvider {
            a11y_bus: Mutex::new(self.connect()),
            handle_cache: Arc::new(Mutex::new(HandleTable::new(MAX_CACHED_ELEMENTS))),
            action_indices: Arc::new(Mutex::new(BoundedHandleCache::new(MAX_CACHED_ELEMENTS))),
            window_manager: WindowManager::new(),
            gtk4: Gtk4Geometry::default(),
        }
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        // Teardown of a test fixture: a daemon that already exited is fine.
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Registry {
    apps: Vec<String>,
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Registry {
    fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
        self.apps
            .iter()
            .map(|app| {
                (
                    app.clone(),
                    zbus::zvariant::OwnedObjectPath::try_from(ROOT).expect("root path"),
                )
            })
            .collect()
    }
}

struct App;

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl App {
    #[zbus(property)]
    fn name(&self) -> &str {
        "Healthy"
    }
}

/// Closes its own connection when asked for its name, so the call is
/// pending when the application leaves the bus.
struct Exiting {
    socket: UnixStream,
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Exiting {
    #[zbus(property)]
    fn name(&self) -> String {
        self.socket
            .shutdown(std::net::Shutdown::Both)
            .expect("close the application's connection");
        "never delivered".into()
    }
}

/// Stays on the bus and answers its name read with `NoReply`.
struct Refusing;

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Refusing {
    #[zbus(property)]
    fn name(&self) -> zbus::fdo::Result<String> {
        Err(zbus::fdo::Error::NoReply("still on the bus".into()))
    }
}

/// Closes its own connection when asked for its children.
struct ExitingWindows {
    socket: UnixStream,
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl ExitingWindows {
    fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
        self.socket
            .shutdown(std::net::Shutdown::Both)
            .expect("close the application's connection");
        Vec::new()
    }
}

/// An application with one `ACTIVE` top-level window.
struct ActiveApp {
    bus_name: String,
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl ActiveApp {
    fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
        vec![(
            self.bus_name.clone(),
            zbus::zvariant::OwnedObjectPath::try_from("/window").expect("window path"),
        )]
    }

    #[zbus(property)]
    fn name(&self) -> &str {
        "Focused"
    }
}

struct ActiveWindow;

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl ActiveWindow {
    fn get_state(&self) -> Vec<u32> {
        // AtspiStateType::ACTIVE = 1.
        vec![1 << 1, 0]
    }
}

fn unique_name(connection: &Connection) -> String {
    connection
        .unique_name()
        .expect("bus connections have a unique name")
        .to_string()
}

fn serve_registry(bus: &TestBus, apps: Vec<String>) -> Connection {
    let registry = bus.connect();
    registry
        .object_server()
        .at(ROOT, Registry { apps })
        .expect("registry root");
    registry
        .request_name("org.a11y.atspi.Registry")
        .expect("registry name");
    registry
}

#[test]
fn list_apps_skips_an_app_that_exits_during_its_name_read() {
    let bus = TestBus::start("exiting-app");
    let healthy = bus.connect();
    healthy.object_server().at(ROOT, App).expect("healthy app");
    let (exiting, socket) = bus.connect_closable();
    exiting
        .object_server()
        .at(ROOT, Exiting { socket })
        .expect("exiting app");
    let _registry = serve_registry(&bus, vec![unique_name(&exiting), unique_name(&healthy)]);

    let apps = bus
        .provider()
        .list_apps()
        .expect("an app that left the bus is not a failed listing");

    let names: Vec<_> = apps.iter().filter_map(|a| a.name.as_deref()).collect();
    assert_eq!(names, ["Healthy"]);
}

#[test]
fn list_apps_fails_on_a_no_reply_from_an_app_still_on_the_bus() {
    let bus = TestBus::start("refusing-app");
    let refusing = bus.connect();
    refusing
        .object_server()
        .at(ROOT, Refusing)
        .expect("refusing app");
    let _registry = serve_registry(&bus, vec![unique_name(&refusing)]);

    let err = bus
        .provider()
        .list_apps()
        .expect_err("an app that is still on the bus did not leave");

    assert!(
        matches!(&err, Error::Platform { message, .. }
            if message.contains("NoReply") && message.contains(&unique_name(&refusing))),
        "{err:?}"
    );
}

#[test]
fn focused_app_skips_an_app_that_exits_while_its_windows_are_read() {
    let bus = TestBus::start("exiting-windows");
    let (exiting, socket) = bus.connect_closable();
    exiting
        .object_server()
        .at(ROOT, ExitingWindows { socket })
        .expect("exiting app");
    let focused = bus.connect();
    focused
        .object_server()
        .at(
            ROOT,
            ActiveApp {
                bus_name: unique_name(&focused),
            },
        )
        .expect("focused app");
    focused
        .object_server()
        .at("/window", ActiveWindow)
        .expect("active window");
    let _registry = serve_registry(&bus, vec![unique_name(&exiting), unique_name(&focused)]);

    let app = bus
        .provider()
        .focused_app()
        .expect("an app that left the bus is not a failed lookup");

    assert_eq!(app.name.as_deref(), Some("Focused"));
}

struct EventRegistry;

#[zbus::interface(name = "org.a11y.atspi.Registry")]
impl EventRegistry {
    fn register_event(&self, _event: &str) {}
    fn deregister_event(&self, _event: &str) {}
}

struct BurstTarget {
    armed: Arc<std::sync::atomic::AtomicBool>,
}

const BURST: usize = 80;

async fn emit_focus(conn: &zbus::Connection) {
    let props = HashMap::<String, zbus::zvariant::OwnedValue>::new();
    conn.emit_signal(
        None::<&str>,
        "/button",
        "org.a11y.atspi.Event.Focus",
        "Focus",
        &("", 0i32, 0i32, zbus::zvariant::Value::from(0i32), props),
    )
    .await
    .expect("focus signal");
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl BurstTarget {
    async fn get_role(&self, #[zbus(connection)] conn: &zbus::Connection) -> u32 {
        // Put more than zbus's 64 queued signals ahead of the first
        // snapshot reply, independent of how quickly the worker runs.
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            for _ in 0..BURST {
                emit_focus(conn).await;
            }
        }
        43 // ATSPI_ROLE_PUSH_BUTTON
    }

    #[zbus(property)]
    fn name(&self) -> &str {
        "Submit"
    }
}

#[test]
fn event_burst_during_snapshot_survives_resubscription() {
    use std::time::{Duration, Instant};
    let bus = TestBus::start("event-burst");
    let app = bus.connect();
    let registry = serve_registry(&bus, vec![unique_name(&app)]);
    registry
        .object_server()
        .at("/org/a11y/atspi/registry", EventRegistry)
        .unwrap();
    app.object_server()
        .at(ROOT, Registry { apps: vec![] })
        .unwrap();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    app.object_server()
        .at(
            "/button",
            BurstTarget {
                armed: armed.clone(),
            },
        )
        .unwrap();
    let provider = bus.provider();
    for _ in 0..2 {
        let sub = crate::events::subscribe_with(
            &provider,
            std::process::id(),
            "App".into(),
            None,
            || Ok(bus.connect()),
        )
        .unwrap();
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        futures_lite::future::block_on(emit_focus(app.inner()));
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..=BURST {
            let event = sub
                .recv(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            assert_eq!(event.kind, xa11y_core::EventKind::FocusChanged);
            assert_eq!(event.target.unwrap().name.as_deref(), Some("Submit"));
        }
        let (done, closed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(sub);
            done.send(()).unwrap();
        });
        closed
            .recv_timeout(Duration::from_secs(5))
            .expect("unsubscribe");
    }
}

/// An accessible that counts how often its role is read, which is the first
/// read of every event snapshot.
struct Counted {
    role: u32,
    children: Vec<&'static str>,
    role_reads: Arc<std::sync::atomic::AtomicUsize>,
    child_reads: Arc<std::sync::atomic::AtomicUsize>,
}

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Counted {
    fn get_role(&self) -> u32 {
        self.role_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.role
    }

    fn get_state(&self) -> Vec<u32> {
        // SHOWING = 25, VISIBLE = 30.
        vec![1 << 25 | 1 << 30, 0]
    }

    fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
        self.child_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.children
            .iter()
            .map(|path| {
                (
                    String::new(),
                    zbus::zvariant::OwnedObjectPath::try_from(*path).expect("child path"),
                )
            })
            .collect()
    }

    #[zbus(property)]
    fn parent(&self) -> (String, zbus::zvariant::OwnedObjectPath) {
        (
            String::new(),
            zbus::zvariant::OwnedObjectPath::try_from("/window").expect("parent path"),
        )
    }

    #[zbus(property)]
    fn name(&self) -> &str {
        "Counted"
    }
}

/// An application with one window at `/window` and a button at `/button`,
/// and a second window at `/late` that it does not list until it opens.
struct CountedApp {
    bus: TestBus,
    app: Connection,
    _registry: Connection,
    reads: HashMap<&'static str, Arc<std::sync::atomic::AtomicUsize>>,
    root_child_reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl CountedApp {
    fn start(name: &str) -> Self {
        let bus = TestBus::start(name);
        let app = bus.connect();
        let registry = serve_registry(&bus, vec![unique_name(&app)]);
        registry
            .object_server()
            .at("/org/a11y/atspi/registry", EventRegistry)
            .expect("event registry");
        let mut reads = HashMap::new();
        let root_child_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for (path, role, children) in [
            (ROOT, 75, vec!["/window"]),
            ("/window", 23, vec!["/button"]),
            ("/late", 23, vec![]),
            ("/button", 43, vec![]),
        ] {
            let role_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            reads.insert(path, role_reads.clone());
            let child_reads = if path == ROOT {
                root_child_reads.clone()
            } else {
                Arc::default()
            };
            app.object_server()
                .at(
                    path,
                    Counted {
                        role,
                        children,
                        role_reads,
                        child_reads,
                    },
                )
                .expect("accessible");
        }
        Self {
            bus,
            app,
            _registry: registry,
            reads,
            root_child_reads,
        }
    }

    fn subscribe(&self, kinds: Option<&[&str]>) -> Subscription {
        let provider = self.bus.provider();
        crate::events::subscribe_with(&provider, std::process::id(), "App".into(), kinds, || {
            Ok(self.bus.connect())
        })
        .expect("subscribe")
    }

    fn emit(&self, path: &str, interface: &str, member: &str, detail: &str, detail1: i32) {
        self.app
            .emit_signal(
                None::<&str>,
                path,
                format!("org.a11y.atspi.Event.{interface}"),
                member,
                &(
                    detail,
                    detail1,
                    0i32,
                    zbus::zvariant::Value::from(0i32),
                    HashMap::<String, zbus::zvariant::OwnedValue>::new(),
                ),
            )
            .expect("signal");
    }

    fn role_reads(&self, path: &str) -> usize {
        self.reads[path].load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn next_event(sub: &Subscription) -> xa11y_core::Event {
    sub.recv(std::time::Duration::from_secs(5))
        .expect("an event within 5s")
}

#[test]
fn a_signal_that_maps_to_no_event_is_not_read() {
    use xa11y_core::EventKind;
    let app = CountedApp::start("unmapped-signal");
    let sub = app.subscribe(None);
    for _ in 0..5 {
        app.emit("/button", "Object", "BoundsChanged", "", 0);
        app.emit("/button", "Object", "StateChanged", "defunct", 1);
    }
    // Signals are dispatched in order, so this one's arrival means the
    // others have been handled.
    app.emit("/button", "Focus", "Focus", "", 0);
    let event = next_event(&sub);
    assert_eq!(event.kind, EventKind::FocusChanged);
    assert_eq!(
        event.target.expect("target").name.as_deref(),
        Some("Counted")
    );
    assert_eq!(
        app.role_reads("/button"),
        1,
        "only the focus target is read"
    );
}

#[test]
fn a_filtered_subscription_reads_only_what_its_kinds_need() {
    use xa11y_core::EventKind;
    let app = CountedApp::start("filtered-signals");
    let before = app
        .root_child_reads
        .load(std::sync::atomic::Ordering::SeqCst);
    let sub = app.subscribe(Some(&["focus_changed"]));
    // One read of the application remains: it is what makes the registry
    // registration effective before `subscribe` returns.
    let root_reads = app
        .root_child_reads
        .load(std::sync::atomic::Ordering::SeqCst)
        - before;
    assert_eq!(root_reads, 1);
    assert_eq!(app.role_reads("/window"), 0, "no window is seeded");

    app.emit("/button", "Object", "ValueChanged", "", 0);
    app.emit("/button", "Object", "PropertyChange", "accessible-name", 0);
    app.emit("/button", "Object", "StateChanged", "showing", 1);
    app.emit(ROOT, "Object", "ChildrenChanged", "add", 0);
    app.emit("/late", "Window", "Create", "", 0);
    app.emit("/button", "Object", "StateChanged", "focused", 1);
    // `focused` maps to FocusChanged and StateChanged; only one was asked for.
    app.emit("/button", "Focus", "Focus", "", 0);
    for _ in 0..2 {
        assert_eq!(next_event(&sub).kind, EventKind::FocusChanged);
    }
    assert!(sub.try_recv().is_none());
    assert_eq!(app.role_reads("/button"), 2, "one read per focus signal");
    assert_eq!(app.role_reads("/late"), 0);
    assert_eq!(
        app.root_child_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            - before,
        1,
        "no rescan of the windows"
    );
}

#[test]
fn a_window_closed_subscription_still_tracks_windows_that_open() {
    use xa11y_core::EventKind;
    let app = CountedApp::start("window-closed-only");
    let sub = app.subscribe(Some(&["window_closed"]));
    // `/late` opens after subscribe. Its WindowOpened is not delivered, but
    // must be recorded or its close would look like an unknown window's.
    app.emit("/late", "Window", "Create", "", 0);
    app.emit("/button", "Object", "StateChanged", "defunct", 1);
    app.emit("/late", "Object", "StateChanged", "defunct", 1);
    app.emit("/late", "Window", "Destroy", "", 0);
    // Open before subscribe: closed from the seeded state.
    app.emit("/window", "Object", "StateChanged", "defunct", 1);
    for path in ["/late", "/window"] {
        let event = next_event(&sub);
        assert_eq!(event.kind, EventKind::WindowClosed);
        let target = event.target.expect("a closed window's target");
        assert_eq!(target.stable_id.as_deref(), Some(path), "one close each");
    }
    assert_eq!(app.role_reads("/button"), 0);
}
