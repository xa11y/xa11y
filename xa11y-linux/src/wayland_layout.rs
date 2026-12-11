//! Which layout of the compositor's keymap is active.
//!
//! A Wayland compositor tells only the client with keyboard focus which
//! layout of its keymap is active, and the uinput backend is never that
//! client. When the layouts put a key in different places, the backend asks
//! the desktop instead, in the desktop's own way:
//!
//! - Sway: its IPC lists every keyboard with the name of its active layout.
//!   Sway keeps that state for each keyboard, so the answer is the entry of
//!   the backend's own virtual keyboard.
//! - GNOME: the Shell picks the layout from its input sources, which the
//!   settings portal gives. One source is the active one. With several the
//!   settings have no certain answer: the Shell records a switch in
//!   `mru-sources`, but not what a later change of `sources` does to the
//!   active source, so the same settings can stand for different layouts.
//!   A `grp:` option in `xkb-options` is a key that switches the layout
//!   inside the keymap, where no setting follows it.
//!
//! The answer is a layout name as xkb spells it ("German (no dead keys)"),
//! which is how the keymap names its layouts. Every other desktop, and every
//! case above that leaves a doubt, is an error that says why.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

/// The name of the active layout, or why the desktop does not give it.
pub(crate) type Active = std::result::Result<String, String>;

const BUS_TIMEOUT: Duration = Duration::from_secs(2);
const SWAY_TIMEOUT: Duration = Duration::from_secs(2);
/// Sway lists a new keyboard a moment after the kernel makes it.
const SWAY_LISTS_KEYBOARD: Duration = Duration::from_secs(1);
const SWAY_POLL: Duration = Duration::from_millis(50);

const GNOME_SHELL: &str = "org.gnome.Shell";
const INPUT_SOURCES: &str = "org.gnome.desktop.input-sources";

/// A GNOME input source: its kind (`xkb` or `ibus`) and its id.
type Source = (String, String);

/// The desktop the backend asks. It keeps its bus connection between asks,
/// and the xkb name of each GNOME input source, which costs a keymap compile.
#[derive(Default)]
pub(crate) struct Desktop {
    bus: Option<Connection>,
    names: HashMap<Source, String>,
}

impl Desktop {
    /// The active layout of the keyboard that Sway lists as `keyboard`, or of
    /// the GNOME session.
    pub(crate) fn active_layout(&mut self, keyboard: &str) -> Active {
        if let Some(socket) = std::env::var_os("SWAYSOCK") {
            return sway_active(Path::new(&socket), keyboard);
        }
        let source = match self.bus().and_then(gnome_active) {
            Ok(source) => source,
            Err(why) => {
                // Whatever went wrong, the next ask starts on a new connection.
                self.bus = None;
                return Err(why);
            }
        };
        if let Some(name) = self.names.get(&source) {
            return Ok(name.clone());
        }
        let name = gnome_layout_name(&source)?;
        self.names.insert(source, name.clone());
        Ok(name)
    }

    fn bus(&mut self) -> std::result::Result<&Connection, String> {
        let bus = match self.bus.take() {
            Some(bus) => bus,
            None => zbus::blocking::connection::Builder::session()
                .map(|builder| builder.method_timeout(BUS_TIMEOUT))
                .and_then(|builder| builder.build())
                .map_err(|e| format!("the session bus is not reachable ({e})"))?,
        };
        Ok(self.bus.insert(bus))
    }
}

fn sway_active(socket: &Path, keyboard: &str) -> Active {
    let listed_by = Instant::now() + SWAY_LISTS_KEYBOARD;
    loop {
        let inputs = crate::window::sway_inputs(socket, SWAY_TIMEOUT)
            .map_err(|e| format!("Sway did not list its keyboards ({e})"))?;
        match sway_keyboard_layout(&inputs, keyboard) {
            Some(answer) => return answer,
            None if Instant::now() < listed_by => std::thread::sleep(SWAY_POLL),
            None => return Err(format!("Sway lists no keyboard named {keyboard:?}")),
        }
    }
}

