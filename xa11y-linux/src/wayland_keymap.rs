//! The keyboard layout the Wayland uinput backend types through.
//!
//! A uinput key event carries a keycode, and the compositor turns it into a
//! character with the keymap it gives the seat. A character must therefore go
//! out as the key (and modifiers) that produce it in that keymap: `a` is
//! `KEY_A` on a US layout and `KEY_Q` on a French one.
//!
//! The keymap is read from the compositor (`wl_keyboard.keymap`) for each key
//! press and each typed text, as the pointer extent is, so a layout change
//! takes effect at once. `XA11Y_XKB_LAYOUT` is an explicit override: an xkb
//! layout name such as `fr` or `de(nodeadkeys)`, for a session with no
//! compositor to ask, or a compositor that gives the uinput keyboard another
//! layout than the seat's (Sway can configure layouts per device).
//!
//! A keymap can hold several layouts, and the compositor tells only the
//! client with keyboard focus which one is active. A keysym that every layout
//! of the keymap puts on the same key is sent. For one the layouts disagree
//! on, the desktop is asked which layout is active (see
//! [`crate::wayland_layout`]), and without an answer the keysym is refused,
//! since either choice could type another character.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;

use wayland_client::protocol::{wl_keyboard, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use xa11y_core::{Error, Result};
use xkbcommon::xkb;

use crate::input::{char_keysym, XK_SHIFT_L};
use crate::wayland_layout::Active;

pub(crate) const LAYOUT_VAR: &str = "XA11Y_XKB_LAYOUT";

const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;

/// A key no keyboard has. xkb layouts put `ISO_Level3_Shift` on it for their
/// own redirects, before the real AltGr key.
const XKB_LEVEL3_PLACEHOLDER: &str = "LVL3";

/// The last key the virtual keyboard declares. Codes from 0x100 are buttons,
/// and a device with those is no longer a keyboard to libinput.
pub(crate) const LAST_KEY: u16 = 255;

/// How to produce one keysym: the key to tap and the modifier keys to hold
/// around it, all as evdev key codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stroke {
    pub(crate) key: u16,
    pub(crate) held: [Option<u16>; 2],
}

/// What a keymap is compiled from. Equal specs compile to equal keymaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Spec {
    Layout(String),
    Compositor(String),
}

impl Spec {
    /// The override when set, otherwise the keymap of the compositor's seat.
    pub(crate) fn current() -> Result<Self> {
        if let Some(layout) = layout_override(std::env::var_os(LAYOUT_VAR))? {
            return Ok(Self::Layout(layout));
        }
        let conn = Connection::connect_to_env().map_err(|e| {
            Error::platform(
                -1,
                format!(
                    "the uinput keyboard needs the keyboard layout, and there is no Wayland \
                     compositor to read it from ({e}); set {LAYOUT_VAR}"
                ),
            )
        })?;
        compositor_keymap(conn).map(Self::Compositor)
    }

    pub(crate) fn compile(&self) -> Result<LayoutKeymap> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let flags = xkb::KEYMAP_COMPILE_NO_FLAGS;
        match self {
            Self::Layout(layout) => {
                xkb::Keymap::new_from_names(&context, "", "", layout, "", None, flags)
                    .map(|keymap| LayoutKeymap::from_xkb(&keymap, format!("{LAYOUT_VAR}={layout}")))
                    .ok_or_else(|| Error::InvalidConfig {
                        message: format!(
                            "{LAYOUT_VAR}={layout:?} is not an xkb layout that xkbcommon can \
                             compile; use a name such as \"us\" or \"de(nodeadkeys)\", or unset \
                             it to read the layout from the compositor"
                        ),
                    })
            }
            Self::Compositor(text) => xkb::Keymap::new_from_string(
                &context,
                text.clone(),
                xkb::KEYMAP_FORMAT_TEXT_V1,
                flags,
            )
            .map(|keymap| LayoutKeymap::from_xkb(&keymap, "Wayland compositor's keymap".into()))
            .ok_or_else(|| unknown_layout("xkbcommon could not compile the compositor's keymap")),
        }
    }
}

fn unknown_layout(what: &str) -> Error {
    Error::platform(
        -1,
        format!(
            "{what}, so the layout the uinput keyboard types through is unknown; set {LAYOUT_VAR}"
        ),
    )
}

