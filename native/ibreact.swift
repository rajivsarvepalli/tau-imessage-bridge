// ibreact — put a tapback on a message in Messages.
//
// Reactions are not part of Messages' AppleScript dictionary, and writing them into
// chat.db does not reliably reach the other side. So this drives the real thing: the
// bubble's context menu, through the Accessibility API. That means the process running
// it needs Accessibility permission for Messages.
//
//   ibreact --probe                        is Messages visible to Accessibility?
//   ibreact --list                         bubbles in the focused thread, top to bottom
//   ibreact --tree                         rough accessibility outline of the window
//   ibreact --tapback like [--match text]  react to the newest bubble (or the newest match)
//
// Exit codes: 0 reacted, 2 nothing matched, 3 permission denied, 4 Messages not running,
// 5 usage error.

import AppKit
import ApplicationServices
import Foundation

let messagesBundleID = "com.apple.MobileSMS"

// What each tapback is called, in every spelling Messages has used. The menu titles are the SF
// Symbol names — "Heart", "Thumbs up", "Exclamation mark" — not the words the picker shows, so
// matching only on "Love"/"Like" finds nothing at all and looks like a missing grant.
let tapbackNames: [String: [String]] = [
    "love": ["Heart", "Love", "❤️", "♥️"],
    "like": ["Thumbs up", "Like", "👍"],
    "dislike": ["Thumbs down", "Dislike", "👎"],
    "laugh": ["Ha ha", "Haha", "Laugh", "😂"],
    "emphasize": ["Exclamation mark", "Emphasize", "‼️", "❗️"],
    "question": ["Question mark", "Question", "❓"],
]
let submenuTitles = ["Tapbacks", "Tapback", "React", "Reactions"]

func attr(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
}

func stringAttr(_ element: AXUIElement, _ name: String) -> String? {
    guard let raw = attr(element, name) else { return nil }
    return (raw as? NSString) as String?
}

func elementAttr(_ element: AXUIElement, _ name: String) -> AXUIElement? {
    guard let raw = attr(element, name) else { return nil }
    let candidate = raw as! AXUIElement
    return AXUIElementGetTypeID() == CFGetTypeID(candidate) ? candidate : nil
}

func children(of element: AXUIElement) -> [AXUIElement] {
    (attr(element, kAXChildrenAttribute) as? [AXUIElement]) ?? []
}

func role(of element: AXUIElement) -> String { stringAttr(element, kAXRoleAttribute) ?? "" }
func title(of element: AXUIElement) -> String { stringAttr(element, kAXTitleAttribute) ?? "" }
func value(of element: AXUIElement) -> String { stringAttr(element, kAXValueAttribute) ?? "" }
func help(of element: AXUIElement) -> String { stringAttr(element, kAXHelpAttribute) ?? "" }
func description(of element: AXUIElement) -> String { stringAttr(element, kAXDescriptionAttribute) ?? "" }
func identifier(of element: AXUIElement) -> String { stringAttr(element, kAXIdentifierAttribute) ?? "" }

func label(of element: AXUIElement) -> String {
    for candidate in [title(of: element), value(of: element), description(of: element), help(of: element)] {
        if !candidate.isEmpty { return candidate }
    }
    return ""
}

func actions(of element: AXUIElement) -> [String] {
    var names: CFArray?
    guard AXUIElementCopyActionNames(element, &names) == .success, let array = names as? [String] else { return [] }
    return array
}

func position(_ element: AXUIElement) -> CGPoint? {
    guard let raw = attr(element, kAXPositionAttribute) else { return nil }
    var point = CGPoint.zero
    AXValueGetValue(raw as! AXValue, .cgPoint, &point)
    return point
}

func size(_ element: AXUIElement) -> CGSize? {
    guard let raw = attr(element, kAXSizeAttribute) else { return nil }
    var extent = CGSize.zero
    AXValueGetValue(raw as! AXValue, .cgSize, &extent)
    return extent
}

func perform(_ element: AXUIElement, _ action: String) -> Bool {
    AXUIElementPerformAction(element, action as CFString) == .success
}

