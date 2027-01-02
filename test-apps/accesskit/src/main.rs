//! Cross-platform accessibility test application for xa11y integration tests.
//!
//! Uses AccessKit + winit to expose an accessibility tree with ~65 nodes covering
//! all xa11y Role variants. The tree is interactive: actions modify state, which
//! rebuilds the tree so integration tests can verify state changes.
//!
//! Run with: cargo run -p xa11y-test-app -- --headless

use accesskit::{
    Action, ActionData, ActionRequest, Live, Node, NodeId, Rect, Role, Toggled, TreeId, TreeInfo,
    TreeUpdate,
};
use accesskit_winit::{Adapter, Event as AccessKitEvent, WindowEvent as AccessKitWindowEvent};
#[cfg(target_os = "linux")]
use softbuffer::{Context, Surface};
#[cfg(target_os = "linux")]
use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};

const WINDOW_TITLE: &str = "xa11y Test App";
const DIALOG_TITLE: &str = "xa11y Test Dialog";

// ── Node IDs ──────────────────────────────────────────────────────────────────
const WINDOW: NodeId = NodeId(0);
const MENU_BAR: NodeId = NodeId(1);
const FILE_MENU_ITEM: NodeId = NodeId(2);
const FILE_MENU: NodeId = NodeId(3);
const OPEN_ITEM: NodeId = NodeId(4);
const SAVE_ITEM: NodeId = NodeId(5);
const FILE_SEPARATOR: NodeId = NodeId(6);
const QUIT_ITEM: NodeId = NodeId(7);
const EDIT_MENU_ITEM: NodeId = NodeId(8);
const EDIT_MENU: NodeId = NodeId(9);
const COPY_ITEM: NodeId = NodeId(10);
const PASTE_ITEM: NodeId = NodeId(11);
const TOOLBAR: NodeId = NodeId(12);
const NEW_BTN: NodeId = NodeId(13);
const OPEN_TOOL_BTN: NodeId = NodeId(14);
const TOOLBAR_SEP: NodeId = NodeId(15);
const TAB_GROUP: NodeId = NodeId(16);
const MAIN_TAB: NodeId = NodeId(17);
const LISTS_TAB: NodeId = NodeId(18);
const EXTRA_TAB: NodeId = NodeId(19);
const MAIN_PANEL: NodeId = NodeId(20);
const WELCOME_TEXT: NodeId = NodeId(21);
const NAME_ROW: NodeId = NodeId(22);
const NAME_LABEL: NodeId = NodeId(23);
const NAME_FIELD: NodeId = NodeId(24);
const BUTTON_ROW: NodeId = NodeId(25);
const SUBMIT_BTN: NodeId = NodeId(26);
const CANCEL_BTN: NodeId = NodeId(27);
const CHECKBOX: NodeId = NodeId(28);
const RADIO_GROUP: NodeId = NodeId(29);
const RADIO_LABEL: NodeId = NodeId(30);
const RADIO_A: NodeId = NodeId(31);
const RADIO_B: NodeId = NodeId(32);
const SLIDER: NodeId = NodeId(33);
const SPINNER: NodeId = NodeId(34);
const COMBO_BOX: NodeId = NodeId(35);
const PROGRESS_BAR: NodeId = NodeId(36);
const EXPANDER_GROUP: NodeId = NodeId(37);
const EXPANDER_BTN: NodeId = NodeId(38);
const EXPANDER_CONTENT: NodeId = NodeId(39);
const MAIN_SEPARATOR: NodeId = NodeId(40);
const IMAGE_NODE: NodeId = NodeId(41);
const STATUS_TEXT: NodeId = NodeId(42);
const LISTS_PANEL: NodeId = NodeId(43);
const FRUITS_LABEL: NodeId = NodeId(44);
const FRUIT_LIST: NodeId = NodeId(45);
const APPLE_ITEM: NodeId = NodeId(46);
const BANANA_ITEM: NodeId = NodeId(47);
const CHERRY_ITEM: NodeId = NodeId(48);
const TABLE_LABEL: NodeId = NodeId(49);
const USERS_TABLE: NodeId = NodeId(50);
const TABLE_ROW_1: NodeId = NodeId(51);
const CELL_ALICE: NodeId = NodeId(52);
const CELL_ALICE_EMAIL: NodeId = NodeId(53);
const CELL_ADMIN: NodeId = NodeId(54);
const TABLE_ROW_2: NodeId = NodeId(55);
const CELL_BOB: NodeId = NodeId(56);
const CELL_BOB_EMAIL: NodeId = NodeId(57);
const CELL_USER_ROLE: NodeId = NodeId(58);
const EXTRA_PANEL: NodeId = NodeId(59);
const VISIT_LINK: NodeId = NodeId(60);
const ROOT_TREE_ITEM: NodeId = NodeId(61);
const CHILD_TREE_ITEM: NodeId = NodeId(62);
const SETTINGS_DIALOG: NodeId = NodeId(63);
const SAMPLE_ALERT: NodeId = NodeId(64);
const SECTION_HEADING: NodeId = NodeId(65);
const SCROLL_BAR_NODE: NodeId = NodeId(66);
const SPLIT_GROUP_NODE: NodeId = NodeId(67);

// Dynamic list items — added/removed via "Add Item" / "Remove Item" buttons
const DYNAMIC_LIST_LABEL: NodeId = NodeId(68);
const DYNAMIC_LIST: NodeId = NodeId(69);
const ADD_ITEM_BTN: NodeId = NodeId(70);
const REMOVE_ITEM_BTN: NodeId = NodeId(71);

// Announcement widgets — live region + button that updates its value
const ANNOUNCE_BTN: NodeId = NodeId(72);
const ANNOUNCE_LIVE_REGION: NodeId = NodeId(73);

// Bidi-marks button — name carries Unicode bidi format controls so the
// xa11y bidi-strip pipeline can be exercised end-to-end. Kept on its own
// (instead of bidi-marking Submit) because some Linux AT-SPI configurations
// drop the name entirely when it contains non-printable controls; using a
// dedicated button means that platform quirk doesn't take other tests with
// it. See issue #188.
const BIDI_BUTTON: NodeId = NodeId(74);

// "Open Dialog" button — opens a second top-level winit window (see
// `Application::open_dialog`). Exercises the multi-window scenario the
// #304/#305 foreground/active-window changes exist for.
const OPEN_DIALOG_BTN: NodeId = NodeId(75);

// A read-only text input. AT-SPI writes to it must be refused from its
// READ_ONLY state rather than reported as success (issue #486).
const READONLY_FIELD: NodeId = NodeId(76);
// A node whose bounds are a zero-size rectangle. AT-SPI GetExtents reports
// 0x0 for it, which is "no bounds", not a clickable point (issue #489).
const ZERO_SIZE_NODE: NodeId = NodeId(77);

// A password entry (#522): AccessKit's `PasswordInput` reaches each platform
// as its native secure-text field (AXSecureTextField subrole, AT-SPI
// `password text`, UIA `IsPassword`), which is what the `password` state
// reads. It is empty, so AccessKit also publishes its placeholder. Late in
// document order so it is not the first `text_field` a test picks up, and
// shifts no `:nth(n)` index another test relies on.
const PASSWORD_FIELD: NodeId = NodeId(79);

