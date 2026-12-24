//! Fuzzing for the code that reads files, web images and terminal replies.
//!
//! Each `fuzz_*` test makes inputs from a seed, runs one part of smd on them
//! and checks what must always hold. With no variables set, a test runs a
//! few fixed seeds. `SMD_FUZZ_SECS` makes it run for that many seconds from
//! a new seed. `SMD_FUZZ_SEED` runs the input of one seed again, as a long run
//! does when `SMD_FUZZ_SECS` is set too. A failure prints the command to use.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::{self, Write};
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Once;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant, SystemTime};

/// How long one input may take before a long run is stopped as hung.
const HUNG: Duration = Duration::from_secs(30);

/// How many smaller inputs to try for one that fails.
const SHRINKS: usize = 20_000;

/// How long to go on making one input smaller.
const SHRINKING: Duration = Duration::from_secs(20);

/// A small generator, SplitMix64: the same seed gives the same numbers on
/// every machine.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number under `n`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    /// True once in `n` times.
    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    pub fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.below(from.len())]
    }
}

/// An input that can be made smaller, to find the part that fails.
pub trait Input {
    /// The input as it can be written in a test.
    fn show(&self) -> String;
    fn size(&self) -> usize;
    /// The input without `cut`, or `None` when it cannot be cut there.
    fn without(&self, cut: Range<usize>) -> Option<Self>
    where
        Self: Sized;
    /// The input with an `x` in place of the character at `at`.
    fn plainer(&self, at: usize) -> Option<Self>
    where
        Self: Sized;
}

impl Input for String {
    fn show(&self) -> String {
        format!("{self:?}")
    }

    fn size(&self) -> usize {
        self.len()
    }

    fn without(&self, cut: Range<usize>) -> Option<String> {
        Some(format!(
            "{}{}",
            self.get(..cut.start)?,
            self.get(cut.end..)?
        ))
    }

    fn plainer(&self, at: usize) -> Option<String> {
        let c = self.get(at..)?.chars().next()?;
        let end = at + c.len_utf8();
        (c != 'x').then(|| format!("{}x{}", &self[..at], &self[end..]))
    }
}

impl Input for Vec<u8> {
    fn show(&self) -> String {
        format!("b\"{}\"", self.escape_ascii())
    }

    fn size(&self) -> usize {
        self.len()
    }

    fn without(&self, cut: Range<usize>) -> Option<Vec<u8>> {
        Some([&self[..cut.start], &self[cut.end..]].concat())
    }

    fn plainer(&self, _: usize) -> Option<Vec<u8>> {
        None
    }
}

thread_local! {
    /// On a thread running an input, where and why it last panicked.
    static PANIC: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
    static FUZZING: Cell<bool> = const { Cell::new(false) };
}

/// Keep the panics of inputs being tried quiet, and note where they were.
fn hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let before = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if !FUZZING.get() {
                return before(info);
            }
            let at = info.location().map_or(String::new(), ToString::to_string);
            let why = info.payload_as_str().unwrap_or("").to_string();
            PANIC.set(Some((at, why)));
        }));
    });
}

/// Run `check` on `input`, and give where and why it panicked, if it did.
/// `check` has a generator of its own for the choices it makes, which are
/// the same for every input from one seed.
fn fails<T>(seed: u64, input: &T, check: &impl Fn(&mut Rng, &T)) -> Option<(String, String)> {
    FUZZING.set(true);
    let mut rng = Rng::new(!seed);
    let done = panic::catch_unwind(AssertUnwindSafe(|| check(&mut rng, input)));
    FUZZING.set(false);
    done.err().map(|_| PANIC.take().unwrap_or_default())
}