/// Depth-first walk. Return false from `visit` to stop early.
func walk(_ element: AXUIElement, depth: Int = 0, limit: Int = 4000, _ visit: (AXUIElement, Int) -> Bool) -> Bool {
    var budget = limit
    func step(_ current: AXUIElement, _ level: Int) -> Bool {
        budget -= 1
        if budget <= 0 { return false }
        if !visit(current, level) { return false }
        for child in children(of: current) {
            if !step(child, level + 1) { return false }
        }
        return true
    }
    return step(element, depth)
}

func messagesApplication() -> (NSRunningApplication, AXUIElement)? {
    guard let running = NSRunningApplication.runningApplications(withBundleIdentifier: messagesBundleID).first else {
        FileHandle.standardError.write("Messages is not running\n".data(using: .utf8)!)
        return nil
    }
    let app = AXUIElementCreateApplication(running.processIdentifier)
    // Two seconds, not the framework's ~60. A panel Messages is busy with answers each attribute
    // fetch late rather than not at all, and one hung read in a 4,000-element walk is enough to
    // blow the probe's whole budget and report a stall that is really just slowness.
    AXUIElementSetMessagingTimeout(app, 2.0)
    return (running, app)
}

func trusted() -> Bool { AXIsProcessTrusted() }

func windows(of app: AXUIElement) -> [AXUIElement] {
    (attr(app, kAXWindowsAttribute) as? [AXUIElement]) ?? []
}

/// Anything that reads like a message bubble: a static text (or group holding one) with text in it.
struct Bubble {
    let element: AXUIElement
    let text: String
    let y: CGFloat
}

/// The message list, identified by the class name Messages itself uses for it.
///
/// Worth naming rather than guessing from roles: the sidebar rows have the same shape as bubbles
/// — same actions, text in them, screen position lower down — and a press on one of those opens
/// "Mark as Unread / Block Person", never a tapback. The first version of this helper reacted to
/// whichever text element happened to sort last on screen, which was usually the sidebar.
let transcriptIDs = ["TranscriptCollectionView", "CKCollectionView", "MessageListView"]

func isTranscript(_ element: AXUIElement) -> Bool {
    let id = identifier(of: element)
    return transcriptIDs.contains(where: { id.localizedCaseInsensitiveContains($0) })
}

func transcript(in app: AXUIElement) -> AXUIElement? {
    var found: AXUIElement?
    _ = walk(app) { element, _ in
        if isTranscript(element) { found = element; return false }
        return true
    }
    return found
}

/// Menus that are actually on screen: context menus hang off the application element, while the
/// menu bar's own menus are in the tree whether open or closed. Only the former has tapbacks.
func contextMenus(in app: AXUIElement) -> [AXUIElement] {
    var menus: [AXUIElement] = []
    _ = walk(app) { element, _ in
        if role(of: element) == "AXMenu", !underMenuBar(element) { menus.append(element) }
        return true
    }
    return menus
}

func underMenuBar(_ element: AXUIElement) -> Bool {
    var current = elementAttr(element, kAXParentAttribute)
    var hops = 0
    while let node = current, hops < 12 {
        if role(of: node) == "AXMenuBar" { return true }
        current = elementAttr(node, kAXParentAttribute)
        hops += 1
    }
    return false
}

/// The marks Messages wraps a receipt in, plus ordinary whitespace.
let directionalMarks = CharacterSet(charactersIn: "\u{200E}\u{200F}\u{2066}\u{2067} \t\n")

/// True if this element or something under it is a message balloon.
func hasBalloon(_ element: AXUIElement) -> Bool {
    var hit = false
    _ = walk(element) { node, _ in
        if identifier(of: node).localizedCaseInsensitiveContains("balloon") { hit = true; return false }
        return true
    }
    return hit
}

