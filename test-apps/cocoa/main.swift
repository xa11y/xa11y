/// xa11y Cocoa/AppKit test app.
///
/// A single-file AppKit application exposing the standard widget set for
/// xa11y integration tests. Compiled with:
///
///     swiftc -o xa11y-cocoa-test-app -framework Cocoa main.swift
///
/// Run with:
///
///     ./xa11y-cocoa-test-app [--headless] [--pid-file PATH] [--swiftui-scene]
///
/// `--swiftui-scene` shows one SwiftUI `WindowGroup` window instead of the
/// AppKit widget window.

import Cocoa
import Foundation
import SwiftUI

// ── App entry point ───────────────────────────────────────────────────────────

let args = CommandLine.arguments
let headless = args.contains("--headless")
let pidFileIndex = args.firstIndex(of: "--pid-file").map { $0 + 1 }
let pidFile = pidFileIndex.flatMap { $0 < args.count ? args[$0] : nil }

if let path = pidFile {
    try! String(ProcessInfo.processInfo.processIdentifier).write(
        toFile: path, atomically: true, encoding: .utf8
    )
}

// ── Window layout ─────────────────────────────────────────────────────────────

class AppDelegate: NSObject, NSApplicationDelegate {
    var window: NSWindow!
    var spaceCompanion: NSWindow?
    var statusItem: NSStatusItem!
    var statusMenu: NSMenu!
    var contextMenu: NSMenu!