/// The active layout of the keyboards named `keyboard` in Sway's input list:
/// `None` while it lists none. Several can carry the name, one for each
/// backend that runs, and they count only when they agree.
fn sway_keyboard_layout(inputs: &serde_json::Value, keyboard: &str) -> Option<Active> {
    let text = |input: &serde_json::Value, field: &str| {
        input
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let mut layouts = inputs
        .as_array()?
        .iter()
        .filter(|input| {
            text(input, "type").as_deref() == Some("keyboard")
                && text(input, "name").as_deref() == Some(keyboard)
        })
        .map(|input| text(input, "xkb_active_layout_name"));
    Some(match layouts.next()? {
        Some(name) if layouts.all(|other| other.as_deref() == Some(name.as_str())) => Ok(name),
        Some(_) => Err(format!(
            "Sway gives the keyboards named {keyboard:?} different active layouts"
        )),
        None => Err(format!(
            "Sway gives the keyboard {keyboard:?} no active layout"
        )),
    })
}

/// The input source the GNOME session types through.
fn gnome_active(bus: &Connection) -> std::result::Result<Source, String> {
    if !has_owner(bus, GNOME_SHELL)? {
        return Err(format!(
            "SWAYSOCK is not set and {GNOME_SHELL} is not on the session bus, and xa11y can ask \
             only Sway and GNOME"
        ));
    }
    let sources = gnome_setting(bus, "sources")?;
    let sources = sources_of(unwrapped(&sources))
        .ok_or_else(|| "GNOME's sources setting is not a list of input sources".to_owned())?;
    let options = gnome_setting(bus, "xkb-options")?;
    let options = texts_of(unwrapped(&options))
        .ok_or_else(|| "GNOME's xkb-options setting is not a list of options".to_owned())?;
    only_source(&sources, &options).cloned()
}

fn gnome_setting(bus: &Connection, key: &str) -> std::result::Result<OwnedValue, String> {
    bus.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.Settings"),
        "Read",
        &(INPUT_SOURCES, key),
    )
    .and_then(|reply| reply.body().deserialize::<OwnedValue>())
    .map_err(|e| format!("the settings portal did not give GNOME's {key} ({e})"))
}

/// The one input source of GNOME's `sources`, when no key of `options` can
/// move the keymap away from it.
fn only_source<'a>(
    sources: &'a [Source],
    options: &[String],
) -> std::result::Result<&'a Source, String> {
    let first = sources
        .first()
        .ok_or_else(|| "GNOME has no input source".to_owned())?;
    if sources.iter().any(|source| source != first) {
        let ids: Vec<&str> = sources.iter().map(|(_, id)| id.as_str()).collect();
        return Err(format!(
            "GNOME has several input sources ({}), and its settings do not tell for certain \
             which one is active",
            ids.join(", ")
        ));
    }
    if let Some(switch) = options.iter().find(|option| option.starts_with("grp:")) {
        return Err(format!(
            "GNOME's xkb-options hold {switch}, a key that switches the layout with no change \
             of the settings"
        ));
    }
    Ok(first)
}

/// The xkb name of a GNOME input source such as `("xkb", "de+nodeadkeys")`.
fn gnome_layout_name((kind, id): &Source) -> Active {
    if kind != "xkb" {
        return Err(format!(
            "GNOME's active input source {kind}:{id} is an input method, and its keyboard layout \
             is not known"
        ));
    }
    let (layout, variant) = id.split_once('+').unwrap_or((id.as_str(), ""));
    crate::wayland_keymap::layout_name(layout, variant)
        .ok_or_else(|| format!("xkbcommon has no layout for GNOME's input source {id:?}"))
}

fn has_owner(bus: &Connection, name: &str) -> std::result::Result<bool, String> {
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    )
    .and_then(|reply| reply.body().deserialize::<bool>())
    .map_err(|e| format!("the session bus did not say whether {name} runs ({e})"))
}

/// The portal wraps a setting in one variant or two, by its version.
fn unwrapped<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
    let mut value = value;
    while let Value::Value(inner) = value {
        value = inner;
    }
    value
}

fn texts_of(value: &Value<'_>) -> Option<Vec<String>> {
    let Value::Array(texts) = value else {
        return None;
    };
    texts
        .iter()
        .map(|text| match text {
            Value::Str(text) => Some(text.to_string()),
            _ => None,
        })
        .collect()
}

