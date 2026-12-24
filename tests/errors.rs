//! What smd says when it cannot start.

use std::process::{Command, Stdio};

/// What smd prints to stderr, and its exit code, for `args`.
fn stderr(args: &[&str]) -> (String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_smd"))
        .args(args)
        // Not the config of whoever runs the tests.
        .env("XDG_CONFIG_HOME", env!("CARGO_TARGET_TMPDIR"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (String::from_utf8(out.stderr).unwrap(), out.status.code())
}

/// A file's name can hold control characters, and `smd *.md` passes on
/// whatever names are there.
#[test]
fn control_characters_in_a_file_name_are_not_printed() {
    let name = "no\x1b]52;c;QUFB\x07\u{9d}such\u{9c}.md";
    let (missing, code) = stderr(&[name]);
    assert!(
        missing.starts_with("smd: no]52;c;QUFBsuch.md: "),
        "{missing:?}"
    );
    assert_eq!(code, Some(1));
    let (extra, code) = stderr(&["a.md", name]);
    let first = "error: unexpected argument 'no]52;c;QUFBsuch.md' found\n";
    assert!(extra.starts_with(first), "{extra:?}");
    assert_eq!(code, Some(2));
    for message in [missing, extra] {
        let raw = |c: char| c.is_control() && c != '\n';
        assert!(!message.contains(raw), "{message:?}");
    }
}