/// Lines the transcript shows *about* messages — the read receipt, delivery notes, day dividers —
/// rather than being one.
///
/// They sit under the last real bubble, so sorting by y makes one of them the "newest message", and a
/// press on a receipt raises a menu with no tapbacks in it. Every reaction then fails as "the menu on
/// the row has no like", which reads like a broken grant and is really a mis-picked target.
func isTranscriptChrome(_ element: AXUIElement, _ text: String) -> Bool {
    guard role(of: element) == "AXStaticText" else { return false }
    if hasBalloon(element) { return false }
    let trimmed = text.trimmingCharacters(in: directionalMarks)
    let lower = trimmed.lowercased()
    let receipts = ["read ", "delivered", "edited ", "deleted ", "unsent", "revoked", "typing",
                    "today", "yesterday", "loading", "sent ", "received ", "missed audio call",
                    "face time", "named the group", "changed the photo", "you added", "you removed"]
    if receipts.contains(where: { lower.hasPrefix($0) }) { return true }
    // Day and time dividers. Anchored and whole, so a message that happens to read "1234" or
    // "read this later" is not silently dropped.
    let shapes = [
        "^[\\p{Alphabetic}{3,9} ]?\\d{1,2}:\\d{2} ?([AP]M)?$",
        "^\\p{Alphabetic}{3,9} \\d{1,2}, \\d{1,2}:\\d{2}",
        "^\\d{1,2}/\\d{1,2}/\\d{2,4}( \\d{1,2}:\\d{2} ?([AP]M)?)?$",
    ]
    for shape in shapes where trimmed.range(of: shape, options: .regularExpression) != nil {
        return true
    }
    return false
}

func bubbles(in app: AXUIElement) -> [Bubble] {
    guard let scope = transcript(in: app) else {
        // No transcript on screen: either no thread is open or Messages renamed its view. Empty
        // is the honest answer — reacting to the sidebar would react to the wrong thing.
        return []
    }
    var found: [Bubble] = []
    _ = walk(scope) { element, _ in
        let kind = role(of: element)
        guard ["AXStaticText", "AXTextArea", "AXGroup", "AXButton"].contains(kind) else { return true }
        let text = label(of: element)
        if text.count > 0 && text.count < 4000 && !isTranscriptChrome(element, text) {
            let point = position(element) ?? .zero
            found.append(Bubble(element: element, text: text, y: point.y))
        }
        return true
    }
    // Keep every text-bearing element, not just the balloons (identifier `CKBalloonTextView`). A
    // balloon's label is exactly the message text, which is nicer to match, but Messages does not
    // always realize one for the newest bubble: a 141-character inbound existed only as a row with
    // a clipped label, so a balloons-only view reported a message that was plainly on screen as
    // "not found". A row's label is "sender, message, time", which still contains the message, and
    // both resolve to the same row through row(for:in:) anyway.
    return found.sorted { $0.y < $1.y }
}

/// The transcript row that holds this element: the one the collection view lists directly.
func row(for element: AXUIElement, in scope: AXUIElement) -> AXUIElement? {
    var current = element
    var hops = 0
    while hops < 14 {
        guard let parent = elementAttr(current, kAXParentAttribute) else { return nil }
        if CFEqual(parent as CFTypeRef, scope as CFTypeRef) { return current }
        current = parent
        hops += 1
    }
    return nil
}

/// The element to right-click, as a last resort when no collection view was found: walk up from
/// the text until something offers AXShowMenu.
func menuTarget(for bubble: AXUIElement, app: AXUIElement) -> AXUIElement? {
    var current: AXUIElement? = bubble
    var hops = 0
    while let element = current, hops < 8 {
        if actions(of: element).contains("AXShowMenu") { return element }
        current = elementAttr(element, kAXParentAttribute)
        hops += 1
    }
    // Menu-less bubbles: the app-level element still accepts a synthesized click.
    return bubble
}

func center(of element: AXUIElement) -> CGPoint? {
    guard let point = position(element), let extent = size(element), extent.width > 2, extent.height > 2 else { return nil }
    return CGPoint(x: point.x + extent.width / 2, y: point.y + extent.height / 2)
}

/// Press and hold, the way a hand does it: move onto the bubble, then right-click it.
///
/// `AXShowMenu` answers for whichever element it is performed on, so on a text node it keeps
/// producing the editing menu. A real right-click on the row is what makes Messages raise the
/// tapback strip. It moves the pointer, which is why react() only reaches for it after the
/// quieter route has failed.
func pressAndHold(at point: CGPoint) {
    let source = CGEventSource(stateID: .combinedSessionState)
    CGEvent(mouseEventSource: source, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .right)?.post(tap: .cghidEventTap)
    usleep(150_000)
    CGEvent(mouseEventSource: source, mouseType: .rightMouseDown, mouseCursorPosition: point, mouseButton: .right)?.post(tap: .cghidEventTap)
    usleep(90_000)
    CGEvent(mouseEventSource: source, mouseType: .rightMouseUp, mouseCursorPosition: point, mouseButton: .right)?.post(tap: .cghidEventTap)
}

