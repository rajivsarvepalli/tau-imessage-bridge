//! The README as an artifact: it is the interface a person reads at 2am, so it is checked like code.

use std::path::PathBuf;

fn readme() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("README.md")
}

#[test]
fn the_config_table_documents_the_keys_that_exist() {
    // The table is the only place most people read the config, and it has drifted before: rows went
    // missing because an edit anchored on a line that was no longer there. So the keys the code
    // actually parses are asserted to appear here.
    let text = std::fs::read_to_string(readme()).expect("README.md");
    let table = text
        .split_once("## Configuration")
        .map(|(_, rest)| rest)
        .unwrap_or(&text);
    for key in [
        "`task.concurrency`",
        "`task.update_minutes`",
        "`task.max_scheduled`",
        "`task.stop_words`",
        "`groups`",
        "`approvals.enabled`",
        "`approvals.grant`",
        "`approvals.expire_seconds`",
        "`approvals.max_open`",
        "`limits.min_seconds_between_turns`",
        "`limits.max_replies_per_hour`",
        "`limits.takeover_pause_minutes`",
    ] {
        assert!(
            table.contains(key),
            "the config table lost the row for {key}"
        );
    }
}

#[test]
fn every_table_row_is_one_line() {
    // A row that lost its newline reads as one row with an odd number of cells, which is how the
    // missing `limits.takeover_pause_minutes` documentation went unnoticed: the text was there, and
    // nothing rendered it.
    let text = std::fs::read_to_string(readme()).expect("README.md");
    for line in text.lines().filter(|line| line.starts_with("| `")) {
        assert!(!line.contains("||"), "two rows joined on one line: {line}");
        assert!(
            line.trim_end().ends_with('|'),
            "row does not end in a pipe: {line}"
        );
    }
}

#[test]
fn the_approvals_section_shows_the_form_the_parser_accepts() {
    // The README teaches `ASK bash | why` to the people configuring the thing that reads it. If the
    // marker or the separator changes in code and not here, the docs tell operators to write a line
    // the bridge will ignore.
    let text = std::fs::read_to_string(readme()).expect("README.md");
    assert!(
        text.contains("ASK bash | "),
        "the README's ask example drifted from `ASK <tools> | <why>`"
    );
    assert!(
        text.contains("Reply ok 4f2a1b"),
        "the README lost the reply grammar"
    );
    assert!(
        text.contains("One approval widens one turn"),
        "the README lost the rule that matters most here"
    );
}
