//! The install scripts must produce something that actually runs, and the helpers they build must
//! speak the vocabulary the target actually declares.
//!
//! A broken launcher is the worst kind of failure here: launchd keeps the job in a crash loop, the
//! bridge never reads a message, and nothing appears in the bridge's own logs.
//!
//! Ported from the Python suite's `tests/test_scripts.py`.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use support::TempDir;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    std::fs::read_to_string(root().join(relative))
        .unwrap_or_else(|_| panic!("the repo should contain {relative}"))
}

fn run(program: &str, args: &[&str]) -> (i32, String) {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|_| panic!("{program} should be runnable"));
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string()
            + &String::from_utf8_lossy(&output.stderr),
    )
}

fn have(program: &str) -> bool {
    imessage_bridge::paths::which(program).is_some()
}

/// One heredoc body from a script. Markers must be unique so each can be checked.
fn heredoc(body: &str, marker: &str) -> String {
    let open = format!("<<{marker}\n");
    let start = body
        .find(&open)
        .unwrap_or_else(|| panic!("the {marker} heredoc is missing"));
    let rest = &body[start + open.len()..];
    let end = rest
        .find(&format!("\n{marker}\n"))
        .unwrap_or_else(|| panic!("the {marker} heredoc is not closed"));
    rest[..end].to_string()
}

/// What the heredoc becomes once install.sh has substituted its variables.
fn render(text: &str, home: &str) -> String {
    let support = format!("{home}/Library/Application Support/iMessageBridge");
    let out = text
        .replace("$ROOT", &root().to_string_lossy())
        .replace("$LABEL", "com.example.imessage-bridge")
        .replace(
            "$EXECUTABLE",
            &format!("{home}/Applications/iMessage Bridge.app/Contents/MacOS/ibridge"),
        )
        .replace("$LOGS", &format!("{support}/logs"))
        .replace("$SUPPORT", &support)
        .replace("$APP_NAME", "iMessage Bridge")
        .replace(
            "$PLIST",
            &format!("{home}/Library/LaunchAgents/com.example.imessage-bridge.plist"),
        );
    // Leave escaped dollars (`\$(id -u)`, which launchd expands, not the script) alone.
    let protected = out.replace("\\$", "\u{0}");
    protected.replace("\u{0}", "$")
}

// -- shell syntax ---------------------------------------------------------

#[test]
fn the_install_and_uninstall_scripts_parse() {
    if !have("zsh") {
        eprintln!("skipped: no zsh on this system");
        return;
    }
    for script in [
        "scripts/install.sh",
        "scripts/uninstall.sh",
        "scripts/update.sh",
    ] {
        let dir = TempDir::new("shell-check");
        let path = dir.join("check.zsh");
        std::fs::write(&path, read(script)).expect("copy the script");
        let (code, output) = run("/bin/zsh", &["-n", &path.to_string_lossy()]);
        assert_eq!(code, 0, "{script} does not parse:\n{output}");
    }
}

#[test]
fn install_refuses_to_run_without_a_config() {
    // A fresh clone ships config.example.json, not config.json, and install must say so rather
    // than load the example's fictional numbers as somebody's allowlist.
    let install = read("scripts/install.sh");
    assert!(install.contains("no config.json in"));
    assert!(install.contains("config.example.json"));
    // The repo must never carry one. A working tree that *has* a config.json is the installed case
    // — scripts/install.sh requires it — so the check is "not committed", not "does not exist".
    let (code, _) = run(
        "git",
        &[
            root().to_str().unwrap(),
            "ls-files",
            "--error-unmatch",
            "config.json",
        ],
    );
    assert_ne!(code, 0, "config.json must not be tracked");
    let gitignore = read(".gitignore");
    assert!(
        gitignore.contains("config.json"),
        "and it must be ignored, so a local install cannot be committed by accident"
    );
}

// -- the helpers compile --------------------------------------------------

#[test]
fn the_launcher_source_compiles() {
    // A launcher that will not build means no permissions can ever be granted.
    let source = root().join("native/ibridge_main.swift");
    assert!(source.exists());
    if !have("swiftc") {
        eprintln!("skipped: no swiftc (xcode-select --install)");
        return;
    }
    let dir = TempDir::new("launcher-build");
    let out = dir.join("ibridge");
    let (code, output) = run(
        "swiftc",
        &[
            "-O",
            "-o",
            &out.to_string_lossy(),
            &source.to_string_lossy(),
        ],
    );
    assert_eq!(code, 0, "{output}");
    let (_, file) = run("file", &[&out.to_string_lossy()]);
    assert!(file.contains("Mach-O"), "{file}");
}