    func applicationDidFinishLaunching(_: Notification) {
        // A 40-point strip that never scrolls (the drag-and-drop fixture,
        // which a pointer must reach) above 800 points of scrolling content.
        // The strip sits at the top of the window: on a short display AppKit
        // lets the window's bottom edge extend under the Dock, and a strip
        // there received no mouse-down at all (issue #515).
        let dragStripHeight: CGFloat = 40
        let contentRect = NSRect(x: 0, y: 0, width: 700, height: 800 + dragStripHeight)
        window = NSWindow(
            contentRect: contentRect,
            styleMask: [.titled, .closable, .resizable, .miniaturizable],
            backing: .buffered,
            defer: false
        )
        window.title = "xa11y-cocoa-test-app"
        window.setFrameAutosaveName("TestWindow2")

        // An unbundled executable is not a regular app until it says so, and
        // only a regular app can hold the frontmost slot — which synthesized
        // input (CGEventPost) and OS-focus tests need. `--headless` keeps the
        // window out of the Dock and the front slot for manual runs that
        // must not steal focus; the test harness launches it regular.
        NSApp.setActivationPolicy(headless ? .accessory : .regular)

        // A genuine NSStatusItem fixture for shell-surface integration tests.
        // The test locates and pointer-clicks this actual menu-bar element.
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        statusItem.button?.title = "xa11y status fixture"
        statusMenu = NSMenu(title: "xa11y status menu")
        let statusAction = NSMenuItem(
            title: "xa11y Status Action",
            action: #selector(AppDelegate.onStatusAction),
            keyEquivalent: ""
        )
        statusAction.target = self
        statusMenu.addItem(statusAction)
        statusItem.menu = statusMenu

        let container = NSView(frame: contentRect)
        let scroll = NSScrollView(frame: NSRect(
            x: 0, y: 0, width: contentRect.width, height: 800
        ))
        scroll.hasVerticalScroller = true
        scroll.autoresizingMask = [.width, .height]
        container.addSubview(scroll)

        // ── Drag and drop (fixed strip above the scroll view) ─────────────
        // Added after the scroll view so the scroll area stays the window's
        // first accessibility child, which the context-menu test relies on.
        // A real NSDraggingSession source and a drop target that counts
        // string drops in its value. Outside the scroll view so a pointer
        // drag reaches both whatever the scroll position.
        let stripY = contentRect.height - dragStripHeight + 6
        let dragSource = DragSourceView(frame: NSRect(x: 16, y: stripY, width: 120, height: 28))
        dragSource.autoresizingMask = [.minYMargin]
        container.addSubview(dragSource)
        let dropTarget = DropTargetView(frame: NSRect(x: 300, y: stripY, width: 160, height: 28))
        dropTarget.autoresizingMask = [.minYMargin]
        container.addSubview(dropTarget)
        let keyEvents = KeyEventView(frame: NSRect(x: 480, y: stripY, width: 180, height: 28))
        keyEvents.autoresizingMask = [.minYMargin]
        container.addSubview(keyEvents)
        let wheelEvents = WheelEventView(frame: NSRect(x: 146, y: stripY, width: 144, height: 28))
        wheelEvents.autoresizingMask = [.minYMargin]
        container.addSubview(wheelEvents)

        let docView = NSView(frame: NSRect(x: 0, y: 0, width: 680, height: 1480))
        scroll.documentView = docView
        window.contentView = container

        // ── Rich (tables, collections and text by range) ──────────────────
        // In the otherwise empty strip above the first section (y 1320-1480),
        // so nothing below moves. tests/suites/python/test_cocoa_rich.py
        // reads both widgets: attributed text with non-BMP characters for
        // the text-range and formatting-run paths, and an outline for
        // collection depth, selected_items and the table APIs on an
        // AXOutline (two headed columns, so cell_at and the column headers
        // have something to tell apart). Named selectors keep the suites
        // that find `text_area[name="Notes"]` unaffected.
        let richBox = NSBox(frame: NSRect(x: 12, y: 1325, width: 656, height: 150))
        richBox.title = "Rich"
        docView.addSubview(richBox)

        let richScroll = NSScrollView(frame: NSRect(x: 8, y: 8, width: 360, height: 112))
        let richView = NSTextView(frame: richScroll.bounds)
        richView.isEditable = false
        richView.isSelectable = true
        richView.isRichText = true
        richView.setAccessibilityLabel("Rich Text")
        richView.textStorage?.setAttributedString(AppDelegate.richAttributedText())
        richScroll.documentView = richView
        richBox.addSubview(richScroll)

        let treeScroll = NSScrollView(frame: NSRect(x: 376, y: 8, width: 256, height: 112))
        produceTree = NSOutlineView(frame: treeScroll.bounds)
        produceTree.setAccessibilityLabel("Produce Tree")
        // A fixed 16pt row with no vertical spacing, so the header and all
        // five expanded rows fit the 112pt scroll view: a view-based outline
        // realizes only the rows on screen, and the tests read every row.
        produceTree.rowSizeStyle = .custom
        produceTree.rowHeight = 16
        produceTree.intercellSpacing = NSSize(width: 3, height: 0)
        let treeColumn = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("produce"))
        treeColumn.title = "Produce"
        treeColumn.width = 150
        produceTree.addTableColumn(treeColumn)
        produceTree.outlineTableColumn = treeColumn
        let kindColumn = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("kind"))
        kindColumn.title = "Kind"
        kindColumn.width = 70
        produceTree.addTableColumn(kindColumn)
        produceTree.dataSource = self
        produceTree.delegate = self
        treeScroll.documentView = produceTree
        richBox.addSubview(treeScroll)
        produceTree.reloadData()
        produceTree.expandItem(nil, expandChildren: true)
        // "Carrot" (row 1) starts selected, for selected_items.
        produceTree.selectRowIndexes(IndexSet(integer: 1), byExtendingSelection: false)

        var y: CGFloat = 1320
        func addSection(_ title: String) -> NSView {
            let box = NSBox(frame: NSRect(x: 12, y: y - 180, width: 656, height: 180))
            box.title = title
            box.setAccessibilityLabel(title)
            docView.addSubview(box)
            y -= 190
            return box
        }

        // ── Buttons ──────────────────────────────────────────────────────
        let btnBox = NSBox(frame: NSRect(x: 12, y: y - 100, width: 656, height: 100))
        btnBox.title = "Buttons"
        docView.addSubview(btnBox)
        y -= 110

        let okButton = NSButton(frame: NSRect(x: 16, y: 20, width: 120, height: 32))
        okButton.bezelStyle = .rounded
        okButton.title = "OK"
        okButton.setAccessibilityLabel("OK")
        okButton.setAccessibilityHelp("Confirm the dialog")
        okButton.action = #selector(AppDelegate.onOKPressed)
        okButton.target = self
        btnBox.addSubview(okButton)

        cancelButton = NSButton(frame: NSRect(x: 148, y: 20, width: 120, height: 32))
        cancelButton.bezelStyle = .rounded
        cancelButton.title = "Cancel"
        cancelButton.setAccessibilityLabel("Cancel")
        cancelButton.isEnabled = false
        btnBox.addSubview(cancelButton)

        // ── Checkboxes ───────────────────────────────────────────────────
        let chkBox = NSBox(frame: NSRect(x: 12, y: y - 100, width: 656, height: 100))
        chkBox.title = "Checkboxes"
        docView.addSubview(chkBox)
        y -= 110

        let agreeCheck = NSButton(frame: NSRect(x: 16, y: 50, width: 200, height: 24))
        agreeCheck.setButtonType(.switch)
        agreeCheck.title = "Agree to terms"
        agreeCheck.setAccessibilityLabel("Agree to terms")
        agreeCheck.state = .off
        chkBox.addSubview(agreeCheck)

        let subscribeCheck = NSButton(frame: NSRect(x: 16, y: 20, width: 200, height: 24))
        subscribeCheck.setButtonType(.switch)
        subscribeCheck.title = "Subscribe"
        subscribeCheck.setAccessibilityLabel("Subscribe")
        subscribeCheck.state = .on
        chkBox.addSubview(subscribeCheck)

        // ── Radio buttons ────────────────────────────────────────────────
        let radioBox = NSBox(frame: NSRect(x: 12, y: y - 110, width: 656, height: 110))
        radioBox.title = "Options"
        docView.addSubview(radioBox)
        y -= 120

        radioA = NSButton(frame: NSRect(x: 16, y: 70, width: 150, height: 24))
        radioA.setButtonType(.radio)
        radioA.title = "Option A"
        radioA.setAccessibilityLabel("Option A")
        radioA.state = .on
        radioBox.addSubview(radioA)

        let radioB = NSButton(frame: NSRect(x: 16, y: 44, width: 150, height: 24))
        radioB.setButtonType(.radio)
        radioB.title = "Option B"
        radioB.setAccessibilityLabel("Option B")
        radioB.state = .off
        radioBox.addSubview(radioB)

        let radioC = NSButton(frame: NSRect(x: 16, y: 18, width: 150, height: 24))
        radioC.setButtonType(.radio)
        radioC.title = "Option C"
        radioC.setAccessibilityLabel("Option C")
        radioC.state = .off
        radioBox.addSubview(radioC)

        // ── ComboBox ──────────────────────────────────────────────────────
        let comboBox2 = NSBox(frame: NSRect(x: 12, y: y - 90, width: 656, height: 90))
        comboBox2.title = "ComboBox"
        docView.addSubview(comboBox2)
        y -= 100

        let combo = NSComboBox(frame: NSRect(x: 16, y: 30, width: 200, height: 26))
        combo.setAccessibilityLabel("Fruit")
        combo.addItems(withObjectValues: ["Apple", "Banana", "Cherry", "Date", "Elderberry"])
        combo.selectItem(at: 0)
        comboBox2.addSubview(combo)

        // ── Range controls ────────────────────────────────────────────────
        let rangeBox = NSBox(frame: NSRect(x: 12, y: y - 150, width: 656, height: 150))
        rangeBox.title = "Range Controls"
        docView.addSubview(rangeBox)
        y -= 160

        slider = NSSlider(frame: NSRect(x: 16, y: 105, width: 300, height: 24))
        slider.minValue = 0
        slider.maxValue = 100
        slider.doubleValue = 50
        slider.setAccessibilityLabel("Volume")
        rangeBox.addSubview(slider)

        let spinCell = NSStepperCell()
        spinCell.minValue = 0
        spinCell.maxValue = 999
        spinCell.doubleValue = 42
        let spin = NSStepper(frame: NSRect(x: 16, y: 70, width: 80, height: 26))
        spin.minValue = 0
        spin.maxValue = 999
        spin.doubleValue = 42
        spin.increment = 1
        spin.setAccessibilityLabel("Quantity")
        rangeBox.addSubview(spin)

        let spinLabel = NSTextField(frame: NSRect(x: 100, y: 70, width: 80, height: 26))
        spinLabel.stringValue = "42"
        spinLabel.isEditable = false
        spinLabel.isBordered = false
        spinLabel.backgroundColor = .clear
        rangeBox.addSubview(spinLabel)

        let progress = NSProgressIndicator(frame: NSRect(x: 16, y: 30, width: 300, height: 20))
        progress.style = .bar
        progress.isIndeterminate = false
        progress.minValue = 0
        progress.maxValue = 100
        progress.doubleValue = 75
        progress.setAccessibilityLabel("Progress")
        rangeBox.addSubview(progress)

        // Right-click target with a real context menu: an open context menu
        // is an app-level AXMenu child, not an AXWindows entry, which is the
        // shape the listing-vs-search test checks. Placed low in this box so
        // it sits in the strip of the document (y 680–800) that the scroll
        // view shows whichever end it starts scrolled to.
        let contextTarget = NSTextField(labelWithString: "Context Target")
        contextTarget.frame = NSRect(x: 340, y: 30, width: 200, height: 24)
        contextTarget.setAccessibilityLabel("Context Target")
        contextMenu = NSMenu(title: "xa11y context menu")
        let contextAction = NSMenuItem(
            title: "xa11y Context Action",
            action: #selector(AppDelegate.onContextAction),
            keyEquivalent: ""
        )
        contextAction.target = self
        contextMenu.addItem(contextAction)
        contextTarget.menu = contextMenu
        rangeBox.addSubview(contextTarget)

        // ── Text field ────────────────────────────────────────────────────
        let inputBox = NSBox(frame: NSRect(x: 12, y: y - 90, width: 656, height: 90))
        inputBox.title = "Input"
        docView.addSubview(inputBox)
        y -= 100

        let textField = NSTextField(frame: NSRect(x: 16, y: 30, width: 300, height: 26))
        textField.stringValue = "hello world"
        textField.placeholderString = "Type here..."
        textField.setAccessibilityLabel("Search")
        inputBox.addSubview(textField)

        // ── Text area ─────────────────────────────────────────────────────
        let textBox = NSBox(frame: NSRect(x: 12, y: y - 120, width: 656, height: 120))
        textBox.title = "Text"
        docView.addSubview(textBox)
        y -= 130

        let heading = NSTextField(frame: NSRect(x: 16, y: 78, width: 300, height: 24))
        heading.stringValue = "Heading Text"
        heading.isEditable = false
        heading.isBordered = false
        heading.backgroundColor = .clear
        heading.setAccessibilityLabel("Heading Text")
        textBox.addSubview(heading)

        // The shape of an event in Calendar's month grid: a static text with
        // no AXValue, its title in AXDescription and its calendar in AXHelp.
        let event = NSView(frame: NSRect(x: 430, y: 78, width: 200, height: 24))
        event.setAccessibilityElement(true)
        event.setAccessibilityRole(.staticText)
        event.setAccessibilityLabel("Team Lunch. 13 November 2026")
        event.setAccessibilityHelp("This event belongs to calendar “Work”.")
        textBox.addSubview(event)

        let scrolledText = NSScrollView(frame: NSRect(x: 16, y: 10, width: 400, height: 60))
        let textView = NSTextView(frame: scrolledText.bounds)
        textView.string = "Line 1\nLine 2\nLine 3"
        textView.setAccessibilityLabel("Notes")
        scrolledText.documentView = textView
        textBox.addSubview(scrolledText)

        // ── List ──────────────────────────────────────────────────────────
        let listBox = NSBox(frame: NSRect(x: 12, y: y - 150, width: 656, height: 150))
        listBox.title = "List"
        docView.addSubview(listBox)
        y -= 160

        let tableScroll = NSScrollView(frame: NSRect(x: 16, y: 10, width: 400, height: 120))
        // Deliberately cell-based (legacy NSCell, no delegate): this list
        // covers the AX path where text hangs directly off AXRows with no
        // AXCell layer. The view-based "Users Table" below covers the modern
        // AXCell shape — keep both.
        listTable = NSTableView(frame: tableScroll.bounds)
        listTable.setAccessibilityLabel("Items")
        let col = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("item"))
        col.title = "Item"
        listTable.addTableColumn(col)
        listTable.dataSource = self
        tableScroll.documentView = listTable
        listBox.addSubview(tableScroll)

        // ── Table (multi-column NSTableView → AXTable/AXRow/AXCell) ──────
        // Distinct from the single-column "Items" list above: two columns
        // with headers, and view-based (delegate returns NSTableCellView) —
        // only view-based tables expose an AXCell layer under each AXRow;
        // legacy cell-based (NSCell) tables put text straight under the row,
        // which breaks the cross-platform table/table_row/table_cell shape.
        let usersBox = NSBox(frame: NSRect(x: 12, y: y - 150, width: 656, height: 150))
        usersBox.title = "Table"
        docView.addSubview(usersBox)
        y -= 160

        let usersScroll = NSScrollView(frame: NSRect(x: 16, y: 10, width: 400, height: 120))
        usersTable = NSTableView(frame: usersScroll.bounds)
        usersTable.setAccessibilityLabel("Users Table")
        let nameCol = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("name"))
        nameCol.title = "Name"
        usersTable.addTableColumn(nameCol)
        let roleCol = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("role"))
        roleCol.title = "Role"
        usersTable.addTableColumn(roleCol)
        usersTable.dataSource = self
        usersTable.delegate = self
        usersScroll.documentView = usersTable
        usersBox.addSubview(usersScroll)

        // ── Grid (NSGridView → AXGrid → table role) ──────────────────────
        let gridBox = NSBox(frame: NSRect(x: 12, y: y - 120, width: 656, height: 120))
        gridBox.title = "Grid"
        docView.addSubview(gridBox)
        y -= 130

        let nameLabel = NSTextField(frame: .zero)
        nameLabel.stringValue = "Name"
        nameLabel.isEditable = false
        nameLabel.isBordered = false
        nameLabel.backgroundColor = .clear

        let valueLabel = NSTextField(frame: .zero)
        valueLabel.stringValue = "Value"
        valueLabel.isEditable = false
        valueLabel.isBordered = false
        valueLabel.backgroundColor = .clear

        let gridView = NSGridView(views: [[nameLabel, valueLabel]])
        gridView.setAccessibilityLabel("Settings Grid")
        gridView.frame = NSRect(x: 16, y: 20, width: 300, height: 60)
        gridBox.addSubview(gridView)

        // ── Dynamic (events) ───────────────────────────────────────────
        // Widgets that mutate on action so event tests can exercise
        // NameChanged (Submit → status label) and StructureChanged
        // (Add/Remove Item → list rows).
        let dynBox = NSBox(frame: NSRect(x: 12, y: y - 120, width: 656, height: 120))
        dynBox.title = "Dynamic"
        docView.addSubview(dynBox)
        y -= 130

        statusLabel = NSTextField(frame: NSRect(x: 16, y: 78, width: 300, height: 24))
        statusLabel.stringValue = "Status: Ready"
        statusLabel.isEditable = false
        statusLabel.isBordered = false
        statusLabel.backgroundColor = .clear
        statusLabel.setAccessibilityLabel("Status: Ready")
        dynBox.addSubview(statusLabel)

        let submitButton = NSButton(frame: NSRect(x: 16, y: 44, width: 120, height: 24))
        submitButton.bezelStyle = .rounded
        submitButton.title = "Submit"
        submitButton.setAccessibilityLabel("Submit")
        submitButton.target = self
        submitButton.action = #selector(AppDelegate.onSubmitPressed)
        dynBox.addSubview(submitButton)

        let addItemButton = NSButton(frame: NSRect(x: 148, y: 44, width: 120, height: 24))
        addItemButton.bezelStyle = .rounded
        addItemButton.title = "Add Item"
        addItemButton.setAccessibilityLabel("Add Item")
        addItemButton.target = self
        addItemButton.action = #selector(AppDelegate.onAddItemPressed)
        dynBox.addSubview(addItemButton)

        let removeItemButton = NSButton(frame: NSRect(x: 280, y: 44, width: 120, height: 24))
        removeItemButton.bezelStyle = .rounded
        removeItemButton.title = "Remove Item"
        removeItemButton.setAccessibilityLabel("Remove Item")
        removeItemButton.target = self
        removeItemButton.action = #selector(AppDelegate.onRemoveItemPressed)
        dynBox.addSubview(removeItemButton)

        // Fullscreen toggle: the one window state only macOS can report
        // (AXFullScreen — UIA and AT-SPI have no fullscreen state, and the
        // Accessibility API has no fullscreen notification, so fullscreen is
        // a state-only capability on macOS). Pressing it drives the
        // fullscreen state entry test, ordered last in the suite.
        let fullscreenButton = NSButton(frame: NSRect(x: 16, y: 10, width: 160, height: 24))
        fullscreenButton.bezelStyle = .rounded
        fullscreenButton.title = "Toggle Fullscreen"
        fullscreenButton.setAccessibilityLabel("Toggle Fullscreen")
        fullscreenButton.target = self
        fullscreenButton.action = #selector(AppDelegate.onToggleFullscreenPressed)
        dynBox.addSubview(fullscreenButton)

        // A checkbox that exists only between two presses, so a test can hold
        // an element the app has since destroyed (#817).
        let toggleExtra = NSButton(frame: NSRect(x: 190, y: 10, width: 180, height: 24))
        toggleExtra.bezelStyle = .rounded
        toggleExtra.title = "Toggle Extra Option"
        toggleExtra.setAccessibilityLabel("Toggle Extra Option")
        toggleExtra.target = self
        toggleExtra.action = #selector(AppDelegate.onToggleExtraPressed(_:))
        dynBox.addSubview(toggleExtra)

        // An element whose only action is AXOpen (the Finder-sidebar shape):
        // `press` must be advertised on it and dispatch to AXOpen.
        let openTarget = OpenOnlyHost(frame: NSRect(x: 420, y: 44, width: 200, height: 24))
        dynBox.addSubview(openTarget)

        window.center()
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    func applicationShouldTerminateAfterLastWindowClosed(_: NSApplication) -> Bool { true }

    @objc func onOKPressed() {
        cancelButton.isEnabled = true
    }

    @objc func onStatusAction() {
        // The integration test presses this real NSMenuItem to close the menu.
    }

    @objc func onContextAction() {
        // The context-menu test presses this item to close the menu.
    }

    @objc func onSubmitPressed() {
        // Alternate so every press produces a distinct AXTitleChanged event.
        let current = statusLabel.stringValue
        let next = current == "Status: Submitted" ? "Status: Ready" : "Status: Submitted"
        statusLabel.stringValue = next
        // Update the accessibility label too so NameChanged fires.
        statusLabel.setAccessibilityLabel(next)
    }

    @objc func onAddItemPressed() {
        rowCount += 1
        listTable.reloadData()
    }

    @objc func onRemoveItemPressed() {
        if rowCount > 0 {
            rowCount -= 1
            listTable.reloadData()
        }
    }

    @objc func onToggleExtraPressed(_ sender: NSButton) {
        if let extra = extraOption {
            // The superview holds the only other reference: this destroys it.
            extra.removeFromSuperview()
            extraOption = nil
            return
        }
        let extra = NSButton(checkboxWithTitle: "Extra Option", target: nil, action: nil)
        extra.frame = NSRect(x: 420, y: 10, width: 160, height: 24)
        extra.setAccessibilityLabel("Extra Option")
        sender.superview?.addSubview(extra)
        extraOption = extra
    }

    @objc func onToggleFullscreenPressed() {
        // Native fullscreen (the Spaces transition the fullscreen state test
        // drives) is only available to regular-policy apps. The harness
        // launches this app regular already; a `--headless` (accessory) run
        // has its policy lifted here for the transition. Activate either
        // way: a regular app that lost the front slot to an earlier test
        // still needs it for the transition.
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        // Keep a second app window on the original Space. App.windows() must
        // continue to discover it while the primary window occupies the
        // fullscreen Space; filtering by the active Space would lose it.
        if spaceCompanion == nil {
            let companion = NSWindow(
                contentRect: NSRect(x: window.frame.minX + 40, y: window.frame.minY + 40,
                                    width: 280, height: 140),
                styleMask: [.titled, .closable],
                backing: .buffered,
                defer: false
            )
            companion.title = "Space Companion"
            spaceCompanion = companion
        }
        spaceCompanion?.orderFront(nil)
        // AppKit documents that `toggleFullScreen:` "may simply do nothing"
        // without FullScreenPrimary/FullScreenAuxiliary in collectionBehavior.
        // The harness window servers complete the ENTRY transition but never
        // the EXIT one (the test asserts entry only), so the insert is here
        // for correctness on real sessions and for manual debugging.
        window.collectionBehavior.insert(.fullScreenPrimary)
        // Give the provider poll one deterministic chance to observe both
        // windows before the asynchronous Space transition begins.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            self?.window.toggleFullScreen(nil)
        }
    }

    // References to controls that need state changes
    var cancelButton: NSButton!
    var radioA: NSButton!
    var slider: NSSlider!
    var listTable: NSTableView!
    var usersTable: NSTableView!
    var statusLabel: NSTextField!
    var extraOption: NSButton?
    var rowCount: Int = 5
    let users = [["Alice", "Admin"], ["Bob", "User"]]
    var produceTree: NSOutlineView!

    /// The "Rich Text" view's content. 😀 and 𝄞 are outside the BMP (two
    /// UTF-16 units each), so an offset after one is wrong if any layer
    /// counts code points. Mirrored as TEXT in test_cocoa_rich.py.
    static let richText = "Hello wörld 😀 bold italic\nSecond line under red 𝄞 end\n\nFinal paragraph"

    static func richAttributedText() -> NSAttributedString {
        let base = NSFont.systemFont(ofSize: 13)
        let s = NSMutableAttributedString(
            string: richText,
            attributes: [.font: base, .foregroundColor: NSColor.black]
        )
        let ns = richText as NSString
        s.addAttribute(.font, value: NSFont.boldSystemFont(ofSize: 13), range: ns.range(of: "bold"))
        let italic = NSFontManager.shared.convert(base, toHaveTrait: .italicFontMask)
        s.addAttribute(.font, value: italic, range: ns.range(of: "italic"))
        let red = ns.range(of: "red")
        s.addAttribute(
            .foregroundColor, value: NSColor(srgbRed: 1, green: 0, blue: 0, alpha: 1), range: red
        )
        s.addAttribute(.underlineStyle, value: NSUnderlineStyle.single.rawValue, range: red)
        return s
    }
}

