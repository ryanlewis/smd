//! Colours for code blocks, picked by the fence's language. Tokens get the
//! terminal's own ANSI colours rather than a theme's, so they suit its dark or
//! light background. The syntaxes load on a thread at start-up; until they
//! are ready, code is drawn plain.

use std::sync::{LazyLock, OnceLock};
use std::thread;

use ratatui::style::{Color, Modifier, Style};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();

/// Start loading the syntaxes on another thread.
pub fn load_in_background() {
    thread::spawn(syntax_set);
}

/// The syntaxes, once they have loaded.
pub fn ready() -> Option<&'static SyntaxSet> {
    #[cfg(test)]
    if let Some(coloured) = crate::fuzz::coloured() {
        return coloured.then(syntax_set);
    }
    SYNTAXES.get()
}

/// The syntaxes, loading them here if no one has yet.
pub fn syntax_set() -> &'static SyntaxSet {
    SYNTAXES.get_or_init(two_face::syntax::extra_newlines)
}

/// Syntaxes in the set, each with common names for its language, or for one
/// close to it, that the set does not know. Left out, as the nearest syntax
/// colours them wrongly: `console` and other sessions, where a quote mark in
/// the output starts a string, and `assembly`, which is often not x86.
/// PowerShell has no syntax near it.
///
/// The SQL syntax reads a backslash before a quote as an escape, as MySQL
/// does, so in the other dialects a string that ends in a backslash runs on.
/// A `sql` block does the same, and such strings are rare.
const ALIASES: &[(&str, &[&str])] = &[
    ("Apache Conf", &["apache", "apacheconf"]),
    ("Batch File", &["batch", "dosbatch"]),
    (
        "Bourne Again Shell (bash)",
        &["shell", "shellscript", "shell-script", "ksh"],
    ),
    ("C#", &["csharp", "c-sharp"]),
    ("C++", &["cplusplus", "arduino", "ino", "cuda"]),
    ("Clojure", &["clojurescript"]),
    ("Dockerfile", &["docker", "containerfile"]),
    ("F#", &["fsharp", "f-sharp"]),
    ("Fortran (Modern)", &["fortran"]),
    ("GDScript (Godot Engine)", &["gdscript"]),
    ("GLSL", &["hlsl"]),
    ("Git Ignore", &["dockerignore", "npmignore"]),
    ("Go", &["golang"]),
    ("Graphviz (DOT)", &["graphviz"]),
    ("HTML", &["handlebars", "hbs", "mustache"]),
    ("HTML (EEx)", &["eex", "heex"]),
    (
        "HTML (Jinja2)",
        &["django", "htmldjango", "liquid", "njk", "nunjucks"],
    ),
    ("INI", &["dosini", "editorconfig", "systemd"]),
    ("JSON", &["jsonc", "jsonl", "ndjson", "jsonld", "geojson"]),
    // JSON5 has single quotes and bare keys, which the JSON syntax does not.
    ("JavaScript", &["mjs", "cjs", "node", "json5"]),
    (
        "Lisp",
        &["elisp", "emacs-lisp", "common-lisp", "commonlisp", "scheme"],
    ),
    ("Markdown", &["mdx"]),
    ("Objective-C", &["objc", "obj-c", "objectivec"]),
    ("Objective-C++", &["objcpp", "objc++", "objective-cpp"]),
    ("Pascal", &["delphi"]),
    (
        "Python",
        &["python3", "python2", "py2", "ipython", "cython", "starlark"],
    ),
    ("Regular Expression", &["regex", "regexp"]),
    ("SCSS", &["postcss"]),
    (
        "SQL",
        &[
            "postgresql",
            "postgres",
            "pgsql",
            "plpgsql",
            "plsql",
            "mysql",
            "mariadb",
            "sqlite",
            "tsql",
        ],
    ),
    ("SSH Config", &["ssh-config", "sshconfig"]),
    // The JavaScript syntax reads the text between tags as code.
    ("TypeScriptReact", &["jsx", "javascriptreact"]),
    ("VimL", &["vimscript"]),
    ("XML", &["plist", "xsl"]),
];

/// The syntax for `lang`, in any case: by the set's own names, else by alias.
fn find_syntax<'a>(set: &'a SyntaxSet, lang: &str) -> Option<&'a SyntaxReference> {
    set.find_syntax_by_token(lang).or_else(|| {
        let known = |names: &[&str]| names.iter().any(|n| n.eq_ignore_ascii_case(lang));
        let (syntax, _) = ALIASES.iter().find(|(_, names)| known(names))?;
        set.find_syntax_by_name(syntax)
    })
}

/// A line's text in pieces, each with its colour.
pub type Segments = Vec<(String, Style)>;