/// `input` made smaller for as long as it still fails at `at`: parts are
/// taken out, large ones first, and the characters left made plain. `trying`
/// is called before each try. Stops where it is after [`SHRINKS`] tries or
/// [`SHRINKING`].
fn shrunk<T: Input>(
    seed: u64,
    mut input: T,
    at: &str,
    check: &impl Fn(&mut Rng, &T),
    trying: impl Fn(),
) -> T {
    let began = Instant::now();
    let tries = Cell::new(0);
    let more = || tries.get() < SHRINKS && began.elapsed() < SHRINKING;
    let same = |s: &T| {
        tries.set(tries.get() + 1);
        trying();
        fails(seed, s, check).is_some_and(|(a, _)| a == at)
    };
    loop {
        let mut smaller = false;
        let mut len = input.size().div_ceil(2);
        while len > 0 {
            let mut start = 0;
            while start < input.size() && more() {
                let end = (start + len).min(input.size());
                match input.without(start..end).filter(same) {
                    Some(cut) => (input, smaller) = (cut, true),
                    None => start += len,
                }
            }
            len /= 2;
        }
        let mut i = 0;
        while i < input.size() && more() {
            if let Some(plain) = input.plainer(i).filter(same) {
                (input, smaller) = (plain, true);
            }
            i += 1;
        }
        if !smaller || !more() {
            return input;
        }
    }
}

fn var(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    Some(value.parse().expect("a number"))
}

/// Whether this is a long run, which the slowest targets keep to.
pub fn long() -> bool {
    var("SMD_FUZZ_SECS").is_some()
}

/// On a thread running an input, whether code is coloured, so that it does
/// not hang on what the tests beside it have loaded: only in a long run.
pub fn coloured() -> Option<bool> {
    FUZZING.get().then(long)
}

/// Write `text` past the test harness, which keeps what a test prints until
/// the test ends, and loses it when the process does.
fn say(text: &str) {
    let _ = writeln!(io::stderr(), "{text}");
}