// ── Produce tree (NSOutlineView) ──────────────────────────────────────────────

final class ProduceNode: NSObject {
    let name: String
    let children: [ProduceNode]
    init(_ name: String, _ children: [ProduceNode] = []) {
        self.name = name
        self.children = children
    }
}

let produceRoots = [
    ProduceNode("Vegetables", [ProduceNode("Carrot"), ProduceNode("Leek")]),
    ProduceNode("Dairy", [ProduceNode("Milk")]),
]

extension AppDelegate: NSOutlineViewDataSource, NSOutlineViewDelegate {
    func outlineView(_: NSOutlineView, numberOfChildrenOfItem item: Any?) -> Int {
        (item as? ProduceNode)?.children.count ?? produceRoots.count
    }

    func outlineView(_: NSOutlineView, child index: Int, ofItem item: Any?) -> Any {
        (item as? ProduceNode)?.children[index] ?? produceRoots[index]
    }

    func outlineView(_: NSOutlineView, isItemExpandable item: Any) -> Bool {
        !((item as? ProduceNode)?.children.isEmpty ?? true)
    }

    /// The "Produce" column shows the name, the "Kind" column "Group" for a
    /// node with children and "Item" for a leaf. Mirrored in
    /// test_cocoa_rich.py.
    func outlineView(_: NSOutlineView, viewFor column: NSTableColumn?, item: Any) -> NSView? {
        let node = item as? ProduceNode
        let label: String
        if column?.identifier.rawValue == "kind" {
            label = (node?.children.isEmpty ?? true) ? "Item" : "Group"
        } else {
            label = node?.name ?? ""
        }
        let text = NSTextField(labelWithString: label)
        let cell = NSTableCellView()
        cell.addSubview(text)
        cell.textField = text
        text.frame = cell.bounds
        text.autoresizingMask = [.width, .height]
        return cell
    }
}