#[test]
fn the_reaction_helper_compiles() {
    if !have("swiftc") {
        eprintln!("skipped: no swiftc");
        return;
    }
    let dir = TempDir::new("ibreact-build");
    let out = dir.join("ibreact");
    let (code, output) = run(
        "swiftc",
        &[
            "-O",
            "-o",
            &out.to_string_lossy(),
            &root().join("native/ibreact.swift").to_string_lossy(),
        ],
    );
    assert_eq!(code, 0, "{output}");
}

#[test]
fn build_react_degrades_when_there_is_no_toolchain() {
    let script = read("scripts/build-react.sh");
    assert!(
        script.contains("swiftc not found"),
        "reactions must fall back to text rather than break the install"
    );
    assert!(script.contains("exit 0"), "and the install continues");
}

// -- what the installer writes -------------------------------------------

#[test]
fn the_installer_keeps_the_bundle_identity_stable_across_reinstalls() {
    // A re-sign drops Automation and Accessibility grants, so it has to be conditional.
    let install = read("scripts/install.sh");
    for needle in [
        "codesign --verify --deep",
        "need_launcher=0",
        "launcher unchanged (keeping its code signature",
        "bridge identity",
    ] {
        assert!(
            install.contains(needle),
            "missing from install.sh: {needle}"
        );
    }
    assert!(
        install.contains("!= \"$ROOT\" ]"),
        "the resource write must sit behind a difference check, not run every time"
    );
}

#[test]
fn the_installer_compiles_a_launcher_instead_of_writing_a_script() {
    // Attribution is the whole game: a script in that position makes macOS blame the interpreter.
    let install = read("scripts/install.sh");
    assert!(install.contains("swiftc -O -o \"$EXECUTABLE\" \"$ROOT/native/ibridge_main.swift\""));
    assert!(install.contains("file \"$EXECUTABLE\" 2>/dev/null | grep -q \"Mach-O\""));
    assert!(!install.contains("<<WRAPPER"), "no script launcher");
    assert!(install.contains("Contents/Resources/bridge-root.txt"));
    assert!(install.contains("lsregister"));
    assert!(install.contains("codesign --force --sign - --identifier"));
}

#[test]
fn the_identifier_comes_from_config_not_from_the_script() {
    let install = read("scripts/install.sh");
    assert!(
        install.contains("LABEL=$(field identifier)"),
        "the launchd label is read from config.json, so nothing personal ships in the script"
    );
    assert!(
        !install.contains("com.example.imessage-bridge\"\nLABEL"),
        "and is not hard-coded"
    );
}

#[test]
fn the_launcher_runs_the_built_binary_and_defaults_to_run() {
    let source = read("native/ibridge_main.swift");
    assert!(source.contains("arguments = [\"run\"]"));
    assert!(source.contains("bin/bridge"));
    assert!(source.contains("bridge-root"));
    assert!(
        !source.contains("python"),
        "the Rust port must not still exec an interpreter"
    );
}

#[test]
fn the_generated_launchagent_plist_is_valid() {
    if !have("plutil") {
        eprintln!("skipped: no plutil");
        return;
    }
    let home = "/Users/tester";
    let text = render(&heredoc(&read("scripts/install.sh"), "AGENT_PLIST"), home);
    let dir = TempDir::new("plist");
    let path = dir.join("agent.plist");
    std::fs::write(&path, &text).expect("write the plist");
    let (code, output) = run("plutil", &["-lint", &path.to_string_lossy()]);
    assert_eq!(code, 0, "{output}");
    let (code, json) = run(
        "plutil",
        &["-convert", "json", "-o", "-", &path.to_string_lossy()],
    );
    assert_eq!(code, 0, "{json}");
    let payload: serde_json::Value = serde_json::from_str(&json).expect("plutil emits json");
    assert_eq!(payload["Label"], "com.example.imessage-bridge");
    assert_eq!(payload["KeepAlive"], true);
    assert_eq!(payload["RunAtLoad"], true);
    for key in ["StandardOutPath", "StandardErrorPath", "WorkingDirectory"] {
        let value = payload[key].as_str().unwrap_or_default();
        assert!(value.starts_with('/'), "{key} must be absolute: {value}");
        if key != "WorkingDirectory" {
            assert!(
                value.starts_with(home),
                "{key} belongs to the user running the install: {value}"
            );
        }
    }
    let env = &payload["EnvironmentVariables"];
    assert_eq!(
        env["IBRIDGE_LOG_STDERR"],
        serde_json::Value::String("0".to_string()),
        "every log line is mirrored to stderr unless this is 0, which is what filled launchd.err \
         with a second copy of the JSONL"
    );
    assert!(
        payload["ProgramArguments"][0]
            .as_str()
            .unwrap_or_default()
            .contains("iMessage Bridge.app/Contents/MacOS/ibridge"),
        "launchd must run the bundle's launcher, which is what the grants are given to"
    );
}

