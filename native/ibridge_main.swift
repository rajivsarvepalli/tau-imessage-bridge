// ibridge — the bundle's entry point.
//
// This has to be a compiled binary. When the LaunchAgent's program was a shell script,
// LaunchServices could not resolve the enclosing .app, so macOS attributed every permission
// check to whatever interpreter ran the bridge: no entry appeared in Full Disk Access, and
// chat.db reads failed with "Operation not permitted" and no way to fix it.
//
// It reads the install location from Resources/bridge-root.txt rather than baking it in, so
// moving the checkout never changes this binary's code signature and never costs a grant.
//
// usage: ibridge [subcommand …]        no subcommand runs the daemon

import Foundation

func fail(_ message: String, _ status: Int32 = 78) -> Never {
    FileHandle.standardError.write(("iMessage Bridge: " + message + "\n").data(using: .utf8)!)
    exit(status)
}

let root: String
if let url = Bundle.main.url(forResource: "bridge-root", withExtension: "txt"),
   let text = try? String(contentsOf: url, encoding: .utf8) {
    root = text.trimmingCharacters(in: .whitespacesAndNewlines)
} else {
    root = ""
}
guard !root.isEmpty, FileManager.default.fileExists(atPath: root) else {
    fail("missing or stale Contents/Resources/bridge-root.txt; re-run scripts/install.sh")
}

let home = ProcessInfo.processInfo.environment["HOME"] ?? NSHomeDirectory()
// The agent CLI is looked up on PATH by the bridge itself. launchd hands over a bare PATH, so
// the usual private install locations go first.
setenv("PATH", "\(home)/.tau/bin:\(home)/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin", 1)
setenv("IBRIDGE_BUNDLED", "1", 1)
_ = FileManager.default.changeCurrentDirectoryPath(root)

var arguments = Array(CommandLine.arguments.dropFirst())
if arguments.isEmpty { arguments = ["run"] }

// Where the built `bridge` binary is. install.sh copies it into bin/; a checkout that has never
// been installed still runs from cargo's target directory, which keeps `ibridge` usable for
// testing an install without a reinstall.
let candidates: [String] = [
    ProcessInfo.processInfo.environment["IBRIDGE_BIN"] ?? "",
    "\(root)/bin/bridge",
    "\(root)/target/release/bridge",
    "\(root)/target/debug/bridge",
].filter { !$0.isEmpty }

guard let binary = candidates.first(where: { FileManager.default.isExecutableFile(atPath: $0) }) else {
    fail("no bridge binary found. Looked in: \(candidates.joined(separator: ", "))")
}

var argv: [UnsafeMutablePointer<CChar>?] = [strdup(binary)]
for argument in arguments { argv.append(strdup(argument)) }
argv.append(nil)

execv(binary, &argv)
fail("could not start \(binary): \(String(cString: strerror(errno)))", 71)