/// Leave nothing open behind us: a stuck menu holds the thread's window and blocks the next turn.
func dismissMenus(in app: AXUIElement) {
    _ = walk(app) { element, _ in
        if role(of: element) == "AXMenu" { _ = perform(element, "AXCancel") }
        return true
    }
    if let escape = CGEvent(keyboardEventSource: CGEventSource(stateID: .combinedSessionState), virtualKey: 53, keyDown: true) {
        escape.post(tap: .cghidEventTap)
    }
}

func findMenu(in app: AXUIElement) -> AXUIElement? {
    contextMenus(in: app).first
}

func item(_ menu: AXUIElement, matching names: [String]) -> AXUIElement? {
    for child in children(of: menu) {
        let here = [title(of: child), description(of: child), help(of: child)]
        for name in names {
            if here.contains(where: { $0.localizedCaseInsensitiveContains(name) }) { return child }
        }
    }
    return nil
}

/// An item in any menu that is genuinely open, descending into a Tapbacks submenu when there is one.
func menuTapback(in app: AXUIElement, aliases: [String]) -> AXUIElement? {
    for menu in contextMenus(in: app) {
        // "Tapback" and "Tapback Details" both contain the word, and only the first has the six
        // reactions in it, so an exact title wins over a substring.
        let titled = children(of: menu).filter { child in role(of: child) == "AXMenuItem" }
        let submenuItem = titled.first { child in submenuTitles.contains(title(of: child)) }
            ?? titled.first { child in submenuTitles.contains(where: { title(of: child).localizedCaseInsensitiveContains($0) }) }
        if let sub = submenuItem {
            _ = pick(sub)
            usleep(260_000)
            if let inner = submenu(of: sub), let hit = item(inner, matching: aliases) { return hit }
        }
        if let hit = item(menu, matching: aliases) { return hit }
    }
    return nil
}

func menuTitles(_ menu: AXUIElement) -> String {
    let seen = children(of: menu).map { title(of: $0) }.filter { !$0.isEmpty }.joined(separator: " | ")
    return seen.isEmpty ? "(nothing titled)" : seen
}

func submenu(of element: AXUIElement) -> AXUIElement? {
    for child in children(of: element) where role(of: child) == "AXMenu" { return child }
    return nil
}

/// The reaction picker, wherever Messages chose to put it: an item in a menu, or a button in the
/// strip a long-press raises. Only clickable roles count — a row's label contains the message
/// text, so "like" in a sentence would otherwise read as a Like button.
func tapbackEntry(in app: AXUIElement, aliases: [String]) -> AXUIElement? {
    var fallback: AXUIElement?
    _ = walk(app) { element, _ in
        let kind = role(of: element)
        guard ["AXMenuItem", "AXButton", "AXImage", "AXCheckBox"].contains(kind) else { return true }
        // The menu bar carries "Tapback Last Message…" at all times, and "Tapback Details…" lives
        // on the bubbles themselves; neither is a button that applies a reaction.
        if kind == "AXMenuItem" && underMenuBar(element) { return true }
        let name = [title(of: element), description(of: element), help(of: element), identifier(of: element)]
            .joined(separator: " ")
        guard !name.isEmpty, aliases.contains(where: { name.localizedCaseInsensitiveContains($0) }) else { return true }
        if name.localizedCaseInsensitiveContains("Tapback Details") { return true }
        if kind == "AXMenuItem" { fallback = element; return false }
        if fallback == nil { fallback = element }
        return true
    }
    return fallback
}

/// An outline of what is on screen: menus and popovers hang off the application element rather
/// than the window, so this is where to look after a press. Printed on failure, because guessing
/// at a UI that cannot be seen from here is how the previous version shipped.
func outlines(in app: AXUIElement, depth: Int = 6, maxLines: Int = 40) -> String {
    var lines: [String] = []
    var budget = 3000
    func step(_ element: AXUIElement, _ level: Int) {
        budget -= 1
        if level > depth || lines.count > maxLines || budget <= 0 { return }
        let kind = role(of: element)
        let interesting = level == 0 || ["AXMenu", "AXMenuItem", "AXPopover", "AXButton", "AXImage", "AXWindow"].contains(kind)
        if interesting {
            let name = label(of: element).replacingOccurrences(of: "\n", with: " ")
            lines.append("\(String(repeating: "  ", count: level))\(kind) \(identifier(of: element)) \(name.prefix(40)) [\(actions(of: element).joined(separator: ","))]")
        }
        for child in children(of: element) { step(child, level + 1) }
    }
    step(app, 0)
    return lines.joined(separator: "\n")
}