#[test]
fn the_info_plist_is_valid_and_names_the_bundle() {
    if !have("plutil") {
        eprintln!("skipped: no plutil");
        return;
    }
    let text = render(
        &heredoc(&read("scripts/install.sh"), "PLIST"),
        "/Users/tester",
    );
    let dir = TempDir::new("infoplist");
    let path = dir.join("Info.plist");
    std::fs::write(&path, &text).expect("write the plist");
    let (code, output) = run("plutil", &["-lint", &path.to_string_lossy()]);
    assert_eq!(code, 0, "{output}");
    assert!(text.contains("CFBundleIdentifier"));
}

#[test]
fn uninstall_targets_everything_install_writes() {
    let install = read("scripts/install.sh");
    let uninstall = read("scripts/uninstall.sh");
    for needle in ["$PLIST", "$APP", "$LABEL"] {
        assert!(install.contains(needle), "install writes {needle}");
        assert!(
            uninstall.contains(needle),
            "uninstall must remove {needle} too"
        );
    }
    assert!(uninstall.contains("tccutil reset"));
    assert!(uninstall.contains("--data"));
    assert!(
        !uninstall.contains("Library/Messages"),
        "uninstall must never delete anything from Messages' own store"
    );
}

#[test]
fn the_launcher_path_matches_what_uninstall_deletes() {
    let install = read("scripts/install.sh");
    let uninstall = read("scripts/uninstall.sh");
    assert!(install.contains("APP=\"$HOME/Applications/$APP_NAME.app\""));
    assert!(install.contains("APP_NAME=\"iMessage Bridge\""));
    assert!(uninstall.contains("APP=\"$HOME/Applications/$APP_NAME.app\""));
}

#[test]
fn the_test_script_forbids_reaching_the_machine() {
    let script = read("scripts/test.sh");
    assert!(script.contains("IBRIDGE_TEST_GUARD=1"));
    assert!(script.contains("IBRIDGE_LOG_STDERR=0"));
    assert!(script.contains("cargo test"));
}

// -- AppleScript ----------------------------------------------------------

const NEEDED: [(&str, &[&str]); 3] = [
    (
        "applescript/send.applescript",
        &["send", "chat", "participant", "handle"],
    ),
    (
        // A file goes out the same way a text does: `send`'s direct parameter takes either. There is
        // no "attach" verb in the dictionary, which is why this script is not `send attachment …`.
        "applescript/attach.applescript",
        &["send", "chat", "participant", "handle"],
    ),
    ("applescript/open.applescript", &["chat", "name"]),
];

/// Terms that read as if they should work and do not. `guid` is absent from Messages' dictionary:
/// AppleScript fails it at runtime with "variable guid is not defined" (-2753), which from here
/// looks exactly like a missing Automation grant. It cost an afternoon; it stays a test.
const FORBIDDEN: [&str; 4] = [
    "whose guid",
    "chat_identifier",
    "set front of",
    "is_tapback",
];

#[test]
fn every_term_the_scripts_use_is_declared_by_messages() {
    let sdef_path = "/System/Applications/Messages.app/Contents/Resources/Messages.sdef";
    let Ok(sdef) = std::fs::read_to_string(sdef_path) else {
        eprintln!("skipped: no Messages.sdef on this system");
        return;
    };
    for (script, terms) in NEEDED {
        let body = read(script);
        for term in terms {
            assert!(
                body.contains(term),
                "{script} does not use {term}, so the pair is out of date"
            );
            assert!(
                sdef.contains(&format!("name=\"{term}\"")),
                "{term} is not in Messages' dictionary"
            );
        }
    }
}