/// `code` split into lines of coloured pieces for the language `lang`, a
/// name or file extension, or nothing when that language is not known.
/// Diffs need no syntaxes.
pub fn highlight(set: Option<&SyntaxSet>, lang: &str, code: &str) -> Option<Vec<Segments>> {
    let code = code.trim_end_matches('\n');
    if lang.eq_ignore_ascii_case("diff") || lang.eq_ignore_ascii_case("patch") {
        return Some(diff(code));
    }
    let set = set?;
    let syntax = find_syntax(set, lang)?;
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut out = Vec::new();
    for line in code.split('\n') {
        // The syntaxes expect each line to end with its newline, which the
        // pieces leave out.
        let text = format!("{line}\n");
        let end = line.len();
        let mut segments: Segments = Vec::new();
        let mut piece = |from: usize, to: usize, style| {
            let text = line.get(from..to.min(end)).unwrap_or_default();
            match segments.last_mut() {
                _ if text.is_empty() => {}
                // Kept whole, as an emoji can be matched in several parts.
                Some((last, of)) if *of == style => last.push_str(text),
                _ => segments.push((text.to_string(), style)),
            }
        };
        match state.parse_line(&text, set) {
            Ok(ops) => {
                let mut at = 0;
                for (i, op) in ops {
                    piece(at, i, style(&stack));
                    at = at.max(i);
                    if stack.apply(&op).is_err() {
                        break;
                    }
                }
                piece(at, end, style(&stack));
            }
            Err(_) => piece(0, end, Style::new()),
        }
        out.push(segments);
    }
    Some(out)
}

/// A diff's lines coloured: added green, removed red, hunk headers cyan and
/// file headers bold. Inside a hunk, as long as its header says, a line is
/// added or removed by its first character even when it looks like a header.
fn diff(code: &str) -> Vec<Segments> {
    let (added, removed) = (Style::new().fg(Color::Green), Style::new().fg(Color::Red));
    // Lines left in the current hunk, of the old file and the new.
    let (mut old, mut new) = (0usize, 0usize);
    let mut style = |line: &str| {
        if old > 0 || new > 0 {
            return match line.chars().next() {
                Some('+') => {
                    new = new.saturating_sub(1);
                    added
                }
                Some('-') => {
                    old = old.saturating_sub(1);
                    removed
                }
                // A note such as "\ No newline at end of file".
                Some('\\') => Style::new(),
                _ => {
                    old = old.saturating_sub(1);
                    new = new.saturating_sub(1);
                    Style::new()
                }
            };
        }
        let headers = ["diff ", "index ", "--- ", "+++ "];
        if line.starts_with("@@") {
            (old, new) = hunk_lengths(line);
            Style::new().fg(Color::Cyan)
        } else if headers.iter().any(|h| line.starts_with(h)) {
            Style::new().add_modifier(Modifier::BOLD)
        } else if line.starts_with('+') {
            added
        } else if line.starts_with('-') {
            removed
        } else {
            Style::new()
        }
    };
    let lines = code.split('\n');
    lines.map(|l| vec![(l.to_string(), style(l))]).collect()
}

/// How many lines of the old and new file a hunk header such as
/// `@@ -1,3 +1,4 @@` says follow, or none when it cannot be read.
fn hunk_lengths(header: &str) -> (usize, usize) {
    let length = |range: Option<&str>, sign: char| -> Option<usize> {
        let range = range?.strip_prefix(sign)?;
        match range.split_once(',') {
            Some((_, n)) => n.parse().ok(),
            None => range.parse::<usize>().ok().map(|_| 1),
        }
    };
    let mut words = header.split_whitespace().skip(1);
    match (length(words.next(), '-'), length(words.next(), '+')) {
        (Some(old), Some(new)) => (old, new),
        _ => (0, 0),
    }
}

/// Scopes and their colours. A token takes the colour of its innermost scope
/// that one of these starts, so an earlier, narrower entry wins over a later,
/// wider one. Anything else is the terminal's own colour.
static COLOURS: LazyLock<Vec<(Scope, Style)>> = LazyLock::new(|| {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let fg = |c| Style::new().fg(c);
    [
        ("comment", dim),
        ("string", fg(Color::Green)),
        ("constant", fg(Color::Cyan)),
        ("keyword.operator", Style::new()),
        ("keyword", fg(Color::Magenta)),
        ("storage", fg(Color::Magenta)),
        ("entity.name.function", fg(Color::Blue)),
        ("support.function", fg(Color::Blue)),
        ("variable.function", fg(Color::Blue)),
        ("entity.name.type", fg(Color::Yellow)),
        ("entity.name.class", fg(Color::Yellow)),
        ("entity.name.struct", fg(Color::Yellow)),
        ("entity.name.enum", fg(Color::Yellow)),
        ("entity.name.trait", fg(Color::Yellow)),
        ("entity.name.interface", fg(Color::Yellow)),
        ("support.type", fg(Color::Yellow)),
        ("support.class", fg(Color::Yellow)),
    ]
    .into_iter()
    .filter_map(|(s, style)| Some((Scope::new(s).ok()?, style)))
    .collect()
});