// A password entry that holds text, unlike the one above: withholding the
// contents of an empty field would prove nothing.
const FILLED_PASSWORD_FIELD: NodeId = NodeId(94);
// Its text. AccessKit serves a field's text on Linux only from a text run.
const FILLED_PASSWORD_TEXT: NodeId = NodeId(95);

// A label whose text is far larger than any per-field cap a consumer applies
// (the MCP server's `MAX_FIELD_BYTES`). Late in document order so it shifts
// no `:nth(n)` index another test relies on.
const LONG_TEXT: NodeId = NodeId(78);

// A button that slides across the window when "Start slide" is pressed
// (issue #530): `Locator::wait_stable` has to wait for its bounds to stop
// changing. At rest it sits at its end position, so it is stable until
// pressed. Late in document order so it shifts no `:nth(n)` index.
const START_SLIDE_BTN: NodeId = NodeId(80);
const SLIDE_TARGET: NodeId = NodeId(81);

// Document semantics (#476): two landmarks, a heading with a level, a link
// with a URL, and a button that controls another element. Late in document
// order so they shift no `:nth(n)` index.
const DOC_MAIN: NodeId = NodeId(82);
const DOC_HEADING: NodeId = NodeId(83);
const DOC_NAV: NodeId = NodeId(84);
const DOC_LINK: NodeId = NodeId(85);
const DOC_CONTROLLER: NodeId = NodeId(86);
const DOC_CONTROLLED: NodeId = NodeId(87);
const FIRST_DUPLICATE: NodeId = NodeId(88);
const SECOND_DUPLICATE: NodeId = NodeId(89);
const REPLACEMENT_DUPLICATE: NodeId = NodeId(90);
const MUTATE_DUPLICATES: NodeId = NodeId(91);
const DUPLICATE_COUNTS: NodeId = NodeId(92);

// A switch whose only action is Click. On Linux AccessKit reports it as a
// toggle button, and its on state as `PRESSED` rather than `CHECKED` (#814).
const SWITCH: NodeId = NodeId(93);
/// The URL the fixture's "Docs Link" points at.
const DOC_LINK_URL: &str = "https://example.com/docs";
/// How long one slide takes. Long enough that a short `wait_stable` started
/// right after the press is guaranteed to see it moving.
const SLIDE_DURATION: Duration = Duration::from_millis(3000);
/// Tree updates while sliding. Well under the 100 ms `wait_*` poll interval,
/// so two polls never see the same mid-slide position.
const SLIDE_TICK: Duration = Duration::from_millis(30);
const SLIDE_FROM_X: f64 = 16.0;
const SLIDE_TO_X: f64 = 216.0;

/// The slide target's left edge `elapsed` into a slide.
fn slide_x(elapsed: Duration) -> f64 {
    let t = (elapsed.as_secs_f64() / SLIDE_DURATION.as_secs_f64()).min(1.0);
    SLIDE_FROM_X + (SLIDE_TO_X - SLIDE_FROM_X) * t
}

/// The long label's text: a fixed prefix to select it by, then ~4 KiB of
/// ASCII filler.
fn long_text() -> String {
    let mut text = String::from("Long text: ");
    while text.len() < 4096 {
        text.push_str("The quick brown fox jumps over the lazy dog. ");
    }
    text
}

// Dynamic items start at NodeId(100) to leave room for future static nodes
const DYNAMIC_ITEM_BASE: u64 = 100;

// ── Dialog window node IDs ──────────────────────────────────────────────────
// The dialog is a *separate* winit window with its own AccessKit `Adapter`,
// hence its own independent tree — these IDs share no namespace with the main
// window's nodes above.
const DIALOG_ROOT: NodeId = NodeId(0);
const CLOSE_DIALOG_BTN: NodeId = NodeId(1);

// ── Application State ─────────────────────────────────────────────────────────

struct AppState {
    checkbox_checked: bool,
    switch_on: bool,
    cancel_enabled: bool,
    text_value: String,
    slider_value: f64,
    spinner_value: f64,
    expander_expanded: bool,
    status_text: String,
    focused_id: NodeId,
    selected_radio: usize,
    selected_list_item: Option<usize>,
    dynamic_item_count: usize,
    /// Value of the live region updated by the Announce button.
    announcement_text: String,
    /// Counter so each press produces a distinct announcement payload
    /// (AccessKit only posts AXAnnouncementRequested when the value changes).
    announcement_counter: u32,
    /// ScrollIntoView requests received by the Cherry list item.
    cherry_scroll_requests: u32,
    /// When the current slide started; `None` once it has finished.
    slide_started: Option<Instant>,
    duplicate_stage: u8,
    duplicate_counts: [u32; 3],
}

impl AppState {
    fn new() -> Self {
        Self {
            checkbox_checked: false,
            switch_on: false,
            cancel_enabled: false,
            text_value: "John Doe".to_string(),
            slider_value: 50.0,
            spinner_value: 5.0,
            expander_expanded: false,
            status_text: "Status: Ready".to_string(),
            focused_id: SUBMIT_BTN,
            selected_radio: 0,
            selected_list_item: None,
            dynamic_item_count: 0,
            announcement_text: String::new(),
            announcement_counter: 0,
            cherry_scroll_requests: 0,
            slide_started: None,
            duplicate_stage: 0,
            duplicate_counts: [0; 3],
        }
    }
}

// ── Tree Builder ──────────────────────────────────────────────────────────────

fn build_tree(state: &AppState) -> TreeUpdate {
    let mut nodes = Vec::with_capacity(72 + state.dynamic_item_count);

    // Window (root)
    let mut window = Node::new(Role::Window);
    window.set_label(WINDOW_TITLE);
    let duplicates = match state.duplicate_stage {
        0 => [FIRST_DUPLICATE, SECOND_DUPLICATE],
        1 => [SECOND_DUPLICATE, FIRST_DUPLICATE],
        _ => [REPLACEMENT_DUPLICATE, FIRST_DUPLICATE],
    };
    window.set_children(vec![
        MENU_BAR,
        TOOLBAR,
        TAB_GROUP,
        MAIN_PANEL,
        LISTS_PANEL,
        EXTRA_PANEL,
        duplicates[0],
        duplicates[1],
        MUTATE_DUPLICATES,
        DUPLICATE_COUNTS,
    ]);
    window.set_bounds(Rect {
        x0: 0.0,
        y0: 0.0,
        x1: 400.0,
        y1: 700.0,
    });
    nodes.push((WINDOW, window));

    // ── Menu Bar ──
    build_menu_bar(&mut nodes);

    // ── Toolbar ──
    build_toolbar(&mut nodes);

    // ── Tab Group ──
    build_tab_group(&mut nodes);

    // ── Main Panel ──
    build_main_panel(state, &mut nodes);
    build_slide(state, &mut nodes);

    // ── Lists Panel ──
    build_lists_panel(state, &mut nodes);

    // ── Extra Panel ──
    build_extra_panel(state, &mut nodes);

    for id in duplicates {
        let mut button = Node::new(Role::Button);
        button.set_label("Duplicate Action");
        button.add_action(Action::Click);
        nodes.push((id, button));
    }
    let mut mutate = Node::new(Role::Button);
    mutate.set_label("Advance Duplicate Fixture");
    mutate.add_action(Action::Click);
    nodes.push((MUTATE_DUPLICATES, mutate));

    let [first, second, replacement] = state.duplicate_counts;
    let counts = format!(
        "Duplicate counts {}: {first}/{second}/{replacement}",
        state.duplicate_stage
    );
    let mut label = Node::new(Role::Label);
    label.set_label(counts.as_str());
    label.set_value(counts.as_str());
    nodes.push((DUPLICATE_COUNTS, label));

    TreeUpdate {
        nodes,
        tree: Some(TreeInfo::new(WINDOW)),
        tree_id: TreeId::ROOT,
        focus: state.focused_id,
    }
}