// ── AXOpen-only element ───────────────────────────────────────────────────────

/// Exposes `AXOpen` and no `AXPress`, like a Finder sidebar item. Each AXOpen
/// bumps the value, which is what the test reads back.
///
/// The action list and dispatch come from the legacy informal protocol,
/// because the NSAccessibility protocol has no `accessibilityPerformOpen`.
/// This is an `NSAccessibilityElement` (an NSObject), not an NSView: on an
/// NSView, AppKit listed the legacy AXOpen but answered a perform with
/// kAXErrorAttributeUnsupported (-25205) without calling
/// `accessibilityPerformAction:`. AccessKit's macOS adapter mixes the two
/// protocols the same way on plain NSObjects, for `AXScrollToVisible`.
class OpenOnlyElement: NSAccessibilityElement {
    static let openAction = NSAccessibility.Action(rawValue: "AXOpen")
    private var openCount = 0

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .group }
    override func accessibilityLabel() -> String? { "Open Target" }
    override func accessibilityValue() -> Any? { "opened \(openCount)" }

    override func accessibilityActionNames() -> [NSAccessibility.Action] {
        [OpenOnlyElement.openAction]
    }

    override func isAccessibilitySelectorAllowed(_ selector: Selector) -> Bool {
        if selector == #selector(OpenOnlyElement.accessibilityPerformAction(_:)) {
            return true
        }
        return super.isAccessibilitySelectorAllowed(selector)
    }

    override func accessibilityPerformAction(_ action: NSAccessibility.Action) {
        if action == OpenOnlyElement.openAction {
            openCount += 1
        }
    }
}