fn style(stack: &ScopeStack) -> Style {
    for scope in stack.as_slice().iter().rev() {
        if let Some((_, style)) = COLOURS.iter().find(|(s, _)| s.is_prefix_of(*scope)) {
            return *style;
        }
    }
    Style::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz;

    #[test]
    fn lines_keep_no_newline() {
        let lines = highlight(Some(syntax_set()), "rust", "// note\nlet x = 1;\n").unwrap();
        let text: Vec<&str> = lines.iter().flatten().map(|(s, _)| s.as_str()).collect();
        assert!(text.iter().all(|s| !s.contains('\n')), "{text:?}");
    }

    #[test]
    fn hunk_lines_that_look_like_headers_keep_their_colour() {
        let code = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n--- old note\n+++ x\n";
        let lines = highlight(None, "diff", code).unwrap();
        let fg: Vec<_> = lines.iter().map(|l| l[0].1.fg).collect();
        assert_eq!(
            fg,
            [
                None,
                None,
                Some(Color::Cyan),
                Some(Color::Red),
                Some(Color::Green)
            ]
        );
    }

    #[test]
    fn a_hunk_can_say_it_has_any_number_of_lines() {
        let code = format!("@@ -1,{} +1,1 @@\n--- old note\n", usize::MAX);
        let lines = highlight(None, "diff", &code).unwrap();
        assert_eq!(lines[1][0].1.fg, Some(Color::Red));
        // None of them new, as when a file is deleted.
        let lines = highlight(None, "diff", "@@ -1 +0,0 @@\n--- old note\n").unwrap();
        assert_eq!(lines[1][0].1.fg, Some(Color::Red));
    }

    #[test]
    fn fences_with_attributes_are_coloured_as_their_language() {
        for md in [
            "```rust,no_run\nfn main() {}\n```\n",
            "```rust,ignore\nfn main() {}\n```\n",
        ] {
            let doc = crate::doc::parse(md);
            let crate::doc::BlockKind::Code {
                lang: Some(lang),
                code,
            } = &doc.blocks[0].kind
            else {
                panic!("expected code, got {:?}", doc.blocks);
            };
            let lines = highlight(Some(syntax_set()), lang, code).unwrap();
            assert_eq!(
                lines[0][0],
                ("fn".to_string(), Style::new().fg(Color::Magenta)),
                "{md:?}"
            );
        }
    }

    #[test]
    fn every_alias_is_new_to_the_set_and_has_a_syntax_there() {
        let set = syntax_set();
        for (syntax, names) in ALIASES {
            for name in *names {
                assert!(set.find_syntax_by_token(name).is_none(), "{name} is known");
                let found = find_syntax(set, name).map(|s| s.name.as_str());
                assert_eq!(found, Some(*syntax), "{name}");
            }
        }
    }

    #[test]
    fn common_names_the_set_lacks_are_coloured() {
        let magenta = Style::new().fg(Color::Magenta);
        for (lang, code, first) in [
            ("shell", "if true; then ls; fi", "if"),
            ("Golang", "package main", "package"),
            ("CSharp", "using System;", "using"),
            ("docker", "FROM rust:1", "FROM"),
            ("postgresql", "SELECT 1;", "SELECT"),
            ("fsharp", "let x = 1", "let"),
        ] {
            let lines = highlight(Some(syntax_set()), lang, code).expect(lang);
            assert_eq!(lines[0][0], (first.to_string(), magenta), "{lang}");
        }
    }

    #[test]
    fn text_in_jsx_tags_is_not_read_as_code() {
        let code = "const a = <p>Don't</p>;\nconst b = 1;";
        let lines = highlight(Some(syntax_set()), "jsx", code).unwrap();
        let keyword = ("const".to_string(), Style::new().fg(Color::Magenta));
        assert_eq!(lines[1][0], keyword, "{lines:?}");
    }

    #[test]
    fn single_quotes_are_strings_in_json5() {
        let lines = highlight(Some(syntax_set()), "json5", "{ a: 'it' }").unwrap();
        let string = ("'it'".to_string(), Style::new().fg(Color::Green));
        assert!(lines[0].contains(&string), "{lines:?}");
    }

    #[test]
    fn fuzz_highlighting() {
        const LANGS: &[&str] = &[
            "rust",
            "diff",
            "patch",
            "py",
            "js",
            "ts",
            "tsx",
            "html",
            "json",
            "sh",
            "yaml",
            "toml",
            "md",
            "c",
            "cpp",
            "go",
            "java",
            "rb",
            "php",
            "css",
            "sql",
            "xml",
            "tex",
            "make",
            "pl",
            "hs",
            "lua",
            "vim",
            "dockerfile",
            "nope",
            "",
        ];
        // Loading them takes most of a second, so only a long run does.
        let set = fuzz::long().then(syntax_set);
        fuzz::run(300, fuzz::markdown, |rng, code| {
            let lang = rng.pick(LANGS);
            let lang = if set.is_none() { "diff" } else { lang };
            let Some(lines) = highlight(set, lang, code) else {
                return;
            };
            let text: Vec<String> = lines
                .iter()
                .map(|line| line.iter().map(|(text, _)| text.as_str()).collect())
                .collect();
            assert_eq!(text.join("\n"), code.trim_end_matches('\n'), "{lang} text");
        });
    }
}