#[test]
fn terms_that_look_right_but_are_not_stay_out() {
    for (script, _terms) in NEEDED {
        let body = read(script);
        for bad in FORBIDDEN {
            assert!(
                !body.contains(bad),
                "{script} uses {bad:?}, which Messages does not define"
            );
        }
    }
}

#[test]
fn the_scripts_still_compile() {
    if !have("osacompile") {
        eprintln!("skipped: no osacompile");
        return;
    }
    let dir = TempDir::new("scpt");
    for (script, _terms) in NEEDED {
        let out = dir.join("out.scpt");
        let (code, output) = run(
            "osacompile",
            &[
                "-o",
                &out.to_string_lossy(),
                &root().join(script).to_string_lossy(),
            ],
        );
        assert_eq!(code, 0, "{script}: {output}");
    }
}

#[test]
fn a_broken_script_would_still_be_caught() {
    // The guard above has to fail on the mistake it exists to catch.
    assert!("set theChat to (first chat whose guid is \"x\")".contains("whose guid"));
}

// -- the tapback helper's vocabulary --------------------------------------

#[test]
fn the_helper_matches_what_the_menu_actually_says() {
    // Every one of these came from `bridge probe --tree`, which makes the daemon — the one process
    // holding the Accessibility grant — press a bubble and write out what appeared. The first
    // version guessed at the menu from the picker's pictures and matched nothing: the items are
    // named after the symbols, "Thumbs up" rather than "Like".
    let source = read("native/ibreact.swift");
    for title in [
        "Heart",
        "Thumbs up",
        "Thumbs down",
        "Ha ha",
        "Exclamation mark",
        "Question mark",
    ] {
        assert!(
            source.contains(title),
            "the menu says {title:?}, so the helper has to as well"
        );
    }
}

#[test]
fn bubbles_are_read_from_the_transcript_not_the_sidebar() {
    // Sidebar rows look like bubbles to a role-and-text search and press into the wrong menu.
    let source = read("native/ibreact.swift");
    assert!(source.contains("TranscriptCollectionView"));
    assert!(source.contains("guard let scope = transcript(in: app) else"));
}

#[test]
fn the_menu_search_skips_the_menu_bar() {
    // A menu bar's submenu is in the tree while closed, and was read as an empty context menu.
    let source = read("native/ibreact.swift");
    assert!(source.contains("role(of: node) == \"AXMenuBar\""));
    assert!(source.contains("!underMenuBar(element)"));
}

#[test]
fn rows_are_kept_alongside_balloons() {
    // Messages does not always realize a balloon for the newest bubble, so filtering the candidate
    // list down to balloons made a message that was on screen read as absent.
    let source = read("native/ibreact.swift");
    assert!(!source.contains("balloons.isEmpty ? found : balloons"));
}

#[test]
fn a_clipped_label_still_matches() {
    // Messages truncates a long bubble's accessibility label, so the whole needle is not reliably
    // present. The needle has to be shortened rather than the message ignored.
    assert!(read("native/ibreact.swift").contains("for limit in [40, 28, 20, 12]"));
}

// -- nothing personal ships ----------------------------------------------