fn build_menu_bar(nodes: &mut Vec<(NodeId, Node)>) {
    let mut menu_bar = Node::new(Role::MenuBar);
    menu_bar.set_children(vec![FILE_MENU_ITEM, EDIT_MENU_ITEM]);
    nodes.push((MENU_BAR, menu_bar));

    // File menu item
    let mut file_mi = Node::new(Role::MenuItem);
    file_mi.set_label("File");
    file_mi.set_children(vec![FILE_MENU]);
    file_mi.add_action(Action::Click);
    file_mi.add_action(Action::ShowContextMenu);
    nodes.push((FILE_MENU_ITEM, file_mi));

    let mut file_menu = Node::new(Role::Menu);
    file_menu.set_children(vec![OPEN_ITEM, SAVE_ITEM, FILE_SEPARATOR, QUIT_ITEM]);
    nodes.push((FILE_MENU, file_menu));

    for (id, label) in [
        (OPEN_ITEM, "Open"),
        (SAVE_ITEM, "Save"),
        (QUIT_ITEM, "Quit"),
    ] {
        let mut item = Node::new(Role::MenuItem);
        item.set_label(label);
        item.add_action(Action::Click);
        nodes.push((id, item));
    }

    let sep = Node::new(Role::Splitter);
    nodes.push((FILE_SEPARATOR, sep));

    // Edit menu item
    let mut edit_mi = Node::new(Role::MenuItem);
    edit_mi.set_label("Edit");
    edit_mi.set_children(vec![EDIT_MENU]);
    edit_mi.add_action(Action::Click);
    edit_mi.add_action(Action::ShowContextMenu);
    nodes.push((EDIT_MENU_ITEM, edit_mi));

    let mut edit_menu = Node::new(Role::Menu);
    edit_menu.set_children(vec![COPY_ITEM, PASTE_ITEM]);
    nodes.push((EDIT_MENU, edit_menu));

    for (id, label) in [(COPY_ITEM, "Copy"), (PASTE_ITEM, "Paste")] {
        let mut item = Node::new(Role::MenuItem);
        item.set_label(label);
        item.add_action(Action::Click);
        nodes.push((id, item));
    }
}

fn build_toolbar(nodes: &mut Vec<(NodeId, Node)>) {
    let mut toolbar = Node::new(Role::Toolbar);
    toolbar.set_children(vec![NEW_BTN, OPEN_TOOL_BTN, TOOLBAR_SEP]);
    nodes.push((TOOLBAR, toolbar));

    let mut new_btn = Node::new(Role::Button);
    new_btn.set_label("New");
    new_btn.add_action(Action::Click);
    new_btn.add_action(Action::Focus);
    new_btn.set_bounds(Rect {
        x0: 10.0,
        y0: 30.0,
        x1: 60.0,
        y1: 55.0,
    });
    nodes.push((NEW_BTN, new_btn));

    let mut open_tool = Node::new(Role::Button);
    open_tool.set_label("OpenTool");
    open_tool.add_action(Action::Click);
    open_tool.add_action(Action::Focus);
    open_tool.set_bounds(Rect {
        x0: 70.0,
        y0: 30.0,
        x1: 140.0,
        y1: 55.0,
    });
    nodes.push((OPEN_TOOL_BTN, open_tool));

    let toolbar_sep = Node::new(Role::Splitter);
    nodes.push((TOOLBAR_SEP, toolbar_sep));
}

fn build_tab_group(nodes: &mut Vec<(NodeId, Node)>) {
    let mut tab_group = Node::new(Role::TabList);
    tab_group.set_children(vec![MAIN_TAB, LISTS_TAB, EXTRA_TAB]);
    nodes.push((TAB_GROUP, tab_group));

    for (id, label) in [
        (MAIN_TAB, "Main"),
        (LISTS_TAB, "Lists"),
        (EXTRA_TAB, "Extra"),
    ] {
        let mut tab = Node::new(Role::Tab);
        tab.set_label(label);
        tab.add_action(Action::Click);
        nodes.push((id, tab));
    }
}