/// The override: `None` when unset, an error when set to nothing.
fn layout_override(value: Option<OsString>) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.to_str().map(str::trim) {
        Some(layout) if !layout.is_empty() => Ok(Some(layout.to_owned())),
        _ => Err(Error::InvalidConfig {
            message: format!(
                "{LAYOUT_VAR}={value:?} is not an xkb layout name; unset it to read the layout \
                 from the compositor"
            ),
        }),
    }
}

/// For each layout of a keymap, the stroke that produces each keysym.
pub(crate) struct LayoutKeymap {
    source: String,
    layouts: Vec<(String, HashMap<u32, Stroke>)>,
}

impl LayoutKeymap {
    fn from_xkb(keymap: &xkb::Keymap, source: String) -> Self {
        let layouts = (0..keymap.num_layouts())
            .map(|layout| {
                (
                    keymap.layout_get_name(layout).to_owned(),
                    layout_strokes(keymap, layout),
                )
            })
            .collect();
        Self { source, layouts }
    }

    /// The stroke for `keysym`, or `None` when the layout has none. `active`
    /// is asked for the active layout only when the layouts put the keysym on
    /// different keys, and the error says why that leaves it undecided.
    pub(crate) fn stroke(
        &self,
        keysym: u32,
        active: impl FnOnce() -> Active,
    ) -> std::result::Result<Option<Stroke>, String> {
        let mut strokes = self
            .layouts
            .iter()
            .map(|(_, table)| table.get(&keysym).copied());
        let first = strokes.next().flatten();
        if strokes.all(|stroke| stroke == first) {
            return Ok(first);
        }
        let undecided = |why: String| {
            let names: Vec<&str> = self.layouts.iter().map(|(name, _)| name.as_str()).collect();
            format!(
                "keysym {} (0x{keysym:04x}): the layouts of the {} ({}) do not put it on the \
                 same key, and {why}; set {LAYOUT_VAR} to the active layout",
                xkb::keysym_get_name(xkb::Keysym::new(keysym)),
                self.source,
                names.join(", ")
            )
        };
        let active = active()
            .map_err(|why| undecided(format!("which one is active is not known: {why}")))?;
        self.layouts
            .iter()
            .find(|(name, _)| *name == active)
            .map(|(_, table)| table.get(&keysym).copied())
            .ok_or_else(|| undecided(format!("the active layout {active:?} is not one of them")))
    }
}

/// The name xkb gives a layout, as a keymap that holds it names it.
pub(crate) fn layout_name(layout: &str, variant: &str) -> Option<String> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let flags = xkb::KEYMAP_COMPILE_NO_FLAGS;
    xkb::Keymap::new_from_names(&context, "", "", layout, variant, None, flags)
        .map(|keymap| keymap.layout_get_name(0).to_owned())
}

/// Keysym → stroke for one layout. Keys are tried in key code order, and for
/// each key the plain level before Shift, AltGr and both, so a keysym on
/// several keys takes the first.
///
/// A keymap names most characters outside ASCII by a legacy keysym (`eacute`,
/// `EuroSign`, `Cyrillic_a`), while typed text asks for `char_keysym` of the
/// character, so each stroke is also listed under that keysym.
fn layout_strokes(keymap: &xkb::Keymap, layout: xkb::LayoutIndex) -> HashMap<u32, Stroke> {
    let plain = syms_while_holding(keymap, layout, &[]);
    let key_for = |keysym: u32| {
        (1..=LAST_KEY).zip(&plain).find_map(|(key, sym)| {
            let real = keymap.key_get_name(xkb_keycode(key)) != Some(XKB_LEVEL3_PLACEHOLDER);
            (*sym == keysym && real).then_some(key)
        })
    };
    let shift = key_for(XK_SHIFT_L);
    let level3 = key_for(XK_ISO_LEVEL3_SHIFT);
    // A layout without AltGr has no key for the last two.
    let reachable: Vec<(Vec<u16>, Vec<u32>)> =
        [vec![], vec![shift], vec![level3], vec![shift, level3]]
            .into_iter()
            .filter_map(|held| held.into_iter().collect::<Option<Vec<u16>>>())
            .map(|held| {
                let syms = syms_while_holding(keymap, layout, &held);
                (held, syms)
            })
            .collect();
    let mut strokes = HashMap::new();
    for key in 1..=LAST_KEY {
        for (held, syms) in &reachable {
            let sym = syms[usize::from(key) - 1];
            let stroke = Stroke {
                key,
                held: [held.first().copied(), held.get(1).copied()],
            };
            let typed = char::from_u32(xkb::keysym_to_utf32(xkb::Keysym::new(sym)))
                .filter(|c| !c.is_control())
                .map(char_keysym);
            for keysym in [Some(sym).filter(|sym| *sym != 0), typed]
                .into_iter()
                .flatten()
            {
                strokes.entry(keysym).or_insert(stroke);
            }
        }
    }
    strokes
}