func pick(_ element: AXUIElement) -> Bool {
    for action in ["AXPick", "AXPress", "AXHover"] where perform(element, action) { return true }
    return false
}

/// The composer: the field Messages types its own typing state from.
///
/// Identified by its internal name rather than by role. The window has other text fields — the
/// sidebar's search box is one — and typing into that would raise nothing and leak a space.
func composer(in app: AXUIElement) -> AXUIElement? {
    var fallback: AXUIElement?
    _ = walk(app) { element, _ in
        guard role(of: element) == "AXTextField" else { return true }
        let id = identifier(of: element)
        if id.localizedCaseInsensitiveContains("messageBodyField") { fallback = element; return false }
        if fallback == nil, let parent = elementAttr(element, kAXParentAttribute),
           identifier(of: parent).localizedCaseInsensitiveContains("MessageEntryView") {
            fallback = element
        }
        return true
    }
    return fallback
}

func key(_ code: CGKeyCode) {
    let source = CGEventSource(stateID: .combinedSessionState)
    CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: true)?.post(tap: .cghidEventTap)
    usleep(45_000)
    CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false)?.post(tap: .cghidEventTap)
}

/// Raise Messages' own typing indicator by typing a space and deleting it.
///
/// There is no API for the three-dot bubble — no AppleScript command, nothing in the URL scheme.
/// It is a side effect of keys arriving in the composer, so this produces the effect by causing
/// it. A space is the character to risk: if the delete does not land, the worst case is an
/// invisible draft in a box that was already empty.
///
/// The field is read between the two keystrokes on purpose. "the indicator appeared" is not
/// something this process can observe, so the proof offered is that the text changed and came
/// back — without it, a keystroke that went nowhere would look like success.
func typingHint(pulses: Int = 5) -> Int32 {
    if !trusted() {
        print("not trusted: grant Accessibility, then retry")
        return 3
    }
    guard let (_, app) = messagesApplication() else { return 4 }
    guard let field = composer(in: app) else {
        print("no composer found; is a thread open in a window?")
        return 2
    }
    let before = value(of: field)
    if !before.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
        // Somebody is typing. A space-and-delete into their draft would insert a space and eat
        // the character before it, so an occupied composer means leave it alone, not force it.
        print("composer holds \"\(before.prefix(40))\"; leaving the draft alone")
        return 6
    }
    _ = AXUIElementSetAttributeValue(field, kAXFocusedAttribute as CFString, kCFBooleanTrue)
    usleep(150_000)
    var during = ""
    // Several pulses by default: the indicator is a timer, and one keystroke flashes it for less
    // than a second — too short to tell apart from a glitch when a person is watching a phone.
    for _ in 0..<max(1, pulses) {
        key(49)  // kVK_Space
        usleep(300_000)
        if during.isEmpty { during = value(of: field) }
        key(51)  // kVK_Delete
        usleep(220_000)
    }
    let after = value(of: field)
    let landed = during != before
    print("focused composer; typed \(landed ? "landed" : "DID NOT LAND"); \"\(before.prefix(30))\" -> \"\(during.prefix(30))\" -> \"\(after.prefix(30))\"")
    if !landed {
        print("the field never changed, so Messages was not told anyone is typing")
        return 2
    }
    if after != before {
        print("warning: the delete left something behind in the composer")
        return 2
    }
    return 0
}

// -- commands -------------------------------------------------------------

/// Show the system's own "allow this app to control your computer" dialog. Without this the
/// helper just reports "not trusted" forever, and a launchd job has no obvious way to ask.
func promptTrust() -> Int32 {
    if trusted() {
        print("trusted")
        return 0
    }
    let key = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
    let options = [key: true] as CFDictionary
    let allowed = AXIsProcessTrustedWithOptions(options)
    print(allowed ? "trusted" : "prompt shown: turn on iMessage Bridge under Accessibility, then re-run")
    return allowed ? 0 : 3
}