fn build_main_panel(state: &AppState, nodes: &mut Vec<(NodeId, Node)>) {
    let mut main_panel = Node::new(Role::GenericContainer);
    main_panel.set_label("Main Panel");
    main_panel.set_children(vec![
        WELCOME_TEXT,
        NAME_ROW,
        BUTTON_ROW,
        // Right after the button row so that, in document order, these two
        // bounded buttons come before every bounds-less one (More Details,
        // Add, Remove, Announce): annotation numbering counts matches, and a
        // drawn button after an undrawn one leaves a gap in the legend.
        START_SLIDE_BTN,
        SLIDE_TARGET,
        CHECKBOX,
        SWITCH,
        RADIO_GROUP,
        SLIDER,
        SPINNER,
        COMBO_BOX,
        PROGRESS_BAR,
        EXPANDER_GROUP,
        MAIN_SEPARATOR,
        IMAGE_NODE,
        STATUS_TEXT,
    ]);
    nodes.push((MAIN_PANEL, main_panel));

    // Welcome text
    let mut welcome = Node::new(Role::Label);
    welcome.set_label("Welcome to xa11y");
    nodes.push((WELCOME_TEXT, welcome));

    // Name row
    let mut name_row = Node::new(Role::GenericContainer);
    name_row.set_label("Name Row");
    // The zero-size node sits right after a sibling with real bounds:
    // AccessKit drops a child whose box does not intersect a clipping
    // parent's unless an adjacent sibling's does, and an empty box never
    // intersects anything.
    name_row.set_children(vec![NAME_LABEL, NAME_FIELD, ZERO_SIZE_NODE]);
    nodes.push((NAME_ROW, name_row));

    let mut name_label = Node::new(Role::Label);
    name_label.set_label("Name:");
    nodes.push((NAME_LABEL, name_label));

    let mut name_field = Node::new(Role::TextInput);
    name_field.set_label("Name");
    name_field.set_value(state.text_value.clone());
    name_field.add_action(Action::SetValue);
    name_field.add_action(Action::Focus);
    name_field.set_bounds(Rect {
        x0: 80.0,
        y0: 80.0,
        x1: 300.0,
        y1: 105.0,
    });
    nodes.push((NAME_FIELD, name_field));

    // Button row
    let mut button_row = Node::new(Role::GenericContainer);
    button_row.set_label("Button Row");
    button_row.set_children(vec![SUBMIT_BTN, CANCEL_BTN, BIDI_BUTTON, OPEN_DIALOG_BTN]);
    nodes.push((BUTTON_ROW, button_row));

    let mut submit = Node::new(Role::Button);
    submit.set_label("Submit");
    submit.add_action(Action::Click);
    submit.add_action(Action::Focus);
    submit.set_bounds(Rect {
        x0: 16.0,
        y0: 120.0,
        x1: 96.0,
        y1: 150.0,
    });
    nodes.push((SUBMIT_BTN, submit));

    let mut cancel = Node::new(Role::Button);
    cancel.set_label("Cancel");
    cancel.add_action(Action::Click);
    cancel.add_action(Action::Focus);
    if !state.cancel_enabled {
        cancel.set_disabled();
    }
    cancel.set_bounds(Rect {
        x0: 110.0,
        y0: 120.0,
        x1: 190.0,
        y1: 150.0,
    });
    nodes.push((CANCEL_BTN, cancel));

    // Bidi-marks button — see BIDI_BUTTON comment near node-id constants.
    // Dedicated so the bidi pipeline can be tested without Submit/Cancel
    // becoming undiscoverable on Linux configs that drop bidi-marked names.
    let mut bidi = Node::new(Role::Button);
    bidi.set_label("\u{200E}Bid\u{2066}i\u{2069}\u{200E}");
    bidi.add_action(Action::Click);
    bidi.set_bounds(Rect {
        x0: 200.0,
        y0: 120.0,
        x1: 260.0,
        y1: 150.0,
    });
    nodes.push((BIDI_BUTTON, bidi));

    // Open Dialog button — its Click action opens a second top-level window.
    // The press is dispatched through the accessibility API (handled at the
    // `Application` level in `user_event`, which needs the event loop to spawn
    // a window), not via mouse input.
    let mut open_dialog = Node::new(Role::Button);
    open_dialog.set_label("Open Dialog");
    open_dialog.add_action(Action::Click);
    open_dialog.add_action(Action::Focus);
    open_dialog.set_bounds(Rect {
        x0: 200.0,
        y0: 160.0,
        x1: 300.0,
        y1: 190.0,
    });
    nodes.push((OPEN_DIALOG_BTN, open_dialog));

    // Checkbox
    let mut checkbox = Node::new(Role::CheckBox);
    checkbox.set_label("I agree to terms");
    checkbox.set_toggled(if state.checkbox_checked {
        Toggled::True
    } else {
        Toggled::False
    });
    checkbox.add_action(Action::Click);
    checkbox.add_action(Action::Focus);
    nodes.push((CHECKBOX, checkbox));

    // Switch
    let mut switch = Node::new(Role::Switch);
    switch.set_label("Enable feature");
    switch.set_toggled(if state.switch_on {
        Toggled::True
    } else {
        Toggled::False
    });
    switch.add_action(Action::Click);
    nodes.push((SWITCH, switch));

    // Radio group
    let mut radio_group = Node::new(Role::RadioGroup);
    radio_group.set_label("Radio Group");
    radio_group.set_children(vec![RADIO_LABEL, RADIO_A, RADIO_B]);
    nodes.push((RADIO_GROUP, radio_group));

    let mut radio_label_node = Node::new(Role::Label);
    radio_label_node.set_label("Choose option:");
    nodes.push((RADIO_LABEL, radio_label_node));

    let mut radio_a = Node::new(Role::RadioButton);
    radio_a.set_label("Option A");
    radio_a.set_toggled(if state.selected_radio == 0 {
        Toggled::True
    } else {
        Toggled::False
    });
    radio_a.add_action(Action::Click);
    radio_a.add_action(Action::Focus);
    nodes.push((RADIO_A, radio_a));

    let mut radio_b = Node::new(Role::RadioButton);
    radio_b.set_label("Option B");
    radio_b.set_toggled(if state.selected_radio == 1 {
        Toggled::True
    } else {
        Toggled::False
    });
    radio_b.add_action(Action::Click);
    radio_b.add_action(Action::Focus);
    nodes.push((RADIO_B, radio_b));

    // Slider
    let mut slider = Node::new(Role::Slider);
    slider.set_label("Volume");
    slider.set_numeric_value(state.slider_value);
    slider.set_min_numeric_value(0.0);
    slider.set_max_numeric_value(100.0);
    slider.add_action(Action::SetValue);
    slider.add_action(Action::Increment);
    slider.add_action(Action::Decrement);
    slider.add_action(Action::Focus);
    slider.set_bounds(Rect {
        x0: 80.0,
        y0: 200.0,
        x1: 300.0,
        y1: 220.0,
    });
    nodes.push((SLIDER, slider));

    // Spinner (SpinButton)
    let mut spinner = Node::new(Role::SpinButton);
    spinner.set_label("Quantity");
    spinner.set_value(format!("{}", state.spinner_value as i64));
    spinner.set_numeric_value(state.spinner_value);
    spinner.set_min_numeric_value(0.0);
    spinner.set_max_numeric_value(100.0);
    spinner.add_action(Action::SetValue);
    spinner.add_action(Action::Increment);
    spinner.add_action(Action::Decrement);
    spinner.add_action(Action::Focus);
    nodes.push((SPINNER, spinner));

    // ComboBox
    let mut combo = Node::new(Role::ComboBox);
    combo.set_label("Color");
    combo.set_value("Red");
    combo.add_action(Action::ShowContextMenu);
    combo.add_action(Action::Focus);
    nodes.push((COMBO_BOX, combo));

    // Progress bar
    let mut progress = Node::new(Role::ProgressIndicator);
    progress.set_label("75%");
    progress.set_numeric_value(0.75);
    progress.set_min_numeric_value(0.0);
    progress.set_max_numeric_value(1.0);
    nodes.push((PROGRESS_BAR, progress));

    // Expander group — expandable via Expand/Collapse actions.
    // Content node is always a child (accesskit requires all nodes reachable from root)
    // but hidden when collapsed.
    let mut expander = Node::new(Role::GenericContainer);
    expander.set_label("Expander");
    expander.set_children(vec![EXPANDER_BTN, EXPANDER_CONTENT]);
    if state.expander_expanded {
        expander.set_expanded(true);
    } else {
        expander.set_expanded(false);
    }
    expander.add_action(Action::Expand);
    expander.add_action(Action::Collapse);
    nodes.push((EXPANDER_GROUP, expander));

    let mut expand_btn = Node::new(Role::Button);
    expand_btn.set_label("More Details");
    expand_btn.add_action(Action::Click);
    expand_btn.add_action(Action::Focus);
    nodes.push((EXPANDER_BTN, expand_btn));

    // Content is always in the tree (for accessibility), but hidden when collapsed
    let mut expand_content = Node::new(Role::Label);
    expand_content.set_label("Hidden details content");
    if !state.expander_expanded {
        expand_content.set_hidden();
    }
    nodes.push((EXPANDER_CONTENT, expand_content));

    // Separator
    let main_sep = Node::new(Role::Splitter);
    nodes.push((MAIN_SEPARATOR, main_sep));

    // Image
    let mut image = Node::new(Role::Image);
    image.set_label("Info Icon");
    image.set_description("An informational icon");
    image.set_bounds(Rect {
        x0: 16.0,
        y0: 400.0,
        x1: 64.0,
        y1: 448.0,
    });
    nodes.push((IMAGE_NODE, image));

    // Status text. For Role::Label, accesskit_atspi_common's NodeWrapper
    // reads the AT-SPI accessible-name from value(), not label()
    // (`label_comes_from_value() == (role == Role::Label)`). Setting both
    // keeps macOS/Windows (which read label) working while letting the
    // AT-SPI bridge observe a label mutation as a PropertyChange(Name).
    let mut status = Node::new(Role::Label);
    status.set_label(&*state.status_text);
    status.set_value(&*state.status_text);
    nodes.push((STATUS_TEXT, status));
}