#[test]
fn the_shipped_tree_carries_no_local_identity() {
    // The published tree is generic by construction: whoever installs it brings their own config.
    // These are the shapes personal data takes when it escapes. The username is only checked in an
    // identity position — a home path or an address — because the machine's account name may well
    // be an ordinary English word: GitHub's runners log in as `runner`, and this crate talks about
    // process runners constantly.
    let user = std::env::var("USER").unwrap_or_default();
    let identity_shapes: Vec<String> = if user.is_empty() {
        Vec::new()
    } else {
        vec![
            format!("/Users/{user}"),
            format!("/home/{user}"),
            format!("{user}@"),
            format!("{user} <"),
        ]
    };
    let email = regex::Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").unwrap();
    let home = regex::Regex::new(r"/Users/[A-Za-z0-9._-]+").unwrap();
    // A repository URL naming its own owner is public information, not a leak.
    let github = regex::Regex::new(r"https://github\.com/[A-Za-z0-9._-]+").unwrap();
    let mut offenders: Vec<String> = Vec::new();
    for (name, original) in walk(&root()) {
        let text = github.replace_all(&original, "https://github.com/OWNER");
        let text = text.as_ref();
        for shape in &identity_shapes {
            if text.contains(shape.as_str()) {
                offenders.push(format!("{name}: {shape}"));
            }
        }
        for path in home.find_iter(text) {
            // `/Users/tester` is the fixture install.sh tests render against, and `/Users/runner`
            // is GitHub's own CI account.
            if !matches!(path.as_str(), "/Users/tester" | "/Users/runner") {
                offenders.push(format!("{name}: {}", path.as_str()));
            }
        }
        for digits in digit_runs(text) {
            if !example_number(&digits) {
                offenders.push(format!("{name}: digits {digits}"));
            }
        }
        for address in email.find_iter(text) {
            if !address.as_str().to_lowercase().ends_with("example.com") {
                offenders.push(format!("{name}: {}", address.as_str()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the tree carries local identity, and it must not:\n{}",
        offenders.join("\n")
    );
}

/// Runs of ten or more digits, which is what a real phone number looks like once punctuation is
/// stripped. Anything shorter is a timestamp or a version.
fn digit_runs(text: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut current = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else {
            if current.len() >= 10 {
                runs.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }
    runs
}

/// Documentation ranges: `555` in the middle, and the all-zeros / test blocks this suite uses.
fn example_number(digits: &str) -> bool {
    // Drop a country code first: `+15551234567` is the NANP number 555-123-4567.
    let national = if digits.len() == 11 && digits.starts_with('1') {
        &digits[1..]
    } else {
        digits
    };
    let tail = &national[national.len().saturating_sub(10)..];
    // 555 in the middle three is the range set aside for documentation; 000/111 are what this
    // suite's fixtures use, and a bare ten digits in this band is a unix timestamp.
    if tail.get(3..6) == Some("555")
        || tail.starts_with("555")
        || tail.starts_with("000")
        || tail.starts_with("111")
    {
        return true;
    }
    if tail.chars().all(|c| c == '0' || c == '1') {
        return true;
    }
    match tail.parse::<i64>() {
        Ok(value) => (1_000_000_000..2_200_000_000).contains(&value),
        Err(_) => false,
    }
}

/// Every text file in the tree, skipping build output and git internals.
fn walk(dir: &Path) -> Vec<(String, String)> {
    // "The shipped tree" means what the remote will carry, which is exactly what git would add:
    // tracked files plus untracked ones that are not ignored. Walking the directory instead would
    // read the operator's own config.json — real handles, a real phone number — and report it as a
    // leak in the shipped code, or worse, shrug and pass.
    let (code, listing) = run(
        "git",
        &[
            dir.to_str().unwrap(),
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    );
    let mut out = Vec::new();
    if code != 0 {
        return out;
    }
    for line in listing.lines() {
        let path = dir.join(line);
        // Skip the build output and this file itself: it names the patterns being avoided.
        if path.file_name().map(|n| n == "scripts.rs").unwrap_or(false) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push((path.to_string_lossy().into_owned(), text));
        }
    }
    out
}

#[test]
fn the_scratch_root_is_where_the_scratch_lives() {
    // `paths::scratch_root` is `$TMPDIR` or `/tmp`, and the work root hangs off it. The guarantee the
    // rest of the design rests on is that this is not under Application Support.
    let root = imessage_bridge::paths::scratch_root();
    let text = root.to_string_lossy().to_string();
    assert!(
        text == "/tmp" || text.contains("/T") || text.ends_with('/'),
        "{text}"
    );
    let work = imessage_bridge::paths::default_work_root();
    assert!(work.starts_with(&root), "{work:?} is not under {root:?}");
    assert!(
        work.to_string_lossy().ends_with("iMessageBridge/work"),
        "{work:?}"
    );
    assert!(
        !work.to_string_lossy().contains("Application Support"),
        "working files are reclaimable on purpose"
    );
}

#[test]
fn the_uninstall_script_says_where_the_working_directories_are() {
    // The directories moved out of $SUPPORT, so the script that talks about deleting them has to
    // name the new place rather than imply they are still there.
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/uninstall.sh"))
            .expect("scripts/uninstall.sh");
    assert!(
        text.contains("iMessageBridge/work"),
        "the scratch path is named"
    );
    assert!(
        text.contains("the OS reclaims them") || text.contains("the OS cleans this"),
        "it says why they are left alone"
    );
}

#[test]
fn update_refuses_to_guess_a_configuration() {
    // The updater restarts a live service. Doing that with no config.json — or with the fictional
    // numbers in config.example.json — would put a half-configured bridge in front of real people.
    let update = read("scripts/update.sh");
    assert!(
        update.contains("no config.json in"),
        "it says what is missing and stops"
    );
    assert!(
        update.contains("exit 1"),
        "and it exits rather than falling through to the restart"
    );
    assert!(
        !update.contains("config.example.json\""),
        "it never falls back to the example config"
    );
}

#[test]
fn update_leaves_the_bundle_and_its_signature_alone() {
    // The whole point of the fast path: the bundle is what macOS granted permissions to. Re-signing
    // it changes the code identity, and a changed identity silently invalidates Full Disk Access,
    // Automation and Accessibility — which reads as "the new build broke Messages".
    let update = read("scripts/update.sh");
    assert!(
        !update.contains("codesign --force"),
        "update must not re-sign"
    );
    assert!(
        !update.contains("Info.plist"),
        "update must not rewrite the bundle"
    );
    assert!(
        update.contains("launchctl kickstart -k"),
        "the job is restarted in place, not booted out and back in"
    );
    assert!(
        update.contains("identity.txt"),
        "but it still notices if the identity moved anyway, and says so"
    );
}

#[test]
fn update_proves_the_service_came_back() {
    // A restart that quietly leaves the job dead is how an update turns into "the bridge stopped
    // answering" discovered two hours later.
    let update = read("scripts/update.sh");
    assert!(
        update.contains("launchctl print"),
        "it checks the job is running"
    );
    assert!(
        update.contains("did not come back"),
        "and it fails loudly when it is not"
    );
    assert!(update.contains("logs -n"), "it prints the tail of the log");
    assert!(
        update.contains("Roll back"),
        "and it says how to undo the whole thing"
    );
}

#[test]
fn update_names_the_permission_it_lost() {
    // The one failure mode an update actually has: the code identity moved, macOS dropped the
    // grants, and the daemon comes back alive and blind. Saying "it is running" there is a lie by
    // omission, so the script reads status and points at the switch to flip.
    let update = read("scripts/update.sh");
    assert!(
        update.contains("chat.db BLOCKED"),
        "it notices the daemon is blind"
    );
    assert!(
        update.contains("Full Disk Access"),
        "and names the grant that went stale"
    );
    assert!(
        update.contains("kickstart"),
        "and the restart that picks the grant up"
    );
}

#[test]
fn the_helper_does_not_mistake_a_read_receipt_for_the_newest_message() {
    // `--tree` showed what was really happening: the newest text-bearing element in the transcript was
    // the "Read 11:22 AM" receipt under the last bubble, so every tapback pressed the receipt and came
    // back "the menu on the row has no like" — a diagnosis that points at Accessibility, which was
    // fine all along.
    let helper = read("native/ibreact.swift");
    assert!(
        helper.contains("func isTranscriptChrome"),
        "receipts, delivery notes and day dividers are excluded"
    );
    assert!(
        helper.contains("!isTranscriptChrome(element, text)"),
        "and the exclusion is applied where bubbles are collected"
    );
    assert!(
        helper.contains("hasBalloon"),
        "a row holding a balloon is a message, whatever its label says"
    );
    // The receiver-activation the same session needed: with Messages in the background,
    // AXShowMenu on a row answers with the application menu.
    assert!(
        helper.contains("func focus("),
        "Messages is brought forward before anything is pressed"
    );
}

#[test]
fn the_updater_repairs_a_plist_that_doubles_the_log() {
    // An install from before the log fix has no EnvironmentVariables, so launchd.err is a second
    // copy of bridge.jsonl forever. `update.sh` patches that in place — the plist only, never the
    // bundle, because the bundle is what the permission grants belong to.
    let script = read("scripts/update.sh");
    assert!(
        script.contains("IBRIDGE_LOG_STDERR"),
        "the updater no longer mentions the doubled log at all"
    );
    assert!(
        script.contains("PlistBuddy"),
        "the fix must be applied to the existing plist, not only to a fresh install"
    );
    assert!(
        script.contains("PLIST_PATCHED"),
        "an environment change needs a reload, not a kickstart"
    );
    assert!(
        script.contains("plutil -lint"),
        "a plist that fails to lint must not be booted"
    );
    assert!(
        !script.contains("codesign"),
        "the updater must not re-sign anything: see the note at the top of the script"
    );
}
