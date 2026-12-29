//! Native AX registrations needed by each requested normalised event kind.
//!
//! Keep the table tied to the exhaustive notification dispatch in `ax.rs`.
//! Registering more than needed is wasteful; registering less loses events.
//! The many-to-many cases (value changes and destruction) are intentionally
//! conservative until the callback knows the target's role.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notification {
    Focus,
    Value,
    Title,
    Busy,
    WindowCreated,
    Destroyed,
    FocusedWindow,
    Miniaturized,
    Deminiaturized,
    SelectedText,
    SelectedRows,
    SelectedCells,
    SelectedChildren,
    MenuOpened,
    MenuClosed,
    Announcement,
    LiveRegion,
}

impl Notification {
    pub(crate) const ALL: [Self; 17] = [
        Self::Focus,
        Self::Value,
        Self::Title,
        Self::Busy,
        Self::WindowCreated,
        Self::Destroyed,
        Self::FocusedWindow,
        Self::Miniaturized,
        Self::Deminiaturized,
        Self::SelectedText,
        Self::SelectedRows,
        Self::SelectedCells,
        Self::SelectedChildren,
        Self::MenuOpened,
        Self::MenuClosed,
        Self::Announcement,
        Self::LiveRegion,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Focus => "AXFocusedUIElementChanged",
            Self::Value => "AXValueChanged",
            Self::Title => "AXTitleChanged",
            Self::Busy => "AXElementBusyChanged",
            Self::WindowCreated => "AXWindowCreated",
            Self::Destroyed => "AXUIElementDestroyed",
            Self::FocusedWindow => "AXFocusedWindowChanged",
            Self::Miniaturized => "AXWindowMiniaturized",
            Self::Deminiaturized => "AXWindowDeminiaturized",
            Self::SelectedText => "AXSelectedTextChanged",
            Self::SelectedRows => "AXSelectedRowsChanged",
            Self::SelectedCells => "AXSelectedCellsChanged",
            Self::SelectedChildren => "AXSelectedChildrenChanged",
            Self::MenuOpened => "AXMenuOpened",
            Self::MenuClosed => "AXMenuClosed",
            Self::Announcement => "AXAnnouncementRequested",
            Self::LiveRegion => "AXLiveRegionChanged",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|n| n.name() == name)
    }

    fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Focus => &["focus_changed"],
            Self::Value => &[
                "value_changed",
                "state_changed",
                "text_changed",
                "name_changed",
            ],
            Self::Title => &["name_changed"],
            Self::Busy | Self::Miniaturized | Self::Deminiaturized => &["state_changed"],
            Self::WindowCreated => &["window_opened"],
            Self::Destroyed => &["window_closed", "structure_changed"],
            Self::FocusedWindow => &["window_activated"],
            Self::SelectedText => &["text_selection_changed"],
            Self::SelectedRows | Self::SelectedCells | Self::SelectedChildren => {
                &["selection_changed"]
            }
            Self::MenuOpened => &["menu_opened"],
            Self::MenuClosed => &["menu_closed"],
            Self::Announcement | Self::LiveRegion => &["announcement"],
        }
    }

    pub(crate) fn needs_role(self) -> bool {
        matches!(self, Self::Value | Self::Destroyed)
    }

    /// The subset possible for a raw role, before reading its snapshot. A
    /// static text's NameChanged still needs the full snapshot to check
    /// whether its accessible name is title-derived. An unknown role on a
    /// destroyed element continues to mean StructureChanged, as before.
    fn possible_kinds(self, role: &str) -> &'static [&'static str] {
        match self {
            Self::Value => match role {
                "AXCheckBox" | "AXRadioButton" => &["value_changed", "state_changed"],
                "AXTextField" | "AXTextArea" | "AXSearchField" => {
                    &["value_changed", "text_changed"]
                }
                "AXStaticText" => &["value_changed", "name_changed"],
                _ => &["value_changed"],
            },
            Self::Destroyed if role == "AXWindow" => &["window_closed"],
            Self::Destroyed => &["structure_changed"],
            _ => self.kinds(),
        }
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
        let requested = kinds
            .filter(|kinds| {
                !kinds.is_empty()
                    && kinds.iter().all(|kind| {
                        *kind == "window_deactivated"
                            || Notification::ALL.iter().any(|n| n.kinds().contains(kind))
                    })
                    && Notification::ALL
                        .iter()
                        .any(|n| n.kinds().iter().any(|k| kinds.contains(k)))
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
            .into_iter()
            .filter(|n| n.kinds().iter().any(|k| self.wants(k)))
            .map(Notification::name)
            .collect()
    }

    pub(crate) fn needs_snapshot(&self, notification: Notification, role: &str) -> bool {
        notification
            .possible_kinds(role)
            .iter()
            .any(|k| self.wants(k))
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
            assert_eq!(Notification::from_name(n.name()), Some(n));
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
                .into_iter()
                .filter(|n| n.needs_role())
                .collect::<Vec<_>>(),
            [Notification::Value, Notification::Destroyed]
        );
    }

    #[test]
    fn role_dependent_callbacks_skip_only_when_no_requested_kind_is_possible() {
        for role in ["AXCheckBox", "AXRadioButton"] {
            assert!(plan(&["state_changed"]).needs_snapshot(Notification::Value, role));
            assert!(!plan(&["text_changed"]).needs_snapshot(Notification::Value, role));
        }
        for role in ["AXTextField", "AXTextArea", "AXSearchField"] {
            assert!(plan(&["text_changed"]).needs_snapshot(Notification::Value, role));
            assert!(!plan(&["state_changed"]).needs_snapshot(Notification::Value, role));
        }
        assert!(plan(&["name_changed"]).needs_snapshot(Notification::Value, "AXStaticText"));
        assert!(!plan(&["name_changed"]).needs_snapshot(Notification::Value, "AXSlider"));
        assert!(plan(&["value_changed"]).needs_snapshot(Notification::Value, ""));
        assert!(!plan(&["window_closed"]).needs_snapshot(Notification::Destroyed, "AXButton"));
        assert!(plan(&["window_closed"]).needs_snapshot(Notification::Destroyed, "AXWindow"));
        assert!(plan(&["structure_changed"]).needs_snapshot(Notification::Destroyed, ""));
        assert!(!plan(&["structure_changed"]).needs_snapshot(Notification::Destroyed, "AXWindow"));
        assert!(NotificationPlan::for_kinds(None).needs_snapshot(Notification::Value, ""));
    }
}