fn sources_of(value: &Value<'_>) -> Option<Vec<Source>> {
    let Value::Array(sources) = value else {
        return None;
    };
    sources
        .iter()
        .map(|source| {
            let Value::Structure(source) = source else {
                return None;
            };
            match source.fields() {
                [Value::Str(kind), Value::Str(id)] => Some((kind.to_string(), id.to_string())),
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYBOARD: &str = "xa11y virtual input";

    fn keyboard(name: &str, layout: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "identifier": "4617:41242:xa11y_virtual_input",
            "name": name,
            "type": "keyboard",
            "xkb_layout_names": ["English (US)", "French"],
            "xkb_active_layout_index": 1,
            "xkb_active_layout_name": layout,
        })
    }

    fn source(id: &str) -> Source {
        ("xkb".to_owned(), id.to_owned())
    }

    #[test]
    fn sway_answers_with_the_layout_of_the_keyboards_of_that_name() {
        let pointer = serde_json::json!({"name": KEYBOARD, "type": "pointer"});
        let other = keyboard("AT Translated Set 2 keyboard", Some("English (US)"));
        let ours = keyboard(KEYBOARD, Some("French"));
        let list = |inputs: &[&serde_json::Value]| serde_json::json!(inputs);

        assert_eq!(
            sway_keyboard_layout(&list(&[&pointer, &other]), KEYBOARD),
            None
        );
        assert_eq!(
            sway_keyboard_layout(&list(&[&other, &ours, &ours]), KEYBOARD),
            Some(Ok("French".to_owned()))
        );
        let english = keyboard(KEYBOARD, Some("English (US)"));
        for (inputs, why) in [
            (list(&[&ours, &english]), "different active layouts"),
            (list(&[&keyboard(KEYBOARD, None)]), "no active layout"),
        ] {
            let error = sway_keyboard_layout(&inputs, KEYBOARD)
                .expect("the keyboard is listed")
                .expect_err("no one layout");
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn gnome_has_an_answer_only_with_one_input_source_and_no_layout_key() {
        let (us, de) = (source("us"), source("de+nodeadkeys"));
        let options = |options: &[&str]| -> Vec<String> {
            options.iter().map(|option| (*option).to_owned()).collect()
        };
        let no_switch = options(&["caps:escape"]);
        assert_eq!(only_source(std::slice::from_ref(&de), &no_switch), Ok(&de));
        assert_eq!(only_source(&[us.clone(), us.clone()], &[]), Ok(&us));
        for (sources, options, why) in [
            (
                vec![us.clone(), de.clone()],
                options(&[]),
                "several input sources (us, de+nodeadkeys)",
            ),
            (
                vec![de],
                options(&["caps:escape", "grp:alt_shift_toggle"]),
                "grp:alt_shift_toggle",
            ),
            (vec![], options(&[]), "no input source"),
        ] {
            let error = only_source(&sources, &options).expect_err("no certain source");
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn sway_is_asked_until_it_lists_the_new_keyboard() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let socket =
            std::env::temp_dir().join(format!("xa11y-sway-inputs-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&socket).expect("bind fake Sway IPC socket");
        let server = std::thread::spawn(move || {
            let other = keyboard("AT Translated Set 2 keyboard", Some("English (US)"));
            let replies = [
                serde_json::json!([other]),
                serde_json::json!([other, keyboard(KEYBOARD, Some("French"))]),
            ];
            for inputs in replies {
                let (mut stream, _) = listener.accept().expect("Sway IPC request");
                let mut header = [0_u8; 14];
                stream.read_exact(&mut header).expect("request header");
                assert_eq!(&header[..6], b"i3-ipc");
                assert_eq!(
                    header[6..],
                    [0, 0, 0, 0, 100, 0, 0, 0],
                    "an empty get_inputs"
                );
                let bytes = serde_json::to_vec(&inputs).expect("response JSON");
                let mut reply = Vec::from(&b"i3-ipc"[..]);
                reply.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                reply.extend_from_slice(&100_u32.to_le_bytes());
                reply.extend_from_slice(&bytes);
                stream.write_all(&reply).expect("Sway IPC reply");
            }
        });
        assert_eq!(sway_active(&socket, KEYBOARD), Ok("French".to_owned()));
        server.join().expect("fake Sway IPC server");
        std::fs::remove_file(socket).expect("remove fake socket");
    }

    #[test]
    fn a_gnome_source_is_named_as_xkb_names_its_layout() {
        assert_eq!(
            gnome_layout_name(&source("de+nodeadkeys")),
            Ok("German (no dead keys)".to_owned())
        );
        assert_eq!(gnome_layout_name(&source("fr")), Ok("French".to_owned()));
        for (source, why) in [
            (("ibus".to_owned(), "mozc-jp".to_owned()), "input method"),
            (source("no-such-layout"), "no layout"),
        ] {
            let error = gnome_layout_name(&source).expect_err("not an xkb layout");
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn a_portal_setting_is_read_through_its_variants() {
        let sources = Value::from(vec![("xkb", "us"), ("xkb", "de+nodeadkeys")]);
        let wrapped = Value::Value(Box::new(Value::Value(Box::new(sources))));
        assert_eq!(
            sources_of(unwrapped(&wrapped)),
            Some(vec![source("us"), source("de+nodeadkeys")])
        );
        assert_eq!(sources_of(unwrapped(&Value::from(true))), None);
        assert_eq!(
            texts_of(&Value::from(vec!["grp:alt_shift_toggle"])),
            Some(vec!["grp:alt_shift_toggle".to_owned()])
        );
        assert_eq!(texts_of(&Value::from(vec![1_u32])), None);
    }
}