func probe() -> Int32 {
    if !trusted() {
        print("not trusted: grant Accessibility to the process running this (System Settings > Privacy & Security > Accessibility)")
        return 3
    }
    guard let (_, app) = messagesApplication() else { return 4 }
    let list = bubbles(in: app)
    print("trusted; Messages visible; \(list.count) text-bearing elements in \(windows(of: app).count) window(s)")
    return 0
}

func list() -> Int32 {
    guard trusted() else {
        print("not trusted: grant Accessibility")
        return 3
    }
    guard let (_, app) = messagesApplication() else { return 4 }
    for (index, bubble) in bubbles(in: app).enumerated() {
        let snippet = bubble.text.replacingOccurrences(of: "\n", with: " ").prefix(70)
        print("\(index)  y=\(Int(bubble.y))  \(String(snippet))")
    }
    return 0
}

func tree() -> Int32 {
    guard trusted() else {
        print("not trusted: grant Accessibility")
        return 3
    }
    guard let (_, app) = messagesApplication() else { return 4 }
    // The application element's own children matter as much as the windows: menus and popovers
    // are siblings of the window, so a window-only walk never shows a reaction picker.
    for element in children(of: app) {
        print("TOP \(role(of: element)) \(identifier(of: element)) \(title(of: element))")
        _ = walk(element) { node, level in
            if level > 9 { return true }
            let name = label(of: node)
            let acts = actions(of: node).joined(separator: ",")
            print("\(String(repeating: "  ", count: level))\(role(of: node)) \(identifier(of: node)) \(name.prefix(48)) [\(acts)]")
            return true
        }
    }
    return 0
}

/// Make Messages the frontmost app with its first window raised, and say whether it took.
///
/// Setting `AXFrontmost` alone is not enough since macOS began restricting focus changes, so this
/// asks LaunchServices as well and then *reads the attribute back*: a tapback failure with Messages
/// in the background reads as "the row's menu has no like", which is a misleading thing to tell
/// somebody who has granted Accessibility correctly.
func focus(_ running: NSRunningApplication, _ app: AXUIElement) -> Bool {
    _ = running.activate(options: [.activateAllWindows])
    AXUIElementSetAttributeValue(app, "AXFrontmost" as CFString, kCFBooleanTrue)
    if let window = windows(of: app).first {
        _ = perform(window, "AXRaise")
    }
    usleep(400_000)
    let frontmost = (attr(app, "AXFrontmost") as? Bool) ?? false
    return frontmost || running.isActive
}