/// Hosts the AXOpen-only element: an ignored view whose one accessibility
/// child is the element, framed to the view's bounds.
class OpenOnlyHost: NSView {
    private lazy var element: OpenOnlyElement = {
        let element = OpenOnlyElement()
        element.setAccessibilityParent(self)
        return element
    }()

    override func isAccessibilityElement() -> Bool { false }

    override func accessibilityChildren() -> [Any]? {
        element.setAccessibilityFrameInParentSpace(bounds)
        return [element]
    }
}

// ── Key events ────────────────────────────────────────────────────────────────

/// Keeps the first character of each key event it receives, as a control
/// that handles `keyDown` (Calculator, a game, a terminal) does. Text views
/// read the whole string of an event, so they cannot show a typed string that
/// arrives as one event. A key that arrives with Command held is kept with a
/// "⌘" in front, so a lost Command key-up shows as "⌘i" rather than "i".
/// Focusing it clears what it kept.
class KeyEventView: NSView {
    private var keys = ""

    override var acceptsFirstResponder: Bool { true }

    override func keyDown(with event: NSEvent) {
        if let first = event.characters?.first {
            if event.modifierFlags.contains(.command) {
                keys.append("⌘")
            }
            keys.append(first)
        }
    }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .group }
    override func accessibilityLabel() -> String? { "Key Events" }
    override func accessibilityValue() -> Any? { keys }
    override func isAccessibilityFocused() -> Bool { window?.firstResponder === self }
    override func setAccessibilityFocused(_ focused: Bool) {
        if focused {
            keys = ""
            window?.makeFirstResponder(self)
        }
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.systemBlue.setFill()
        bounds.fill()
    }
}

