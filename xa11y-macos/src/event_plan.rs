//! What each native AX notification can emit, and so which notifications a
//! subscription must register for the event kinds it asked for.
//!
//! [`Notification::emissions`] is the only mapping from a notification to
//! event kinds. Registration, the check that skips an unwanted target
//! snapshot, and the callback in `ax.rs` all read it, so a filtered
//! subscription cannot disagree with an unfiltered one about what is
//! delivered.
//!
//! Kept free of AX types so the mapping is unit-tested on every platform.

use xa11y_core::{EventKind, StateFlag};

/// Declare the notifications once: the enum, `ALL` (in registration order)
/// and the AX names all come from this list.
macro_rules! notifications {
    ($($variant:ident => $name:literal,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Notification {
            $($variant,)+
        }

        impl Notification {
            pub(crate) const ALL: &'static [Self] = &[$(Self::$variant,)+];

            pub(crate) fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

notifications! {
    Focus => "AXFocusedUIElementChanged",
    Value => "AXValueChanged",
    Title => "AXTitleChanged",
    Busy => "AXElementBusyChanged",
    WindowCreated => "AXWindowCreated",
    Destroyed => "AXUIElementDestroyed",
    FocusedWindow => "AXFocusedWindowChanged",
    Miniaturized => "AXWindowMiniaturized",
    Deminiaturized => "AXWindowDeminiaturized",
    SelectedText => "AXSelectedTextChanged",
    SelectedRows => "AXSelectedRowsChanged",
    SelectedCells => "AXSelectedCellsChanged",
    SelectedChildren => "AXSelectedChildrenChanged",
    MenuOpened => "AXMenuOpened",
    MenuClosed => "AXMenuClosed",
    Announcement => "AXAnnouncementRequested",
    LiveRegion => "AXLiveRegionChanged",
}

/// The raw roles that change what a notification emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoleClass {
    /// A checkbox or radio button, whose value is its checked state.
    Toggle,
    /// An editable text element, whose value is its text.
    Text,
    /// A static text, which its value can name.
    StaticText,
    Window,
    /// Every other role, including one that could not be read.
    Other,
}

impl RoleClass {
    const ALL: [Self; 5] = [
        Self::Toggle,
        Self::Text,
        Self::StaticText,
        Self::Window,
        Self::Other,
    ];

    pub(crate) fn of(raw_role: &str) -> Self {
        match raw_role {
            "AXCheckBox" | "AXRadioButton" => Self::Toggle,
            "AXTextField" | "AXTextArea" | "AXSearchField" => Self::Text,
            "AXStaticText" => Self::StaticText,
            "AXWindow" => Self::Window,
            _ => Self::Other,
        }
    }
}

/// One event a notification can emit.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Emission {
    /// Always this event.
    Always(EventKind),
    /// `StateChanged` for a flag whose new value the callback must read.
    State(StateFlag),
    /// `NameChanged`, unless the target's name comes from its title.
    NameUnlessTitled,
}

impl Emission {
    /// The snake_case name of the kind this emits.
    pub(crate) fn kind_name(&self) -> &'static str {
        match self {
            Self::Always(kind) => kind.to_snake_case(),
            // Every StateChanged has the same name, whatever its payload.
            Self::State(flag) => EventKind::StateChanged {
                flag: *flag,
                value: false,
            }
            .to_snake_case(),
            Self::NameUnlessTitled => EventKind::NameChanged.to_snake_case(),
        }
    }
}

impl Notification {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|n| n.name() == name)
    }

    /// Everything this notification emits for a target of `role`, in
    /// delivery order.
    pub(crate) fn emissions(self, role: RoleClass) -> &'static [Emission] {
        use Emission::{Always, NameUnlessTitled, State};
        match self {
            Self::Focus => &[Always(EventKind::FocusChanged)],
            Self::Value => match role {
                // Checkbox and radio toggles fire AXValueChanged, so they
                // also emit StateChanged for consumers that filter on state.
                RoleClass::Toggle => &[Always(EventKind::ValueChanged), State(StateFlag::Checked)],
                RoleClass::Text => &[
                    Always(EventKind::ValueChanged),
                    Always(EventKind::TextChanged),
                ],
                // A static text with no (non-empty) AXTitle is named by its
                // non-empty AXValue, else by its AXDescription (see
                // `accessible_name`). Either way a value change is also a
                // name change: the name is the new value, or it moves between
                // the value and the description as the value empties or
                // fills. The Linux (AT-SPI `accessible-name`) and Windows
                // (UIA NameProperty) backends emit NameChanged for the same
                // label update. A static text that carries an AXTitle keeps a
                // title-derived name, so there a value change really is only
                // a value change.
                //
                // AX has no notification for an AXDescription change, so a
                // static text named by its description raises no NameChanged
                // when the description alone changes (documented under the
                // macOS events in platform-details.mdx).
                RoleClass::StaticText => &[Always(EventKind::ValueChanged), NameUnlessTitled],
                // Sliders, spinners, progress bars, etc.: just ValueChanged.
                RoleClass::Window | RoleClass::Other => &[Always(EventKind::ValueChanged)],
            },
            Self::Title => &[Always(EventKind::NameChanged)],
            Self::Busy => &[State(StateFlag::Busy)],
            Self::WindowCreated => &[Always(EventKind::WindowOpened)],
            Self::Destroyed => match role {
                RoleClass::Window => &[Always(EventKind::WindowClosed)],
                _ => &[Always(EventKind::StructureChanged)],
            },
            Self::FocusedWindow => &[Always(EventKind::WindowActivated)],
            // Minimize/restore are a window *state* change, not an activation
            // change: a background window can be miniaturized and
            // deminiaturized without ever becoming the key window, so emitting
            // WindowDeactivated/WindowActivated here would report focus
            // transitions that never happened. AXFocusedWindowChanged above is
            // the only real activation signal. StateChanged{Minimized} is
            // still what makes the public StateFlag::Minimized observable on
            // macOS.
            Self::Miniaturized => &[Always(EventKind::StateChanged {
                flag: StateFlag::Minimized,
                value: true,
            })],
            Self::Deminiaturized => &[Always(EventKind::StateChanged {
                flag: StateFlag::Minimized,
                value: false,
            })],
            // The caret moved or the text selection changed: its own kind, as
            // on Linux and Windows, not the container-selection one below.
            Self::SelectedText => &[Always(EventKind::TextSelectionChanged)],
            Self::SelectedRows | Self::SelectedCells | Self::SelectedChildren => {
                &[Always(EventKind::SelectionChanged)]
            }
            Self::MenuOpened => &[Always(EventKind::MenuOpened)],
            Self::MenuClosed => &[Always(EventKind::MenuClosed)],
            Self::Announcement | Self::LiveRegion => &[Always(EventKind::Announcement)],
        }
    }

    /// Whether the target's role changes what this emits, so the callback
    /// must read it first.
    pub(crate) fn needs_role(self) -> bool {
        RoleClass::ALL
            .iter()
            .any(|role| self.emissions(*role) != self.emissions(RoleClass::Other))
    }

    /// Every kind this can emit, whatever the target's role.
    fn kinds(self) -> impl Iterator<Item = &'static str> {
        RoleClass::ALL
            .into_iter()
            .flat_map(move |role| self.emissions(role))
            .map(Emission::kind_name)
    }
}