fn build_lists_panel(state: &AppState, nodes: &mut Vec<(NodeId, Node)>) {
    let mut lists_panel = Node::new(Role::GenericContainer);
    lists_panel.set_label("Lists Panel");
    lists_panel.set_children(vec![
        FRUITS_LABEL,
        FRUIT_LIST,
        TABLE_LABEL,
        USERS_TABLE,
        DYNAMIC_LIST_LABEL,
        ADD_ITEM_BTN,
        REMOVE_ITEM_BTN,
        DYNAMIC_LIST,
    ]);
    nodes.push((LISTS_PANEL, lists_panel));

    let mut fruits_label = Node::new(Role::Label);
    fruits_label.set_label("Fruits:");
    nodes.push((FRUITS_LABEL, fruits_label));

    let mut fruit_list = Node::new(Role::List);
    fruit_list.set_label("Fruit List");
    fruit_list.set_children(vec![APPLE_ITEM, BANANA_ITEM, CHERRY_ITEM]);
    // The set size lives on the container in AccessKit (it is per item in
    // ARIA); the AT-SPI adapter reports it as each item's `setsize`, and the
    // 0-based `position_in_set` below as the 1-based `posinset`.
    // `xa11y/tests/integ/rich.rs` reads both back as `collection`.
    fruit_list.set_size_of_set(3);
    nodes.push((FRUIT_LIST, fruit_list));

    let items = [
        (APPLE_ITEM, "Apple"),
        (BANANA_ITEM, "Banana"),
        (CHERRY_ITEM, "Cherry"),
    ];
    for (idx, &(id, label)) in items.iter().enumerate() {
        let mut item = Node::new(Role::ListItem);
        item.set_label(label);
        item.set_position_in_set(idx);
        item.add_action(Action::Click);
        item.add_action(Action::Focus);
        if id == CHERRY_ITEM {
            // The scroll-into-view fixture: the only node that advertises
            // ScrollIntoView, so the others are the "not supported" case. The
            // tree is not really scrolled, so the request count is what a
            // test reads back to prove the platform action reached the app.
            item.add_action(Action::ScrollIntoView);
            item.set_description(format!("Scroll requests: {}", state.cherry_scroll_requests));
            // AccessKit's AT-SPI bridge exposes the Component interface (and
            // with it Component.ScrollTo) only on nodes that have bounds, so
            // the fixture needs a rect for Linux to have a scroll action at
            // all. Placed below the image, clear of every other bounded node.
            item.set_bounds(Rect {
                x0: 16.0,
                y0: 460.0,
                x1: 196.0,
                y1: 480.0,
            });
        }
        if state.selected_list_item == Some(idx) {
            item.set_selected(true);
        }
        nodes.push((id, item));
    }

    let mut table_label = Node::new(Role::Label);
    table_label.set_label("Users Table:");
    nodes.push((TABLE_LABEL, table_label));

    let mut users_table = Node::new(Role::Table);
    users_table.set_label("Users");
    users_table.set_children(vec![TABLE_ROW_1, TABLE_ROW_2]);
    nodes.push((USERS_TABLE, users_table));

    // Row 1
    let mut row1 = Node::new(Role::Row);
    row1.set_children(vec![CELL_ALICE, CELL_ALICE_EMAIL, CELL_ADMIN]);
    nodes.push((TABLE_ROW_1, row1));

    for (id, label) in [
        (CELL_ALICE, "Alice"),
        (CELL_ALICE_EMAIL, "alice@test.com"),
        (CELL_ADMIN, "Admin"),
    ] {
        let mut cell = Node::new(Role::Cell);
        cell.set_label(label);
        nodes.push((id, cell));
    }

    // Row 2
    let mut row2 = Node::new(Role::Row);
    row2.set_children(vec![CELL_BOB, CELL_BOB_EMAIL, CELL_USER_ROLE]);
    nodes.push((TABLE_ROW_2, row2));

    for (id, label) in [
        (CELL_BOB, "Bob"),
        (CELL_BOB_EMAIL, "bob@test.com"),
        (CELL_USER_ROLE, "User"),
    ] {
        let mut cell = Node::new(Role::Cell);
        cell.set_label(label);
        nodes.push((id, cell));
    }

    // ── Dynamic list (items added/removed at runtime) ──
    let mut dynamic_label = Node::new(Role::Label);
    dynamic_label.set_label("Dynamic Items:");
    nodes.push((DYNAMIC_LIST_LABEL, dynamic_label));

    let mut add_btn = Node::new(Role::Button);
    add_btn.set_label("Add Item");
    add_btn.add_action(Action::Click);
    add_btn.add_action(Action::Focus);
    nodes.push((ADD_ITEM_BTN, add_btn));

    let mut remove_btn = Node::new(Role::Button);
    remove_btn.set_label("Remove Item");
    remove_btn.add_action(Action::Click);
    remove_btn.add_action(Action::Focus);
    nodes.push((REMOVE_ITEM_BTN, remove_btn));

    let dynamic_children: Vec<NodeId> = (0..state.dynamic_item_count)
        .map(|i| NodeId(DYNAMIC_ITEM_BASE + i as u64))
        .collect();

    let mut dynamic_list = Node::new(Role::List);
    dynamic_list.set_label("Dynamic List");
    dynamic_list.set_children(dynamic_children.clone());
    nodes.push((DYNAMIC_LIST, dynamic_list));

    for (i, id) in dynamic_children.into_iter().enumerate() {
        let mut item = Node::new(Role::ListItem);
        let label: Box<str> = format!("Item {}", i + 1).into();
        item.set_label(label);
        nodes.push((id, item));
    }
}

/// "Start slide" restarts a slide of "Slide target" that ends where the
/// target already rests; `about_to_wait` drives the frames.
fn build_slide(state: &AppState, nodes: &mut Vec<(NodeId, Node)>) {
    let mut start_slide = Node::new(Role::Button);
    start_slide.set_label("Start slide");
    start_slide.add_action(Action::Click);
    start_slide.set_bounds(Rect {
        x0: 16.0,
        y0: 540.0,
        x1: 116.0,
        y1: 565.0,
    });
    nodes.push((START_SLIDE_BTN, start_slide));

    let x = state
        .slide_started
        .map_or(SLIDE_TO_X, |t| slide_x(t.elapsed()));
    let mut slide_target = Node::new(Role::Button);
    slide_target.set_label("Slide target");
    slide_target.add_action(Action::Click);
    slide_target.set_bounds(Rect {
        x0: x,
        y0: 500.0,
        x1: x + 80.0,
        y1: 530.0,
    });
    nodes.push((SLIDE_TARGET, slide_target));
}