/// Ends the process when no seed has come for [`HUNG`], saying the last. Also
/// says now and then which it is on, as one that overflows the stack ends the
/// process too.
fn watch(name: String, seeds: Receiver<u64>) {
    let mut said = Instant::now();
    let mut last = 0;
    loop {
        match seeds.recv_timeout(HUNG) {
            Ok(seed) => last = seed,
            Err(RecvTimeoutError::Timeout) => {
                say(&format!(
                    "{name}: seed {last} hung\n  {}",
                    again(&name, last)
                ));
                std::process::abort();
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if said.elapsed() > Duration::from_secs(5) {
            say(&format!("{name}: at seed {last}"));
            said = Instant::now();
        }
    }
}

/// The command that runs the input of `seed` again, as this run did.
fn again(name: &str, seed: u64) -> String {
    if long() {
        format!("SMD_FUZZ_SECS=1 SMD_FUZZ_SEED={seed} cargo test --profile fuzz {name}")
    } else {
        format!("SMD_FUZZ_SEED={seed} cargo test {name}")
    }
}

/// Try inputs from `make` with `check`, which panics on one that is handled
/// wrongly: `cases` of them, as many as `SMD_FUZZ_SECS` gives time for, or
/// the one `SMD_FUZZ_SEED` names. Fails with the smallest input found for
/// each place that panicked.
pub fn run<T: Input, C: Fn(&mut Rng, &T)>(cases: u64, make: impl Fn(&mut Rng) -> T, check: C) {
    hook();
    let (secs, only) = (var("SMD_FUZZ_SECS"), var("SMD_FUZZ_SEED"));
    let clock = || SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let first = only.unwrap_or_else(|| match secs {
        Some(_) => clock().map_or(0, |d| d.as_micros() as u64),
        None => 0,
    });
    // The test `check` was written in. Its thread has no name of its own when
    // tests run one at a time.
    let name = std::any::type_name::<C>().trim_end_matches("::{{closure}}");
    let name = name.split_once("::").map_or(name, |(_, name)| name);
    let (now, seeds) = channel();
    if secs.is_some() {
        let name = name.to_string();
        std::thread::spawn(move || watch(name, seeds));
    }
    let start = Instant::now();
    let mut failed: HashSet<String> = HashSet::new();
    let mut said = Vec::new();
    let mut slowest = (Duration::ZERO, 0);
    let mut seed = first;
    let mut done = 0;
    loop {
        let trying = || {
            let _ = now.send(seed);
        };
        trying();
        let input = make(&mut Rng::new(seed));
        let began = Instant::now();
        if let Some((at, why)) = fails(seed, &input, &check)
            && failed.insert(at.clone())
        {
            let why = format!("seed {seed}: {why} at {at}\n  {}", again(name, seed));
            // Before it is made smaller, which can hang in its turn.
            if secs.is_some() {
                say(&format!("{name}: {why}"));
            }
            let input = shrunk(seed, input, &at, &check, trying).show();
            if secs.is_some() {
                say(&format!("{name}: seed {seed}: input {input}"));
            }
            said.push(format!("{why}\n  input {input}"));
        } else {
            slowest = slowest.max((began.elapsed(), seed));
        }
        done += 1;
        seed = seed.wrapping_add(1);
        let over = match secs {
            _ if only.is_some() => true,
            Some(secs) => start.elapsed() >= Duration::from_secs(secs),
            None => done >= cases,
        };
        if over {
            break;
        }
    }
    drop(now);
    if secs.is_some() {
        let (took, at) = slowest;
        say(&format!(
            "{name}: {done} inputs from seed {first}, slowest {took:?} at seed {at}"
        ));
    }
    assert!(said.is_empty(), "\n{}", said.join("\n"));
}

/// The notes that inputs are also made from, when the repo is there: the
/// published crate leaves them out.
const NOTES: &[&str] = &[
    "docs/demo/Calibration.md",
    "docs/demo/README.md",
    "docs/demo/Sensors.md",
    "docs/demo/Weather station.md",
    "docs/demo/features/code.md",
    "docs/demo/features/diff.md",
    "docs/demo/features/headings.md",
    "docs/demo/features/table.md",
    "tests/screenshots/narrow.md",
    "tests/screenshots/note.md",
    "tests/screenshots/search.md",
];

fn note(rng: &mut Rng) -> Option<String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(root.join(rng.pick(NOTES))).ok()
}

/// A word every generated note has a good chance of, to search for.
pub const NEEDLE: &str = "needle";

const WORDS: &[&str] = &[
    NEEDLE,
    "Needle",
    "a",
    "word",
    "it's",
    "--force",
    "don't -- stop...",
    "日本語",
    "全角",
    "ｱ",
    "ｶﾞ",
    "한국어",
    "é",
    "e\u{301}",
    "o\u{308}\u{323}",
    "\u{301}",
    "❤\u{fe0f}",
    "❤",
    "👍🏽",
    "👩\u{200d}👩\u{200d}👧\u{200d}👦",
    "🏴\u{e0067}\u{e0062}\u{e007f}",
    "🇫🇧",
    "🇫",
    "1\u{fe0f}\u{20e3}",
    "🏻\u{200d}🇫🇧",
    "\u{200d}",
    "\u{200b}",
    "\u{feff}",
    "\u{ad}",
    "\u{a0}",
    "\u{3000}",
    "\u{2028}",
    "\u{202e}abc",
    "لا",
    "नमस्ते",
    "ไทย",
    "\0",
    "\t",
    "\u{1}",
    "\u{7}",
    "\u{1b}[31m",
    "\u{85}",
    "ß",
    "İ",
    "ﬁ",
    ":tada:",
    ":+1:",
    "::",
    "#tag",
    "#nested/tag",
    "#1",
    "https://example.com/a?b=c&d#e",
    "<https://example.com>",
    "mailto:a@b.c",
    "&amp;",
    "&colon;",
    "&#0;",
    "&nbsp;",
    "\\",
    "\\*",
    "|",
    "\\|",
    "[^1]",
    "[^note]",
    "$x^2$",
    "%%",
    "%% hidden %%",
    "==",
    "==lit==",
    "<!-- c -->",
    "<!--",
    "-->",
    "<br>",
    "<kbd>",
    "</kbd>",
    "<b",
    "</details>",
    "<sub>2</sub>",
    "[x]",
    "[ ]",
    "[!note]",
    "^block",
    "  ",
    "  \n",
    "\r\n",
    "\r",
];

/// Where links and images lead. The first few are files a test may make.
pub const DESTS: &[&str] = &[
    "a.png",
    "wide.png",
    "tall.png",
    "b.md",
    "b.md#Heading",
    "#needle",
    "#fn:1",
    "",
    "missing.png",
    "a%20b.md",
    "%zz%",
    "%ff%00",
    "a.png#gh-dark-mode-only",
    "https://example.com",
    "data:image/png;base64,AAAA",
    "<a b.md>",
    "x.pdf",
];

const NAMES: &[&str] = &[
    "b",
    "b#Heading",
    "b#^id",
    "sub/c",
    "#needle",
    "b|alias",
    "b\\|alias",
    "",
    "|",
    "#",
    "a.png",
    "a.png|100",
    "none",
    " b # Heading ",
    "日本",
    "main",
];

const TAGS: &[&str] = &[
    "a", "b", "br", "code", "details", "div", "em", "h1", "hr", "img", "kbd", "li", "p", "picture",
    "pre", "script", "source", "strong", "sub", "summary", "sup", "table", "td", "u", "ul", "x-y",
];

const ATTRS: &[&str] = &[
    " open",
    " href=\"b.md\"",
    " href='https://example.com'",
    " src=a.png",
    " alt=\"a > b\"",
    " src=\"",
    " alt='needle'",
    " align = center",
    " /",
    "/",
    " =",
    "\n",
    " media=\"(prefers-color-scheme: dark)\"",
    " srcset=\"a.png 2x\"",
];

/// A piece of HTML, often broken.
pub fn html(rng: &mut Rng) -> String {
    let mut out = String::new();
    for _ in 0..=rng.below(5) {
        match rng.below(8) {
            0 => out.push_str(&words(rng, 3)),
            1 => out.push_str(rng.pick(&["<", ">", "\"", "<!--", "-->", "<!-", "</", "<>"])),
            2 => {
                let tag = rng.pick(TAGS);
                out.push_str(&format!("</{tag}>"));
            }
            3 => {
                let summary = words(rng, 3);
                out.push_str(&format!("<details>\n<summary>{summary}</summary>\n\n"));
            }
            _ => {
                let tag = rng.pick(TAGS);
                out.push_str(&format!("<{tag}"));
                for _ in 0..rng.below(3) {
                    out.push_str(rng.pick(ATTRS));
                }
                out.push_str(rng.pick(&[">", ">", ">", "/>", ""]));
            }
        }
        out.push_str(rng.pick(&["", "", " ", "\n"]));
    }
    out
}

/// Up to `most` words on one line, with a space between most of them.
fn words(rng: &mut Rng, most: usize) -> String {
    let mut out = String::new();
    for _ in 0..rng.below(most + 1) {
        if rng.one_in(60) {
            let long = rng.pick(&["x", "日", "e\u{301}", "👩\u{200d}👧", "a/", "\t"]);
            let times = rng.below(200);
            out.push_str(&long.repeat(times));
        }
        out.push_str(rng.pick(WORDS));
        out.push_str(rng.pick(&[" ", " ", " ", "", "  "]));
    }
    out
}

/// Text with markup in it.
fn inline(rng: &mut Rng, depth: usize) -> String {
    let mut out = String::new();
    for _ in 0..=rng.below(4) {
        if depth == 0 || rng.one_in(2) {
            out.push_str(&words(rng, 6));
            continue;
        }
        let inner = inline(rng, depth - 1);
        let (dest, name) = (rng.pick(DESTS), rng.pick(NAMES));
        out.push_str(&match rng.below(14) {
            0 => format!("**{inner}**"),
            1 => format!("*{inner}*"),
            2 => format!("~~{inner}~~"),
            3 => format!("=={inner}=="),
            4 => format!("`{inner}`"),
            5 => format!("``{inner} `"),
            6 | 7 => format!("[{inner}]({dest})"),
            8 => format!("![{inner}]({dest})"),
            9 => format!("[[{name}]]"),
            10 => format!("![[{name}]]"),
            11 => format!("^{inner}^"),
            12 => format!("[![{inner}]({dest})]({dest})"),
            _ => html(rng),
        });
        out.push_str(rng.pick(&["", " "]));
    }
    out
}

/// `text` with `first` in front of its first line and `rest` before others.
fn prefixed(text: &str, first: &str, rest: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(if i == 0 { first } else { rest });
        out.push_str(line);
    }
    out
}