/// The keysym of every key from 1 to `LAST_KEY` while the `held` keys are
/// down, as an xkb client computes it.
fn syms_while_holding(keymap: &xkb::Keymap, layout: xkb::LayoutIndex, held: &[u16]) -> Vec<u32> {
    let mut state = xkb::State::new(keymap);
    state.update_mask(0, 0, 0, 0, 0, layout);
    for key in held {
        state.update_key(xkb_keycode(*key), xkb::KeyDirection::Down);
    }
    (1..=LAST_KEY)
        .map(|key| state.key_get_one_sym(xkb_keycode(key)).raw())
        .collect()
}

/// An xkb keycode is the evdev key code plus 8.
fn xkb_keycode(key: u16) -> xkb::Keycode {
    xkb::Keycode::new(u32::from(key) + 8)
}

#[derive(Default)]
struct KeymapQuery {
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keymap: Option<std::io::Result<String>>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for KeymapQuery {
    fn event(
        _state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_seat" {
                registry.bind::<wl_seat::WlSeat, (), Self>(name, version.min(7), qh, ());
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for KeymapQuery {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for KeymapQuery {
    fn event(
        state: &mut Self,
        _keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            state.keymap = Some(match format {
                WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) => keymap_text(fd, size),
                other => Err(std::io::Error::other(format!(
                    "keymap format {other:?} is not xkb_v1"
                ))),
            });
        }
    }
}

fn keymap_text(fd: OwnedFd, size: u32) -> std::io::Result<String> {
    let mut bytes = vec![0; size as usize];
    std::fs::File::from(fd).read_exact_at(&mut bytes, 0)?;
    // The size counts the NUL that ends the text.
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The keymap text of the first seat that has a keyboard.
fn compositor_keymap(conn: Connection) -> Result<String> {
    let mut queue = conn.new_event_queue::<KeymapQuery>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = KeymapQuery::default();
    // The registry names the seats, a seat says it has a keyboard, and the
    // keyboard sends its keymap: one roundtrip each.
    for step in ["registry", "seat capabilities", "keyboard keymap"] {
        queue
            .roundtrip(&mut state)
            .map_err(|e| unknown_layout(&format!("reading the Wayland {step} failed ({e})")))?;
    }
    if state.keyboard.is_none() {
        return Err(unknown_layout(
            "the Wayland compositor has no seat with a keyboard",
        ));
    }
    match state.keymap {
        Some(Ok(text)) => Ok(text),
        Some(Err(e)) => Err(unknown_layout(&format!(
            "the keymap of the Wayland compositor's keyboard could not be read ({e})"
        ))),
        None => Err(unknown_layout(
            "the Wayland compositor sent its keyboard no keymap",
        )),
    }
}

#[cfg(test)]
mod tests {
    use evdev::KeyCode;

    use super::*;

    fn layout(names: &str) -> LayoutKeymap {
        Spec::Layout(names.into())
            .compile()
            .expect("xkbcommon ships this layout")
    }

    fn no_desktop() -> Active {
        Err("the test has no desktop".to_owned())
    }

    fn stroke(keymap: &LayoutKeymap, c: char) -> Option<Stroke> {
        keymap
            .stroke(char_keysym(c), no_desktop)
            .expect("the layouts agree")
    }

    fn keys(key: KeyCode, held: &[KeyCode]) -> Option<Stroke> {
        Some(Stroke {
            key: key.code(),
            held: [
                held.first().map(|k| k.code()),
                held.get(1).map(|k| k.code()),
            ],
        })
    }

    #[test]
    fn a_character_is_the_key_that_types_it_in_the_layout() {
        let shift = KeyCode::KEY_LEFTSHIFT;
        let altgr = KeyCode::KEY_RIGHTALT;
        for (names, c, expected) in [
            ("us", 'a', keys(KeyCode::KEY_A, &[])),
            ("us", 'A', keys(KeyCode::KEY_A, &[shift])),
            ("us", '@', keys(KeyCode::KEY_2, &[shift])),
            ("fr", 'a', keys(KeyCode::KEY_Q, &[])),
            ("fr", '1', keys(KeyCode::KEY_1, &[shift])),
            ("fr", '@', keys(KeyCode::KEY_0, &[altgr])),
            ("fr", '\u{e9}', keys(KeyCode::KEY_2, &[])),
            ("de", '\u{20ac}', keys(KeyCode::KEY_E, &[altgr])),
            ("ru", '\u{444}', keys(KeyCode::KEY_A, &[])),
            ("de", 'z', keys(KeyCode::KEY_Y, &[])),
            ("de", '@', keys(KeyCode::KEY_Q, &[altgr])),
            (
                "de(nodeadkeys)",
                '~',
                keys(KeyCode::KEY_RIGHTBRACE, &[altgr]),
            ),
            ("us", '\u{65e5}', None),
        ] {
            assert_eq!(stroke(&layout(names), c), expected, "{c:?} on {names}");
        }
    }

    #[test]
    fn a_character_the_layouts_disagree_on_is_refused_and_one_they_share_is_typed() {
        let keymap = layout("us,de");
        assert_eq!(stroke(&keymap, 'a'), keys(KeyCode::KEY_A, &[]));
        for c in ['z', '@', '\u{f6}'] {
            let message = keymap
                .stroke(char_keysym(c), no_desktop)
                .expect_err("US and German differ here");
            assert!(
                message.contains("English (US), German")
                    && message.contains("the test has no desktop")
                    && message.contains(LAYOUT_VAR),
                "{message}"
            );
        }
    }

    #[test]
    fn a_character_the_layouts_disagree_on_is_the_key_of_the_active_layout() {
        let keymap = layout("us,de(nodeadkeys)");
        let z = char_keysym('z');
        for (active, key) in [
            ("English (US)", KeyCode::KEY_Z),
            ("German (no dead keys)", KeyCode::KEY_Y),
        ] {
            assert_eq!(
                keymap.stroke(z, || Ok(active.to_owned())),
                Ok(keys(key, &[])),
                "{active}"
            );
        }
        let message = keymap
            .stroke(z, || Ok("French".to_owned()))
            .expect_err("the keymap has no French layout");
        assert!(
            message.contains("\"French\" is not one of them"),
            "{message}"
        );
        assert_eq!(
            layout_name("de", "nodeadkeys").as_deref(),
            Some("German (no dead keys)")
        );
    }

    #[test]
    fn the_override_is_a_layout_name_or_an_error_that_names_the_variable() {
        assert_eq!(layout_override(None).expect("unset"), None);
        assert_eq!(
            layout_override(Some(" fr ".into())).expect("a name"),
            Some("fr".to_owned())
        );
        for error in [
            layout_override(Some("".into())).map(drop),
            Spec::Layout("no-such-layout".into()).compile().map(drop),
        ] {
            let error = error.expect_err("not a layout");
            assert!(matches!(error, Error::InvalidConfig { .. }), "{error:?}");
            assert!(error.to_string().contains(LAYOUT_VAR), "{error}");
        }
    }
}

/// `compositor_keymap` against a hermetic mock compositor: the real registry
/// walk, seat bind, `get_keyboard` and keymap read.
#[cfg(test)]
mod compositor_mock_tests {
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use evdev::KeyCode;
    use wayland_client::Connection;
    use wayland_server::protocol::wl_keyboard::{self, WlKeyboard};
    use wayland_server::protocol::wl_seat::{self, WlSeat};
    use wayland_server::{backend::ClientData, Dispatch, Display, DisplayHandle, GlobalDispatch};
    use xa11y_core::Error;
    use xkbcommon::xkb;

    use super::{Spec, LAYOUT_VAR};
    use crate::input::char_keysym;

    /// A seat whose keyboard, when it has one, sends this keymap text.
    struct MockServer {
        keymap: Option<String>,
    }
    struct ClientState;
    impl ClientData for ClientState {}

    impl GlobalDispatch<WlSeat, ()> for MockServer {
        fn bind(
            state: &mut Self,
            _handle: &DisplayHandle,
            _client: &wayland_server::Client,
            resource: wayland_server::New<WlSeat>,
            _global_data: &(),
            data_init: &mut wayland_server::DataInit<'_, Self>,
        ) {
            let seat = data_init.init(resource, ());
            seat.capabilities(if state.keymap.is_some() {
                wl_seat::Capability::Keyboard
            } else {
                wl_seat::Capability::Pointer
            });
        }
    }
    impl Dispatch<WlSeat, ()> for MockServer {
        fn request(
            state: &mut Self,
            _client: &wayland_server::Client,
            _resource: &WlSeat,
            request: wl_seat::Request,
            _data: &(),
            _dh: &DisplayHandle,
            data_init: &mut wayland_server::DataInit<'_, Self>,
        ) {
            if let wl_seat::Request::GetKeyboard { id } = request {
                let keyboard = data_init.init(id, ());
                let text = state.keymap.as_deref().expect("a seat with a keyboard");
                let mut file = tempfile().expect("keymap file");
                file.write_all(text.as_bytes()).expect("write keymap");
                file.write_all(&[0]).expect("write keymap");
                keyboard.keymap(
                    wl_keyboard::KeymapFormat::XkbV1,
                    file.as_fd(),
                    u32::try_from(text.len() + 1).expect("keymap size"),
                );
            }
        }
    }
    impl Dispatch<WlKeyboard, ()> for MockServer {
        fn request(
            _state: &mut Self,
            _client: &wayland_server::Client,
            _resource: &WlKeyboard,
            _request: wl_keyboard::Request,
            _data: &(),
            _dh: &DisplayHandle,
            _init: &mut wayland_server::DataInit<'_, Self>,
        ) {
        }
    }

    fn tempfile() -> std::io::Result<std::fs::File> {
        let path = std::env::temp_dir().join(format!(
            "xa11y-mock-wl-keymap-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        std::fs::remove_file(&path)?;
        Ok(file)
    }

    fn query(keymap: Option<String>) -> xa11y_core::Result<String> {
        let sock_path = std::env::temp_dir().join(format!(
            "xa11y-mock-wl-keymap-{}-{}.sock",
            std::process::id(),
            keymap.is_some()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind mock socket");
        listener.set_nonblocking(true).expect("nonblocking");

        let mut display: Display<MockServer> = Display::new().expect("server display");
        let mut dh = display.handle();
        dh.create_global::<MockServer, WlSeat, ()>(7, ());

        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = Arc::clone(&shutdown);
        let server = thread::spawn(move || {
            let mut state = MockServer { keymap };
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        dh.insert_client(stream, Arc::new(ClientState))
                            .expect("insert client");
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("mock accept: {e}"),
                }
                display.dispatch_clients(&mut state).expect("dispatch");
                display.flush_clients().expect("flush");
                if server_shutdown.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
        });

        let stream = UnixStream::connect(&sock_path).expect("connect mock socket");
        let conn = Connection::from_socket(stream).expect("client connection");
        let text = super::compositor_keymap(conn);

        shutdown.store(true, Ordering::Relaxed);
        server.join().expect("join server");
        let _ = std::fs::remove_file(&sock_path);
        text
    }

    #[test]
    fn types_through_the_keymap_the_seat_keyboard_sends() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let french = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "fr",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("xkbcommon ships the French layout")
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);

        let text = query(Some(french)).expect("the seat has a keyboard");
        let stroke = Spec::Compositor(text)
            .compile()
            .expect("the compositor's keymap compiles")
            .stroke(char_keysym('a'), || Err("no desktop".to_owned()))
            .expect("one layout")
            .expect("French has an a");
        assert_eq!(stroke.key, KeyCode::KEY_Q.code());
    }

    #[test]
    fn a_seat_without_a_keyboard_asks_for_the_override() {
        let error = query(None).expect_err("no keyboard, no keymap");
        assert!(matches!(error, Error::Platform { .. }), "{error:?}");
        assert!(error.to_string().contains(LAYOUT_VAR), "{error}");
    }
}