fn build_extra_panel(state: &AppState, nodes: &mut Vec<(NodeId, Node)>) {
    let mut extra_panel = Node::new(Role::GenericContainer);
    extra_panel.set_label("Extra Panel");
    extra_panel.set_children(vec![
        VISIT_LINK,
        ROOT_TREE_ITEM,
        SETTINGS_DIALOG,
        SAMPLE_ALERT,
        SECTION_HEADING,
        SCROLL_BAR_NODE,
        SPLIT_GROUP_NODE,
        ANNOUNCE_BTN,
        ANNOUNCE_LIVE_REGION,
        READONLY_FIELD,
        PASSWORD_FIELD,
        FILLED_PASSWORD_FIELD,
        LONG_TEXT,
        DOC_MAIN,
        DOC_NAV,
        DOC_CONTROLLER,
        DOC_CONTROLLED,
    ]);
    nodes.push((EXTRA_PANEL, extra_panel));

    let mut doc_main = Node::new(Role::Main);
    doc_main.set_label("Document Main");
    doc_main.set_children(vec![DOC_HEADING]);
    nodes.push((DOC_MAIN, doc_main));

    let mut doc_heading = Node::new(Role::Heading);
    doc_heading.set_label("Document Heading");
    doc_heading.set_level(2);
    nodes.push((DOC_HEADING, doc_heading));

    let mut doc_nav = Node::new(Role::Navigation);
    doc_nav.set_label("Document Nav");
    doc_nav.set_children(vec![DOC_LINK]);
    nodes.push((DOC_NAV, doc_nav));

    let mut doc_link = Node::new(Role::Link);
    doc_link.set_label("Docs Link");
    doc_link.set_url(DOC_LINK_URL);
    nodes.push((DOC_LINK, doc_link));

    let mut controller = Node::new(Role::Button);
    controller.set_label("Toggle Details");
    controller.set_controls(vec![DOC_CONTROLLED]);
    nodes.push((DOC_CONTROLLER, controller));

    // Label and value both: AT-SPI reads a Label's name from its value.
    let mut controlled = Node::new(Role::Label);
    controlled.set_label("Details Text");
    controlled.set_value("Details Text");
    nodes.push((DOC_CONTROLLED, controlled));

    let mut password = Node::new(Role::PasswordInput);
    password.set_label("Password");
    password.set_placeholder("Enter password");
    password.add_action(Action::Focus);
    nodes.push((PASSWORD_FIELD, password));

    let mut filled = Node::new(Role::PasswordInput);
    filled.set_label("Filled password");
    filled.set_value("hunter2");
    filled.add_action(Action::Focus);
    filled.set_children(vec![FILLED_PASSWORD_TEXT]);
    nodes.push((FILLED_PASSWORD_FIELD, filled));
    let mut run = Node::new(Role::TextRun);
    run.set_value("hunter2");
    run.set_character_lengths(vec![1; "hunter2".len()]);
    nodes.push((FILLED_PASSWORD_TEXT, run));

    // Label and value both, as for the status text: AT-SPI reads a Label's
    // name from its value, the other platforms from its label.
    let mut long = Node::new(Role::Label);
    let text = long_text();
    long.set_label(text.as_str());
    long.set_value(text);
    nodes.push((LONG_TEXT, long));

    // Announce button + live region. Pressing the button updates the live
    // region's value, which on macOS translates to
    // AXAnnouncementRequestedNotification (posted on the window by AccessKit).
    let mut announce_btn = Node::new(Role::Button);
    announce_btn.set_label("Announce");
    announce_btn.add_action(Action::Click);
    announce_btn.add_action(Action::Focus);
    nodes.push((ANNOUNCE_BTN, announce_btn));

    // AccessKit's macOS bridge emits AXAnnouncementRequested when a live
    // region's *value* changes. The role must support values — Label does.
    let mut live = Node::new(Role::Label);
    live.set_label("Announcements");
    live.set_value(state.announcement_text.as_str());
    live.set_live(Live::Polite);
    nodes.push((ANNOUNCE_LIVE_REGION, live));

    let mut readonly_field = Node::new(Role::TextInput);
    readonly_field.set_label("Read-only Field");
    readonly_field.set_value("locked");
    readonly_field.set_read_only();
    nodes.push((READONLY_FIELD, readonly_field));
    let mut zero_size = Node::new(Role::Label);
    // Label + value: AT-SPI reads a Label's name from its value.
    zero_size.set_label("Zero-size Marker");
    zero_size.set_value("Zero-size Marker");
    zero_size.set_bounds(Rect {
        x0: 20.0,
        y0: 20.0,
        x1: 20.0,
        y1: 20.0,
    });
    nodes.push((ZERO_SIZE_NODE, zero_size));

    let mut link = Node::new(Role::Link);
    link.set_label("Visit Example");
    link.add_action(Action::Click);
    nodes.push((VISIT_LINK, link));

    let mut root_tree = Node::new(Role::TreeItem);
    root_tree.set_label("Root Item");
    root_tree.set_level(0);
    root_tree.set_children(vec![CHILD_TREE_ITEM]);
    root_tree.set_expanded(true);
    root_tree.add_action(Action::Expand);
    root_tree.add_action(Action::Collapse);
    nodes.push((ROOT_TREE_ITEM, root_tree));

    let mut child_tree = Node::new(Role::TreeItem);
    child_tree.set_label("Child Item");
    child_tree.set_level(1);
    nodes.push((CHILD_TREE_ITEM, child_tree));

    let mut dialog = Node::new(Role::Dialog);
    dialog.set_label("Settings Dialog");
    nodes.push((SETTINGS_DIALOG, dialog));

    let mut alert = Node::new(Role::Alert);
    alert.set_label("Sample Alert");
    nodes.push((SAMPLE_ALERT, alert));

    let mut heading = Node::new(Role::Heading);
    heading.set_label("Section Title");
    nodes.push((SECTION_HEADING, heading));

    let mut scrollbar = Node::new(Role::ScrollBar);
    scrollbar.set_numeric_value(0.0);
    scrollbar.set_min_numeric_value(0.0);
    scrollbar.set_max_numeric_value(100.0);
    nodes.push((SCROLL_BAR_NODE, scrollbar));

    // SplitGroup — no direct accesskit role; use Pane which maps to AT-SPI "panel"
    // The test for this role may need adjustment based on AT-SPI mapping
    let mut split_group = Node::new(Role::Pane);
    split_group.set_label("SplitGroup");
    nodes.push((SPLIT_GROUP_NODE, split_group));
}

// ── Dialog Tree Builder ─────────────────────────────────────────────────────

/// Build the second (dialog) window's accessibility tree: a `Window` root
/// titled `xa11y Test Dialog` with a single `Close Dialog` button. Stateless —
/// the dialog has no mutable widgets, so it takes no `AppState`.
fn build_dialog_tree() -> TreeUpdate {
    let mut root = Node::new(Role::Window);
    root.set_label(DIALOG_TITLE);
    root.set_children(vec![CLOSE_DIALOG_BTN]);
    root.set_bounds(Rect {
        x0: 0.0,
        y0: 0.0,
        x1: 300.0,
        y1: 150.0,
    });

    let mut close = Node::new(Role::Button);
    close.set_label("Close Dialog");
    close.add_action(Action::Click);
    close.add_action(Action::Focus);
    close.set_bounds(Rect {
        x0: 20.0,
        y0: 60.0,
        x1: 120.0,
        y1: 90.0,
    });

    TreeUpdate {
        nodes: vec![(DIALOG_ROOT, root), (CLOSE_DIALOG_BTN, close)],
        tree: Some(TreeInfo::new(DIALOG_ROOT)),
        tree_id: TreeId::ROOT,
        focus: CLOSE_DIALOG_BTN,
    }
}