/// Keeps the direction of each scroll event it receives: "↓" for one that
/// scrolls toward the end of the content, "↑" toward the start, "→" and "←"
/// for the horizontal axis. Focusing it clears what it kept.
class WheelContentView: NSView {
    override var isFlipped: Bool { true }
    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .group }
    override func accessibilityLabel() -> String? { "Wheel Content Offset" }
    override func accessibilityValue() -> Any? {
        let origin = superview?.bounds.origin ?? .zero
        return "\(origin.x),\(origin.y)"
    }
}

class WheelEventView: NSScrollView {
    private var directions = ""

    override init(frame: NSRect) {
        super.init(frame: frame)
        // A real AppKit scroller: record direction and let NSScrollView move
        // its document, so tests observe distance as well as event delivery.
        documentView = WheelContentView(frame: NSRect(x: 0, y: 0, width: 2000, height: 2000))
        contentView.scroll(to: NSPoint(x: 400, y: 400))
        reflectScrolledClipView(contentView)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    override var acceptsFirstResponder: Bool { true }
    // NSScrollView normally forwards first responder to its document. This
    // fixture owns its focus/reset contract, as the original event view did.
    override func becomeFirstResponder() -> Bool { true }

    override func scrollWheel(with event: NSEvent) {
        super.scrollWheel(with: event)
        if event.scrollingDeltaY != 0 {
            directions.append(event.scrollingDeltaY < 0 ? "↓" : "↑")
        }
        if event.scrollingDeltaX != 0 {
            directions.append(event.scrollingDeltaX < 0 ? "→" : "←")
        }
    }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .group }
    override func accessibilityLabel() -> String? { "Wheel Events" }
    override func accessibilityValue() -> Any? { directions }
    override func isAccessibilityFocused() -> Bool { window?.firstResponder === self }
    override func setAccessibilityFocused(_ focused: Bool) {
        if focused {
            directions = ""
            window?.makeFirstResponder(self)
        }
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.systemGreen.setFill()
        bounds.fill()
    }
}