/// A markdown table, often with rows of the wrong length.
pub fn table(rng: &mut Rng) -> String {
    let most = if rng.one_in(10) { 30 } else { 5 };
    let columns = 1 + rng.below(most);
    let row = |rng: &mut Rng, cell: &dyn Fn(&mut Rng) -> String| {
        let columns = if rng.one_in(5) { rng.below(8) } else { columns };
        let cells: Vec<String> = (0..columns).map(|_| cell(rng)).collect();
        let edge = rng.pick(&["|", "|", ""]);
        format!("{edge}{}{edge}\n", cells.join("|"))
    };
    let text = |rng: &mut Rng| inline(rng, 1).replace(['\n', '\r'], " ");
    let rule = |rng: &mut Rng| rng.pick(&["---", ":-", ":-:", "-:", " --- "]).to_string();
    let mut out = row(rng, &text);
    out.push_str(&row(rng, &rule));
    for _ in 0..rng.below(5) {
        out.push_str(&row(rng, &text));
    }
    out
}

/// A block of YAML or TOML between its marks, not always closed.
pub fn frontmatter(rng: &mut Rng) -> String {
    let mark = rng.pick(&["---", "---", "---", "+++"]);
    let mut out = format!("{}{mark}\n", rng.pick(&["", "", "", "\u{feff}"]));
    for _ in 0..rng.below(8) {
        let word = words(rng, 3).replace(['\n', '\r'], " ");
        let key = rng.pick(&[
            "title",
            "tags",
            "日本",
            "\"a: b\"",
            "'",
            "a very long key name",
            "-",
        ]);
        out.push_str(&match rng.below(13) {
            0..3 => format!("{key}: {word}"),
            3 => format!("{key}:\n  - {word}\n  - {word}"),
            4 => format!("{key}:\n- {word}"),
            5 => format!("{key}: [{word}, \"{word}\", '{word}]"),
            6 => format!("{key}: |\n  {word}\n\t{word}\n   \u{a0}{word}"),
            7 => format!("{key}: >-\n  {word}\n {word}"),
            8 => format!("{key}: \"[[b|{word}]]\" # {word}"),
            9 => format!("{key}: https://example.com, [[b]] [["),
            10 => format!("# {word}"),
            11 => format!("{key}:{word}"),
            _ => word,
        });
        out.push('\n');
    }
    if !rng.one_in(8) {
        out.push_str(mark);
        out.push('\n');
    }
    out
}