// ── Action Handler ────────────────────────────────────────────────────────────

fn handle_action(request: &ActionRequest, state: &mut AppState) -> bool {
    let target = request.target_node;
    let action = request.action;

    match (target, action) {
        (MUTATE_DUPLICATES, Action::Click) => {
            state.duplicate_stage = (state.duplicate_stage + 1).min(2);
            true
        }
        (FIRST_DUPLICATE | SECOND_DUPLICATE | REPLACEMENT_DUPLICATE, Action::Click) => {
            let index = match target {
                FIRST_DUPLICATE => 0,
                SECOND_DUPLICATE => 1,
                _ => 2,
            };
            state.duplicate_counts[index] += 1;
            true
        }
        // Restart the slide from its start position; `about_to_wait` drives
        // the frames.
        (id, Action::Click) if id == START_SLIDE_BTN => {
            state.slide_started = Some(Instant::now());
            true
        }

        // Submit button
        (id, Action::Click) if id == SUBMIT_BTN => {
            if state.checkbox_checked {
                state.status_text = "Status: Submitted".to_string();
            } else {
                state.status_text = "Status: Please agree to terms".to_string();
            }
            true
        }

        // Checkbox toggle
        (id, Action::Click) if id == CHECKBOX => {
            state.checkbox_checked = !state.checkbox_checked;
            state.cancel_enabled = state.checkbox_checked;
            true
        }

        // Switch toggle
        (id, Action::Click) if id == SWITCH => {
            state.switch_on = !state.switch_on;
            true
        }

        // Radio buttons
        (id, Action::Click) if id == RADIO_A => {
            state.selected_radio = 0;
            true
        }
        (id, Action::Click) if id == RADIO_B => {
            state.selected_radio = 1;
            true
        }

        // Focus
        (_, Action::Focus) => {
            state.focused_id = target;
            true
        }

        // SetValue on text field
        (id, Action::SetValue) if id == NAME_FIELD => {
            if let Some(ActionData::Value(ref text)) = request.data {
                state.text_value = text.to_string();
                true
            } else {
                false
            }
        }

        // SetValue on slider
        (id, Action::SetValue) if id == SLIDER => {
            if let Some(ActionData::NumericValue(v)) = request.data {
                state.slider_value = v.clamp(0.0, 100.0);
                true
            } else {
                false
            }
        }

        // Increment/Decrement slider
        (id, Action::Increment) if id == SLIDER => {
            state.slider_value = (state.slider_value + 1.0).min(100.0);
            true
        }
        (id, Action::Decrement) if id == SLIDER => {
            state.slider_value = (state.slider_value - 1.0).max(0.0);
            true
        }

        // SetValue on spinner
        (id, Action::SetValue) if id == SPINNER => {
            if let Some(ActionData::NumericValue(v)) = request.data {
                state.spinner_value = v.clamp(0.0, 100.0);
                true
            } else {
                false
            }
        }

        // Increment/Decrement spinner
        (id, Action::Increment) if id == SPINNER => {
            state.spinner_value = (state.spinner_value + 1.0).min(100.0);
            true
        }
        (id, Action::Decrement) if id == SPINNER => {
            state.spinner_value = (state.spinner_value - 1.0).max(0.0);
            true
        }

        // Expand/Collapse
        (id, Action::Expand) if id == EXPANDER_GROUP => {
            state.expander_expanded = true;
            true
        }
        (id, Action::Collapse) if id == EXPANDER_GROUP => {
            state.expander_expanded = false;
            true
        }

        // List item selection
        (id, Action::Click) if id == APPLE_ITEM => {
            state.selected_list_item = Some(0);
            true
        }
        (id, Action::Click) if id == BANANA_ITEM => {
            state.selected_list_item = Some(1);
            true
        }
        (id, Action::Click) if id == CHERRY_ITEM => {
            state.selected_list_item = Some(2);
            true
        }

        // Add Item button — adds a dynamic list item (triggers StructureChanged)
        (id, Action::Click) if id == ADD_ITEM_BTN => {
            state.dynamic_item_count += 1;
            true
        }

        // Remove Item button — removes a dynamic list item (triggers StructureChanged)
        (id, Action::Click) if id == REMOVE_ITEM_BTN => {
            if state.dynamic_item_count > 0 {
                state.dynamic_item_count -= 1;
            }
            true
        }

        // Announce button — update live region value so AccessKit posts
        // AXAnnouncementRequested via the Cocoa bridge.
        (id, Action::Click) if id == ANNOUNCE_BTN => {
            state.announcement_counter += 1;
            state.announcement_text = format!("Announcement #{}", state.announcement_counter);
            true
        }

        // ScrollIntoView on the fixture list item — counted so a test can
        // observe that the request arrived (see `build_lists_panel`).
        (id, Action::ScrollIntoView) if id == CHERRY_ITEM => {
            state.cherry_scroll_requests += 1;
            true
        }

        // ScrollIntoView elsewhere / ShowMenu — accepted no-ops
        (_, Action::ScrollIntoView) | (_, Action::ShowContextMenu) => false,

        _ => false,
    }
}

// ── Winit Application ─────────────────────────────────────────────────────────

struct WindowState {
    window: Rc<Window>,
    adapter: Adapter,
    state: AppState,
    #[cfg(target_os = "linux")]
    surface: Surface<Rc<Window>, Rc<Window>>,
}

/// The dialog window (opened by "Open Dialog"). Unlike the main window it has
/// no mutable widgets, so it carries no `AppState` — its tree is stateless
/// (`build_dialog_tree`).
struct DialogState {
    window: Rc<Window>,
    adapter: Adapter,
    #[cfg(target_os = "linux")]
    surface: Surface<Rc<Window>, Rc<Window>>,
}

#[cfg(target_os = "linux")]
fn create_surface(window: Rc<Window>) -> Surface<Rc<Window>, Rc<Window>> {
    let context = Context::new(window.clone()).expect("Failed to create rendering context");
    Surface::new(&context, window).expect("Failed to create rendering surface")
}

#[cfg(target_os = "linux")]
fn draw_surface(surface: &mut Surface<Rc<Window>, Rc<Window>>, window: &Window) {
    let size = window.inner_size();
    let width = NonZeroU32::new(size.width.max(1)).unwrap();
    let height = NonZeroU32::new(size.height.max(1)).unwrap();
    surface
        .resize(width, height)
        .expect("Failed to resize rendering surface");
    let mut buffer = surface
        .buffer_mut()
        .expect("Failed to acquire frame buffer");
    buffer.fill(0x00f4_f4f4);
    buffer.present().expect("Failed to present frame buffer");
}

struct Application {
    proxy: EventLoopProxy<AccessKitEvent>,
    main: Option<WindowState>,
    /// The second top-level window, present only while the dialog is open.
    dialog: Option<DialogState>,
}