// ── Drag and drop ─────────────────────────────────────────────────────────────

let dragPayload = "xa11y-drag-payload"

/// Starts a real NSDraggingSession carrying `dragPayload` on the first
/// mouse-dragged event after a mouse-down: the path a synthesized drag has to
/// drive for an AppKit drop to happen.
class DragSourceView: NSView, NSDraggingSource {
    private var sessionStarted = false
    // Stage counters for the drag test's diagnosis, read through AXHelp
    // (xa11y's `description`): which step of a synthesized drag AppKit saw.
    private var downs = 0
    private var dragged = 0
    private var began = 0
    private var ended = "none"

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .group }
    override func accessibilityLabel() -> String? { "Drag Source" }
    override func accessibilityHelp() -> String? {
        "down:\(downs) dragged:\(dragged) began:\(began) ended:\(ended)"
    }

    // The headless app is never active; without this the first click on an
    // inactive window only activates it and never reaches the view.
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.systemBlue.setFill()
        bounds.fill()
    }

    override func mouseDown(with event: NSEvent) {
        downs += 1
        sessionStarted = false
    }

    override func mouseDragged(with event: NSEvent) {
        dragged += 1
        guard !sessionStarted else { return }
        sessionStarted = true
        let item = NSDraggingItem(pasteboardWriter: dragPayload as NSString)
        item.setDraggingFrame(bounds, contents: nil)
        beginDraggingSession(with: [item], event: event, source: self)
    }

    func draggingSession(
        _ session: NSDraggingSession,
        sourceOperationMaskFor context: NSDraggingContext
    ) -> NSDragOperation {
        .copy
    }

    func draggingSession(_ session: NSDraggingSession, willBeginAt screenPoint: NSPoint) {
        began += 1
    }

    func draggingSession(
        _ session: NSDraggingSession,
        endedAt screenPoint: NSPoint,
        operation: NSDragOperation
    ) {
        ended = "op=\(operation.rawValue)@(\(Int(screenPoint.x)),\(Int(screenPoint.y)))"
    }
}