pub(crate) struct NotificationPlan {
    requested: Option<Vec<String>>,
}

impl NotificationPlan {
    /// Core validates kinds first. As in the Windows event plan, an unknown
    /// future name conservatively registers/delivers every native kind so
    /// adding a core variant cannot silently under-register it. The direct
    /// provider hook also preserves the previous all-kind behavior for empty
    /// or unsupported-only requests (the public core rejects unsupported
    /// requests before calling the provider).
    pub(crate) fn for_kinds(kinds: Option<&[&str]>) -> Self {
        let emitted = |kind: &str| {
            Notification::ALL
                .iter()
                .any(|n| n.kinds().any(|k| k == kind))
        };
        let requested = kinds
            .filter(|kinds| {
                kinds.iter().any(|kind| emitted(kind))
                    && kinds
                        .iter()
                        .all(|kind| *kind == "window_deactivated" || emitted(kind))
            })
            .map(|kinds| kinds.iter().map(|kind| (*kind).to_owned()).collect());
        Self { requested }
    }

    pub(crate) fn wants(&self, kind: &str) -> bool {
        self.requested
            .as_ref()
            .is_none_or(|kinds| kinds.iter().any(|k| k == kind))
    }

    pub(crate) fn notifications(&self) -> Vec<&'static str> {
        Notification::ALL
            .iter()
            .filter(|n| n.kinds().any(|k| self.wants(k)))
            .map(|n| n.name())
            .collect()
    }

    /// The events to deliver for `notification` on a target of `role`. Empty
    /// means the callback has nothing to deliver and need not read further.
    pub(crate) fn emissions(
        &self,
        notification: Notification,
        role: RoleClass,
    ) -> Vec<&'static Emission> {
        notification
            .emissions(role)
            .iter()
            .filter(|e| self.wants(e.kind_name()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(kinds: &[&str]) -> NotificationPlan {
        NotificationPlan::for_kinds(Some(kinds))
    }

    #[test]
    fn all_notifications_keep_native_order_and_round_trip() {
        let all = NotificationPlan::for_kinds(None).notifications();
        assert_eq!(all.len(), 17);
        let mut sorted = all.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(all.len(), sorted.len());
        for n in Notification::ALL {
            assert_eq!(Notification::from_name(n.name()), Some(*n));
        }
        assert_eq!(Notification::from_name("unknown"), None);
        assert_eq!(plan(&["future_kind"]).notifications(), all);
        assert_eq!(plan(&[]).notifications(), all);
        assert_eq!(plan(&["window_deactivated"]).notifications(), all);
    }

    #[test]
    fn narrow_plans_cover_every_current_deliverable_kind() {
        for (kind, expected) in [
            ("focus_changed", vec!["AXFocusedUIElementChanged"]),
            ("value_changed", vec!["AXValueChanged"]),
            ("name_changed", vec!["AXValueChanged", "AXTitleChanged"]),
            (
                "state_changed",
                vec![
                    "AXValueChanged",
                    "AXElementBusyChanged",
                    "AXWindowMiniaturized",
                    "AXWindowDeminiaturized",
                ],
            ),
            ("structure_changed", vec!["AXUIElementDestroyed"]),
            ("window_opened", vec!["AXWindowCreated"]),
            ("window_closed", vec!["AXUIElementDestroyed"]),
            ("window_activated", vec!["AXFocusedWindowChanged"]),
            (
                "selection_changed",
                vec![
                    "AXSelectedRowsChanged",
                    "AXSelectedCellsChanged",
                    "AXSelectedChildrenChanged",
                ],
            ),
            ("menu_opened", vec!["AXMenuOpened"]),
            ("menu_closed", vec!["AXMenuClosed"]),
            ("text_changed", vec!["AXValueChanged"]),
            ("text_selection_changed", vec!["AXSelectedTextChanged"]),
            (
                "announcement",
                vec!["AXAnnouncementRequested", "AXLiveRegionChanged"],
            ),
        ] {
            assert_eq!(plan(&[kind]).notifications(), expected, "{kind}");
        }
        assert_eq!(
            plan(&["window_opened", "window_closed", "window_opened"]).notifications(),
            ["AXWindowCreated", "AXUIElementDestroyed"],
        );
        assert_eq!(
            plan(&["value_changed", "text_changed", "state_changed"]).notifications(),
            [
                "AXValueChanged",
                "AXElementBusyChanged",
                "AXWindowMiniaturized",
                "AXWindowDeminiaturized"
            ],
        );
    }

    #[test]
    fn only_the_two_role_dependent_notifications_need_an_extra_role_read() {
        assert_eq!(
            Notification::ALL
                .iter()
                .copied()
                .filter(|n| n.needs_role())
                .collect::<Vec<_>>(),
            [Notification::Value, Notification::Destroyed]
        );
    }

    fn delivers(plan: &NotificationPlan, notification: Notification, role: &str) -> bool {
        !plan.emissions(notification, RoleClass::of(role)).is_empty()
    }

    #[test]
    fn role_dependent_callbacks_skip_only_when_no_requested_kind_is_possible() {
        for role in ["AXCheckBox", "AXRadioButton"] {
            assert!(delivers(
                &plan(&["state_changed"]),
                Notification::Value,
                role
            ));
            assert!(!delivers(
                &plan(&["text_changed"]),
                Notification::Value,
                role
            ));
        }
        for role in ["AXTextField", "AXTextArea", "AXSearchField"] {
            assert!(delivers(
                &plan(&["text_changed"]),
                Notification::Value,
                role
            ));
            assert!(!delivers(
                &plan(&["state_changed"]),
                Notification::Value,
                role
            ));
        }
        assert!(delivers(
            &plan(&["name_changed"]),
            Notification::Value,
            "AXStaticText"
        ));
        assert!(!delivers(
            &plan(&["name_changed"]),
            Notification::Value,
            "AXSlider"
        ));
        assert!(delivers(&plan(&["value_changed"]), Notification::Value, ""));
        assert!(!delivers(
            &plan(&["window_closed"]),
            Notification::Destroyed,
            "AXButton"
        ));
        assert!(delivers(
            &plan(&["window_closed"]),
            Notification::Destroyed,
            "AXWindow"
        ));
        assert!(delivers(
            &plan(&["structure_changed"]),
            Notification::Destroyed,
            ""
        ));
        assert!(!delivers(
            &plan(&["structure_changed"]),
            Notification::Destroyed,
            "AXWindow"
        ));
        assert!(delivers(
            &NotificationPlan::for_kinds(None),
            Notification::Value,
            ""
        ));
    }

    #[test]
    fn a_filtered_plan_delivers_the_matching_part_of_an_unfiltered_one() {
        let all = NotificationPlan::for_kinds(None);
        for kind in xa11y_core::event_provider::event_kind_names() {
            // AX never sends it, and core refuses it before subscribing.
            if *kind == "window_deactivated" {
                continue;
            }
            let filtered = plan(&[kind]);
            for n in Notification::ALL {
                for role in RoleClass::ALL {
                    let expected: Vec<_> = all
                        .emissions(*n, role)
                        .into_iter()
                        .filter(|e| e.kind_name() == *kind)
                        .collect();
                    assert_eq!(
                        filtered.emissions(*n, role),
                        expected,
                        "{kind} {n:?} {role:?}"
                    );
                    assert!(
                        expected.is_empty() || filtered.notifications().contains(&n.name()),
                        "{kind} is not registered for {n:?}"
                    );
                }
            }
        }
    }
}