func react(name: String, needle: String?) -> Int32 {
    guard let aliases = tapbackNames[name.lowercased()] else {
        print("unknown tapback \(name); expected one of \(tapbackNames.keys.sorted().joined(separator: ", "))")
        return 5
    }
    if !trusted() {
        print("not trusted: grant Accessibility, then retry")
        return 3
    }
    guard let (running, app) = messagesApplication() else { return 4 }

    var candidates = bubbles(in: app)
    if let needle = needle, !needle.isEmpty {
        let wanted = needle.trimmingCharacters(in: .whitespacesAndNewlines)
        // Messages clips a bubble's accessibility label once the text is long enough, so the whole
        // string is not reliably there to match against — a 50-character message was invisible to
        // this helper while a 36-character one matched fine. Try the whole needle, then shorter
        // heads of it. The newest match wins, so a short head that also appears in an older
        // bubble still lands on the message that just arrived.
        var matches = candidates.filter { $0.text.localizedCaseInsensitiveContains(wanted) }
        for limit in [40, 28, 20, 12] where matches.isEmpty && wanted.count > limit {
            let head = String(wanted.prefix(limit))
            matches = candidates.filter { $0.text.localizedCaseInsensitiveContains(head) }
        }
        guard let target = matches.max(by: { $0.y < $1.y }) else {
            // Reacting to whatever happens to be on screen would put a heart on someone else's
            // message, so stop here instead.
            print("no bubble containing \"\(wanted.prefix(40))\" in any Messages window; is the thread open?")
            return 2
        }
        candidates = [target]
    }
    // Newest bubble sits lowest in the transcript.
    guard let target = candidates.last else {
        print("no bubbles on screen to react to")
        return 2
    }
    // Bring Messages forward before touching anything. When the app is in the background,
    // `AXShowMenu` on a transcript row answers with the *application* menu — About Messages,
    // Settings, Services — and every tapback then reads as "the menu on the row has no like".
    // The pointer click would also just activate the window instead of pressing the bubble.
    // Focus is the price of a tapback; there is no API for the reaction strip without it.
    let focused = focus(running, app)
    _ = perform(target.element, "AXScrollToVisible")
    let scope = transcript(in: app)
    guard let anchor = scope.flatMap({ row(for: target.element, in: $0) }) ?? menuTarget(for: target.element, app: app) else {
        print("no menu target for the bubble")
        return 2
    }
    var notes: [String] = []

    // Route 1, the quiet one: ask the row for its menu. Moves no pointer, steals no focus.
    if perform(anchor, "AXShowMenu") {
        usleep(320_000)
        if let entry = menuTapback(in: app, aliases: aliases) {
            if pick(entry) {
                print("reacted \(name) to \"\(target.text.prefix(60).replacingOccurrences(of: "\n", with: " "))\" via the row menu")
                return 0
            }
            notes.append("found \(name) in the menu but it would not take a click")
        } else if let menu = findMenu(in: app) {
            notes.append("the menu on the row has no \(name): \(menuTitles(menu))")
        } else {
            notes.append("no menu appeared for \(role(of: anchor))")
        }
        dismissMenus(in: app)
        usleep(250_000)
    } else {
        notes.append("AXShowMenu refused on \(role(of: anchor))")
    }

    // Route 2, the one a person uses: press and hold the bubble. What Messages raises is a
    // popover of buttons, not a menu, which is why a menu-only search never finds it.
    guard let point = center(of: anchor) else {
        print(notes.joined(separator: "; ") + "; the row has no geometry to click")
        return 2
    }
    pressAndHold(at: point)
    usleep(550_000)
    if let entry = tapbackEntry(in: app, aliases: aliases) ?? menuTapback(in: app, aliases: aliases) {
        let kind = role(of: entry)
        if pick(entry) {
            dismissMenus(in: app)
            print("reacted \(name) to \"\(target.text.prefix(60).replacingOccurrences(of: "\n", with: " "))\" via \(kind)")
            return 0
        }
        notes.append("a \(kind) named \(name) but would not take a click")
    } else {
        notes.append("nothing offering \(name) appeared when the row was pressed")
    }
    dismissMenus(in: app)
    if !focused {
        notes.append("Messages would not come forward, so its rows have no menus of their own")
    }
    print("\(notes.joined(separator: "; "))\n\(outlines(in: app))")
    return 2
}

/// Press the newest bubble, then walk a menu path and print what each step reveals.
///
/// `--drill "Tapback Details|Add Emoji as Tapback"` answers a question no doc can: is an
/// arbitrary emoji reachable, or only the six Apple ships. Every step is dumped, not assumed,
/// because the whole reason this helper works now is that the last one was written against a
/// picture of the menu rather than the menu itself.
func drill(path: [String]) -> Int32 {
    if !trusted() {
        print("not trusted: grant Accessibility, then retry")
        return 3
    }
    guard let (_, app) = messagesApplication() else { return 4 }
    guard let target = bubbles(in: app).last else {
        print("no bubbles on screen")
        return 2
    }
    _ = perform(target.element, "AXScrollToVisible")
    guard let anchor = (transcript(in: app).flatMap { row(for: target.element, in: $0) }) ?? menuTarget(for: target.element, app: app) else {
        print("no row for the newest bubble")
        return 2
    }
    print("newest bubble: \(target.text.prefix(60).replacingOccurrences(of: "\n", with: " "))")
    if !perform(anchor, "AXShowMenu") {
        print("AXShowMenu refused on \(role(of: anchor))")
        return 2
    }
    usleep(400_000)
    print("--- menu ---")
    print(outlines(in: app, depth: 8, maxLines: 200))
    for step in path {
        guard let hit = menuItem(app, titled: step) else {
            print("--- nothing titled \"\(step)\" in what is open ---")
            dismissMenus(in: app)
            return 2
        }
        print("--- picking \(step) [\(role(of: hit))] ---")
        if !pick(hit) {
            print("would not take a click")
            dismissMenus(in: app)
            return 2
        }
        usleep(500_000)
        print(outlines(in: app, depth: 8, maxLines: 240))
    }
    dismissMenus(in: app)
    return 0
}