/// Accepts `dragPayload` drops and counts them in its accessibility value
/// ("drops: N"), which is what the drag test reads back.
class DropTargetView: NSView {
    private var drops = 0
    // Stage counters for the drag test's diagnosis, read through AXHelp.
    private var entered = 0
    private var updated = 0
    private var exited = 0
    private var prepared = 0
    private var performed = 0

    override init(frame: NSRect) {
        super.init(frame: frame)
        registerForDraggedTypes([.string])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not used")
    }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .group }
    override func accessibilityLabel() -> String? { "Drop Target" }
    override func accessibilityValue() -> Any? { "drops: \(drops)" }
    override func accessibilityHelp() -> String? {
        "entered:\(entered) updated:\(updated) exited:\(exited) " +
            "prepared:\(prepared) performed:\(performed)"
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.systemGreen.setFill()
        bounds.fill()
    }

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        entered += 1
        return .copy
    }

    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
        updated += 1
        return .copy
    }

    override func draggingExited(_ sender: NSDraggingInfo?) {
        exited += 1
    }

    override func prepareForDragOperation(_ sender: NSDraggingInfo) -> Bool {
        prepared += 1
        return true
    }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        performed += 1
        guard sender.draggingPasteboard.string(forType: .string) == dragPayload else {
            return false
        }
        drops += 1
        NSAccessibility.post(element: self, notification: .valueChanged)
        return true
    }
}

// ── NSTableViewDataSource ─────────────────────────────────────────────────────

extension AppDelegate: NSTableViewDataSource {
    func numberOfRows(in tableView: NSTableView) -> Int {
        tableView === usersTable ? users.count : rowCount
    }

    func tableView(_ tableView: NSTableView, objectValueFor column: NSTableColumn?, row: Int) -> Any? {
        if tableView === usersTable {
            // Unused (the users table is view-based via the delegate below),
            // but harmless to answer correctly.
            let colIndex = column?.identifier.rawValue == "role" ? 1 : 0
            return users[row][colIndex]
        }
        return "Item \(row + 1)"
    }
}

// ── NSTableViewDelegate (view-based users table) ──────────────────────────────

extension AppDelegate: NSTableViewDelegate {
    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard tableView === usersTable, let column = tableColumn else { return nil }
        let colIndex = column.identifier.rawValue == "role" ? 1 : 0
        let text = NSTextField(labelWithString: users[row][colIndex])
        let cell = NSTableCellView()
        cell.addSubview(text)
        cell.textField = text
        text.frame = cell.bounds
        text.autoresizingMask = [.width, .height]
        return cell
    }
}

// ── SwiftUI scene window ──────────────────────────────────────────────────────

/// A window that SwiftUI's scene lifecycle creates. Its AX element advertises
/// AXRaise and answers it with kAXErrorAttributeUnsupported (macOS 26), unlike
/// an NSWindow that hosts SwiftUI content.
struct SceneWindowApp: App {
    init() {
        DispatchQueue.main.async { NSApp.setActivationPolicy(.regular) }
    }

    var body: some Scene {
        WindowGroup("xa11y SwiftUI Scene") {
            Text("SwiftUI scene window").frame(width: 320, height: 160)
        }
    }
}

// ── Application ──────────────────────────────────────────────────────────────

/// Lists one more accessibility child than its windows and menu bar, as
/// AppKit's Touch Bar element (`AXFunctionRowTopLevelElement`) does on every
/// app of a Mac that has one.
final class TestApplication: NSApplication {
    lazy var appLevelButton: NSAccessibilityElement = {
        let button = NSAccessibilityElement()
        button.setAccessibilityRole(.button)
        button.setAccessibilityLabel("xa11y App-Level Button")
        button.setAccessibilityParent(self)
        return button
    }()

    override func accessibilityChildren() -> [Any]? {
        (super.accessibilityChildren() ?? []) + [appLevelButton]
    }
}

// ── Run ───────────────────────────────────────────────────────────────────────

if args.contains("--swiftui-scene") {
    SceneWindowApp.main()
} else {
    let app = TestApplication.shared
    let delegate = AppDelegate()
    app.delegate = delegate
    app.run()
}