fn block(rng: &mut Rng, depth: usize) -> String {
    if depth > 0 && rng.one_in(3) {
        let inner = blocks(rng, depth - 1);
        let title = words(rng, 4).replace(['\n', '\r'], " ");
        return match rng.below(8) {
            0 => prefixed(&inner, "> ", "> "),
            1 | 2 => {
                let kind = rng.pick(&["note", "WARNING", "tldr", "x", "", "日本"]);
                let fold = rng.pick(&["", "+", "-"]);
                prefixed(&format!("[!{kind}]{fold} {title}\n{inner}"), "> ", ">")
            }
            3 | 4 => {
                let mark = rng.pick(&["- ", "* ", "- [ ] ", "- [x] ", "+ [X] "]);
                prefixed(&inner, mark, "  ")
            }
            5 => {
                let mark = rng.pick(&["1. ", "0) ", "999999999. ", "7. [ ] "]);
                prefixed(&inner, mark, "   ")
            }
            6 => format!("{title}\n{}", prefixed(&inner, ": ", "  ")),
            _ => {
                let open = rng.pick(&["", " open"]);
                format!("<details{open}><summary>{title}</summary>\n\n{inner}\n\n</details>")
            }
        };
    }
    let text = inline(rng, 2);
    match rng.below(20) {
        0 | 1 => {
            let level = 1 + rng.below(7);
            let text = text.replace('\n', " ");
            format!("{} {text}", "#".repeat(level))
        }
        2 => format!("{text}\n{}", rng.pick(&["===", "---", "-"])),
        3 | 4 => {
            let lang = rng.pick(&[
                "rust", "diff", "", "py,x", "math", "html", "json", "sh", "nope", "日本", "md",
            ]);
            let fence = rng.pick(&["```", "~~~", "````"]);
            let end = rng.pick(&["```", "~~~", "````", ""]);
            format!("{fence}{lang}\n{text}\n{}\n{end}", words(rng, 5))
        }
        5 => {
            let (a, b) = (rng.below(4), rng.below(4));
            format!("```diff\n@@ -1,{a} +1,{b} @@\n+{text}\n-a\n c\n\\ No newline\n```")
        }
        6..9 => table(rng),
        9 => html(rng),
        10 => rng.pick(&["---", "***", "_ _ _"]).to_string(),
        11 => format!("[^{}]: {text}", rng.pick(&["1", "note", "ß", "SS"])),
        12 => format!("![[{}]]", rng.pick(NAMES)),
        13 => format!("![{}]({})", words(rng, 2), rng.pick(DESTS)),
        14 => format!("$$\n{text}\n$$"),
        15 => prefixed(&text, "    ", "    "),
        16 => format!("[{}]: {}", words(rng, 1), rng.pick(DESTS)),
        _ => text,
    }
}