impl Application {
    /// Open the dialog as a second top-level window with its own AccessKit
    /// adapter. Idempotent: pressing "Open Dialog" again while it is already
    /// open is a no-op.
    fn open_dialog(&mut self, event_loop: &ActiveEventLoop) {
        if self.dialog.is_some() {
            return;
        }
        let window_attributes = Window::default_attributes()
            .with_title(DIALOG_TITLE)
            .with_visible(false);
        let window = Rc::new(
            event_loop
                .create_window(window_attributes)
                .expect("Failed to create dialog window"),
        );
        let adapter = Adapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());
        #[cfg(target_os = "linux")]
        let surface = create_surface(window.clone());
        window.set_visible(true);
        #[cfg(target_os = "linux")]
        window.request_redraw();
        self.dialog = Some(DialogState {
            window,
            adapter,
            #[cfg(target_os = "linux")]
            surface,
        });
        // The dialog takes host focus; the main window yields it. This is what
        // moves the AT-SPI ACTIVE state (AXMain / foreground HWND on the other
        // platforms) from the main window onto the dialog.
        self.sync_focus();
    }

    /// Close the dialog by dropping its `Window` + `Adapter`, which destroys
    /// the winit window and tears down its AccessKit adapter (removing the
    /// window from the accessibility tree). Focus returns to the main window.
    fn close_dialog(&mut self) {
        self.dialog = None;
        self.sync_focus();
    }

    /// Synthesise host focus so exactly one top-level window is active: the
    /// dialog when open, otherwise the main window.
    ///
    /// Under headless Xvfb (the integration-test harness) there is no window
    /// manager, so winit never dispatches `WindowEvent::Focused` on its own.
    /// AccessKit's AT-SPI bridge gates the window `ACTIVE` state and
    /// focus-change notifications on the host being OS-focused, so we drive
    /// `Focused` manually on each adapter. Re-asserted on every AccessKit
    /// user-event boundary so winit's `Focused(false)` on window creation
    /// can't clobber the flag.
    fn sync_focus(&mut self) {
        let dialog_open = self.dialog.is_some();
        if let Some(main) = &mut self.main {
            main.adapter
                .process_event(&main.window, &WindowEvent::Focused(!dialog_open));
        }
        if let Some(dialog) = &mut self.dialog {
            dialog
                .adapter
                .process_event(&dialog.window, &WindowEvent::Focused(true));
        }
    }
}

impl ApplicationHandler<AccessKitEvent> for Application {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let window_attributes = Window::default_attributes()
            .with_title(WINDOW_TITLE)
            .with_visible(false);

        let window = Rc::new(
            event_loop
                .create_window(window_attributes)
                .expect("Failed to create window"),
        );

        let mut adapter = Adapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());
        #[cfg(target_os = "linux")]
        let surface = create_surface(window.clone());

        window.set_visible(true);
        #[cfg(target_os = "linux")]
        window.request_redraw();

        // Synthesise host focus on startup — see `sync_focus` for why this is
        // needed under headless Xvfb.
        adapter.process_event(&window, &WindowEvent::Focused(true));

        self.main = Some(WindowState {
            window,
            adapter,
            state: AppState::new(),
            #[cfg(target_os = "linux")]
            surface,
        });
    }

    fn window_event(&mut self, _: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        // The app drives window focus itself via `sync_focus` (there is no
        // window manager under headless Xvfb). The raw `Focused` events winit
        // *does* deliver are unreliable: when the dialog window maps, the X
        // server bounces focus to the root and emits a spurious
        // `Focused(false)` on the dialog, which — if forwarded to the adapter —
        // clears the active window with no later event to restore it. So
        // swallow raw `Focused` events and re-assert the intended state
        // instead. Every other event is forwarded to its window's adapter.
        if let WindowEvent::Focused(_) = event {
            self.sync_focus();
            return;
        }
        // Route the raw winit event to whichever window owns it.
        if self
            .main
            .as_ref()
            .is_some_and(|m| m.window.id() == window_id)
        {
            let main = self.main.as_mut().unwrap();
            main.adapter.process_event(&main.window, &event);
            #[cfg(target_os = "linux")]
            if let WindowEvent::RedrawRequested = event {
                draw_surface(&mut main.surface, &main.window);
            }
            if let WindowEvent::CloseRequested = event {
                // Closing the main window quits the app.
                self.main = None;
            }
        } else if self
            .dialog
            .as_ref()
            .is_some_and(|d| d.window.id() == window_id)
        {
            let dialog = self.dialog.as_mut().unwrap();
            dialog.adapter.process_event(&dialog.window, &event);
            #[cfg(target_os = "linux")]
            if let WindowEvent::RedrawRequested = event {
                draw_surface(&mut dialog.surface, &dialog.window);
            }
            if let WindowEvent::CloseRequested = event {
                self.close_dialog();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, user_event: AccessKitEvent) {
        let window_id = user_event.window_id;

        if self
            .main
            .as_ref()
            .is_some_and(|m| m.window.id() == window_id)
        {
            match user_event.window_event {
                AccessKitWindowEvent::InitialTreeRequested => {
                    self.sync_focus();
                    let main = self.main.as_mut().unwrap();
                    main.adapter.update_if_active(|| build_tree(&main.state));
                }
                AccessKitWindowEvent::ActionRequested(request) => {
                    // "Open Dialog" is handled at the Application level because
                    // spawning a window needs the event loop; other actions
                    // mutate the main window's AppState.
                    if request.target_node == OPEN_DIALOG_BTN && request.action == Action::Click {
                        self.open_dialog(event_loop);
                        return;
                    }
                    let main = self.main.as_mut().unwrap();
                    if handle_action(&request, &mut main.state) {
                        main.adapter.update_if_active(|| build_tree(&main.state));
                    }
                    self.sync_focus();
                }
                AccessKitWindowEvent::AccessibilityDeactivated => {}
            }
        } else if self
            .dialog
            .as_ref()
            .is_some_and(|d| d.window.id() == window_id)
        {
            match user_event.window_event {
                AccessKitWindowEvent::InitialTreeRequested => {
                    self.sync_focus();
                    let dialog = self.dialog.as_mut().unwrap();
                    dialog.adapter.update_if_active(build_dialog_tree);
                }
                AccessKitWindowEvent::ActionRequested(request) => {
                    if request.target_node == CLOSE_DIALOG_BTN && request.action == Action::Click {
                        self.close_dialog();
                        return;
                    }
                    // Focus (or any other) action on a dialog widget: keep the
                    // dialog the active window.
                    self.sync_focus();
                }
                AccessKitWindowEvent::AccessibilityDeactivated => {}
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(main) = self.main.as_mut() else {
            event_loop.exit();
            return;
        };
        // Advance a running slide: push one frame, then sleep until the next
        // tick. The last frame lands exactly on the end position and stops
        // the ticking, so an idle app goes back to waiting for events.
        match main.state.slide_started {
            Some(started) => {
                if started.elapsed() >= SLIDE_DURATION {
                    main.state.slide_started = None;
                    event_loop.set_control_flow(ControlFlow::Wait);
                } else {
                    event_loop
                        .set_control_flow(ControlFlow::WaitUntil(Instant::now() + SLIDE_TICK));
                }
                main.adapter.update_if_active(|| build_tree(&main.state));
            }
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let mut app = Application {
        proxy,
        main: None,
        dialog: None,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