/// The first open item whose title matches exactly, or contains the words in order.
func menuItem(_ app: AXUIElement, titled want: String) -> AXUIElement? {
    var fallback: AXUIElement?
    for menu in contextMenus(in: app) {
        _ = walk(menu) { element, _ in
            guard role(of: element) == "AXMenuItem" else { return true }
            let name = title(of: element)
            if name == want { fallback = element; return false }
            if fallback == nil && !name.isEmpty && name.localizedCaseInsensitiveContains(want) { fallback = element }
            return true
        }
        if fallback != nil { return fallback }
    }
    // A drill also lands on popovers, where the choices are buttons rather than menu items.
    _ = walk(app) { element, _ in
        guard ["AXButton", "AXImage", "AXCheckBox", "AXRadioButton"].contains(role(of: element)) else { return true }
        let name = [title(of: element), description(of: element), help(of: element)].joined(separator: " ")
        if name.localizedCaseInsensitiveContains(want) { fallback = element; return false }
        return true
    }
    return fallback
}

/// Press the newest bubble and report what appears, without clicking it. The outline is the
/// point: a terminal cannot see any of this, so the daemon has to look on the operator's behalf.
func reveal(name: String) -> Int32 {
    if !trusted() {
        print("not trusted: grant Accessibility, then retry")
        return 3
    }
    guard let (_, app) = messagesApplication() else { return 4 }
    guard let target = bubbles(in: app).last else {
        print("no bubbles on screen")
        return 2
    }
    print("newest bubble: \(target.text.prefix(60).replacingOccurrences(of: "\n", with: " "))")
    _ = perform(target.element, "AXScrollToVisible")
    let scope = transcript(in: app)
    guard let anchor = scope.flatMap({ row(for: target.element, in: $0) }) ?? menuTarget(for: target.element, app: app) else {
        print("no row for the newest bubble")
        return 2
    }
    print("row: \(role(of: anchor)) \(identifier(of: anchor)) [\(actions(of: anchor).joined(separator: ","))]")
    if perform(anchor, "AXShowMenu") {
        usleep(400_000)
        print("--- after AXShowMenu ---")
        print(outlines(in: app, depth: 8, maxLines: 200))
        dismissMenus(in: app)
        usleep(250_000)
    } else {
        print("--- AXShowMenu refused on \(role(of: anchor)) ---")
    }
    if let point = center(of: anchor) {
        print("--- pressing at \(Int(point.x)),\(Int(point.y)) ---")
        pressAndHold(at: point)
        usleep(600_000)
        print(outlines(in: app, depth: 8, maxLines: 200))
        if let entry = tapbackEntry(in: app, aliases: tapbackNames[name.lowercased()] ?? []) {
            print("would pick: \(role(of: entry)) \(label(of: entry).prefix(40))")
        } else {
            print("nothing matched \(name) after the press either")
        }
        dismissMenus(in: app)
    } else {
        print("the row has no geometry to click")
    }
    return 0
}

// -- argument parsing -----------------------------------------------------

var arguments = Array(CommandLine.arguments.dropFirst())
func value(for flag: String) -> String? {
    guard let index = arguments.firstIndex(of: flag), index + 1 < arguments.count else { return nil }
    return arguments[index + 1]
}

if arguments.contains("--prompt") { exit(promptTrust()) }
if arguments.contains("--typing") {
    let count = Int(value(for: "--pulses") ?? "5") ?? 5
    exit(typingHint(pulses: count))
}
if arguments.contains("--probe") { exit(probe()) }
if arguments.contains("--list") { exit(list()) }
if arguments.contains("--tree") { exit(tree()) }
if arguments.contains("--reveal") { exit(reveal(name: value(for: "--reveal") ?? "like")) }
if let path = value(for: "--drill") {
    exit(drill(path: path.split(separator: "|").map { String($0).trimmingCharacters(in: .whitespaces) }))
}

if let name = value(for: "--tapback") {
    exit(react(name: name, needle: value(for: "--match")))
}

print("""
usage: ibreact --probe | --list | --tree
       ibreact --prompt                         show the Accessibility grant dialog
       ibreact --typing                         type a space into the composer and delete it
       ibreact --reveal <like>                   press the newest bubble and print what appears
       ibreact --drill "A|B"                     press, then open each menu item and print it
       ibreact --tapback <love|like|dislike|laugh|emphasize|question> [--match <text>]
""")
exit(5)
