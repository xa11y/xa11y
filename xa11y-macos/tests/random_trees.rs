//! Random selectors against random trees, through the real accessibility API.
//!
//! The test starts itself again as an application whose window has a random
//! tree of accessibility elements for content, with no views behind it.
//! Everything between that and the answers is the real thing. The tree is
//! known, so this checks how the provider reads it as well as how it resolves
//! selectors.
//!
//! It needs the Accessibility permission, so like an `#[ignore]`d test it runs
//! only with `-- --ignored`. `XA11Y_RANDOM_SEED` and `XA11Y_RANDOM_TREES` run
//! other and more cases.

#[cfg(target_os = "macos")]
mod app {
    use std::sync::Arc;

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{
        define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly,
    };
    use objc2_app_kit::*;
    use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString};
    use xa11y_core::random_app::{App, WINDOW};
    use xa11y_core::Role;

    /// Counts how often the children of `node` are listed.
    pub struct Counter {
        app: Arc<App>,
        node: usize,
    }

    impl Counter {
        fn new(app: &Arc<App>, node: usize) -> Self {
            let app = Arc::clone(app);
            Self { app, node }
        }

        fn count(&self) {
            self.app.count_listing(self.node);
        }
    }

    define_class!(
        // SAFETY: the superclass may be subclassed, and there is no Drop.
        #[unsafe(super(NSAccessibilityElement))]
        #[name = "XA11YRandomNode"]
        #[ivars = Counter]
        struct Node;

        impl Node {
            #[unsafe(method_id(accessibilityChildren))]
            fn children(&self) -> Option<Retained<NSArray>> {
                self.ivars().count();
                // SAFETY: the signature above, which is the superclass's.
                unsafe { msg_send![super(self), accessibilityChildren] }
            }
        }
    );

    define_class!(
        // SAFETY: the superclass may be subclassed, and there is no Drop.
        #[unsafe(super(NSWindow))]
        #[thread_kind = MainThreadOnly]
        #[name = "XA11YRandomWindow"]
        #[ivars = Counter]
        struct Window;

        impl Window {
            #[unsafe(method_id(accessibilityChildren))]
            fn children(&self) -> Option<Retained<NSArray>> {
                self.ivars().count();
                // SAFETY: the signature above, which is the superclass's.
                unsafe { msg_send![super(self), accessibilityChildren] }
            }
        }
    );

    fn frame() -> NSRect {
        NSRect::new(NSPoint::new(100.0, 100.0), NSSize::new(200.0, 200.0))
    }

    /// The accessibility elements below `node`, which is `parent`.
    fn children(app: &Arc<App>, node: usize, parent: &AnyObject) -> Retained<NSArray> {
        let children = app.tree.children[node].iter().map(|child| {
            let new = Node::alloc().set_ivars(Counter::new(app, *child));
            // SAFETY: the superclass's designated initializer.
            let new: Retained<Node> = unsafe { msg_send![super(new), init] };
            let data = &app.tree.nodes[*child];
            let name = NSString::from_str(data.name.as_deref().unwrap_or(""));
            new.setAccessibilityElement(true);
            new.setAccessibilityFrame(frame());
            new.setAccessibilityIdentifier(Some(&NSString::from_str(&child.to_string())));
            // SAFETY: AppKit's constants, a string for a value, and parents
            // and children that are accessibility objects.
            unsafe {
                new.setAccessibilityParent(Some(parent));
                new.setAccessibilityRole(Some(match data.role {
                    Role::Group => NSAccessibilityGroupRole,
                    Role::List => NSAccessibilityListRole,
                    Role::Button => NSAccessibilityButtonRole,
                    Role::StaticText => NSAccessibilityStaticTextRole,
                    other => panic!("random trees have no {other:?}"),
                }));
                // The places applications put a name.
                match (data.role, child % 2) {
                    (Role::StaticText, _) => new.setAccessibilityValue(Some(&name)),
                    (_, 0) => new.setAccessibilityTitle(Some(&name)),
                    _ => new.setAccessibilityLabel(Some(&name)),
                }
                new.setAccessibilityChildren(Some(&children(app, *child, &new)));
            }
            Retained::<AnyObject>::from(Retained::into_super(Retained::into_super(new)))
        });
        NSArray::from_retained_slice(&children.collect::<Vec<_>>())
    }

    /// Be the application, until the test ends.
    pub fn run(app: Arc<App>) {
        let main = MainThreadMarker::new().expect("the main thread");
        let application = NSApplication::sharedApplication(main);
        // It takes no focus, and has no Dock icon.
        application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let window = Window::alloc(main).set_ivars(Counter::new(&app, WINDOW));
        // A borderless window has no title bar, which would be more nodes.
        // SAFETY: the superclass's designated initializer.
        let window: Retained<Window> = unsafe {
            msg_send![
                super(window),
                initWithContentRect: frame(),
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        window.setTitle(&NSString::from_str("window"));
        window.setAccessibilityIdentifier(Some(&NSString::from_str(&WINDOW.to_string())));
        // SAFETY: the array holds accessibility elements.
        unsafe { window.setAccessibilityChildren(Some(&children(&app, WINDOW, &window))) };
        window.orderFrontRegardless();
        app.ready();
        application.run();
    }
}

#[cfg(target_os = "macos")]
fn main() {
    use xa11y_core::random_app::{check_provider, App};

    if let Some(app) = App::from_env() {
        return app::run(app);
    }
    if !std::env::args().any(|arg| arg == "--ignored" || arg == "--include-ignored") {
        println!("random trees ... ignored, needs the Accessibility permission");
        return;
    }
    let provider = xa11y_macos::MacOSProvider::new().expect("the Accessibility permission");
    check_provider(&provider, 12, |element| {
        element.stable_id.as_deref()?.parse().ok()
    });
    println!("random trees ... ok");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