fn blocks(rng: &mut Rng, depth: usize) -> String {
    let mut out = String::new();
    for _ in 0..=rng.below(4) {
        out.push_str(&block(rng, depth));
        out.push_str(rng.pick(&["\n\n", "\n\n", "\n\n", "\n", "\r\n\r\n", ""]));
    }
    out
}

/// A note: made up, or one of [`NOTES`], and then often damaged.
pub fn markdown(rng: &mut Rng) -> String {
    let mut out = match rng.below(8) {
        0 => note(rng).unwrap_or_default(),
        // Something many times over, to find what gets slow.
        1 if rng.one_in(10) => {
            let part = block(rng, 1);
            let most = if rng.one_in(50) { 100_000 } else { 4000 };
            let times = rng.below(most / part.len().max(1) + 2);
            part.repeat(times)
        }
        _ => blocks(rng, 4),
    };
    if rng.one_in(6) {
        out.insert_str(0, &frontmatter(rng));
    }
    if rng.one_in(2) {
        for _ in 0..rng.below(5) {
            damage(rng, &mut out);
        }
    }
    out
}

/// A place in `text` between two characters.
fn place(rng: &mut Rng, text: &str) -> usize {
    text.floor_char_boundary(rng.below(text.len() + 1))
}

/// Change `text` in one place.
pub fn damage(rng: &mut Rng, text: &mut String) {
    let at = place(rng, text);
    let end = text.floor_char_boundary((at + rng.below(20)).min(text.len()));
    match rng.below(5) {
        0 => text.replace_range(at..end, ""),
        1 => text.replace_range(at..end, rng.pick(WORDS)),
        2 => {
            let part = text[at..end].to_string();
            let to = place(rng, text);
            text.insert_str(to, &part);
        }
        3 => text.insert_str(
            at,
            rng.pick(&["\n", "\n\n", "> ", "- ", "`", "```", "|", "*", "["]),
        ),
        _ => text.truncate(at),
    }
}

/// Change `data` in up to `most` places.
pub fn damage_bytes(rng: &mut Rng, data: &mut Vec<u8>, most: usize) {
    for _ in 0..rng.below(most + 1) {
        if data.is_empty() {
            return;
        }
        let at = rng.below(data.len());
        let end = (at + rng.below(16)).min(data.len());
        match rng.below(6) {
            0 | 1 => data[at] = rng.next() as u8,
            2 => data[at] ^= 1 << rng.below(8),
            3 => drop(data.drain(at..end)),
            4 => {
                let part = data[at..end].to_vec();
                data.splice(at..at, part);
            }
            _ => data.truncate(at),
        }
    }
}
