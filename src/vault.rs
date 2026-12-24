//! Following links between notes: where a link goes, and the Obsidian vault a
//! wiki link is looked up in.
//!
//! A vault is the nearest folder above the file that holds a `.obsidian`
//! folder. A wiki link names a note anywhere in it, as Obsidian does: by path
//! from the vault's top when the name has a `/`, otherwise by file name, the
//! one nearest the linking note winning when several share it. A file outside
//! any vault looks up wiki links in its own folder and those below it.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use unicode_width::UnicodeWidthChar;

use crate::doc::{Block, BlockKind, Document, Inline, Link, is_image, tidy_dest};
use crate::html::{self, Piece};

/// The most files indexed, so a file outside a vault in a huge folder does
/// not walk the whole disk.
const MAX_FILES: usize = 50_000;

/// The most files and folders walked again when a wiki link is not found.
/// More would make each try at such a link slow.
const MAX_AGAIN: usize = 10_000;

/// Folders never looked in.
const SKIP: &[&str] = &[".obsidian", ".git", ".trash", "node_modules", "target"];

/// Where following a link leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A file to open in smd, and the heading to scroll to, if any. One from
    /// a wiki link has a `#` in front, as it is looked up by its text first.
    Note {
        path: PathBuf,
        heading: Option<String>,
    },
    /// A heading in the note already open.
    Heading(String),
    /// A web or mail address, handled as the config says.
    Web(String),
    /// A local file smd does not show, such as a PDF.
    Other(PathBuf),
    /// A link that leads nowhere smd can find, with what it was looking for.
    Missing(String),
}

pub struct Vault {
    /// The folder wiki links are looked up in.
    pub root: PathBuf,
    /// Lower-cased file name to every file with it, and how many folders were
    /// read for it, made on first use.
    index: OnceLock<(HashMap<String, Vec<PathBuf>>, usize)>,
    /// Whether a file in the index was found to be gone.
    stale: Cell<bool>,
}

impl Vault {
    /// The vault `file` is in, or its own folder when it is in none.
    pub fn for_file(file: &Path) -> Vault {
        let dir = folder(file);
        let root = dir
            .ancestors()
            .find(|d| d.join(".obsidian").is_dir())
            .unwrap_or(&dir)
            .to_path_buf();
        Vault {
            root,
            index: OnceLock::new(),
            stale: Cell::new(false),
        }
    }

    /// Whether `file` is inside this vault, so the vault can be kept when
    /// moving to it.
    pub fn holds(&self, file: &Path) -> bool {
        folder(file).starts_with(&self.root)
    }

    /// Look at the files anew the next time a wiki link is followed.
    pub fn refresh(&mut self) {
        self.index = OnceLock::new();
        self.stale.set(false);
    }

    /// Whether a wiki link led past a file that is gone, which may have moved
    /// nearer than the one it led to.
    pub fn stale(&self) -> bool {
        self.stale.get()
    }

    /// `refresh` after a wiki link may have been led wrong, unless the vault is
    /// a large one. Returns whether it did.
    pub fn look_again(&mut self) -> bool {
        let small = self.index.get().is_none_or(|(files, folders)| {
            files.values().map(Vec::len).sum::<usize>() + folders <= MAX_AGAIN
        });
        if small {
            self.refresh();
        }
        small
    }

    /// Where `link`, in the note at `from`, leads.
    pub fn follow(&self, link: &Link, from: &Path) -> Target {
        let dest = tidy_dest(&link.dest, link.wiki);
        let dest = dest.as_ref();
        if !link.wiki && is_web(dest) {
            return Target::Web(dest.to_string());
        }
        let (name, heading) = match dest.split_once('#') {
            Some((name, heading)) => (name, Some(heading)),
            None => (dest, None),
        };
        // Decoded first, so `%5E` and `%23` count. A block reference, `#^id`,
        // has no heading to go to, and one after a heading, `Heading#^id`,
        // goes to the heading.
        let heading = heading
            .map(|h| {
                if link.wiki {
                    h.to_string()
                } else {
                    percent_decode(h)
                }
            })
            .map(|h| {
                h.split_once("#^")
                    .map_or(h.as_str(), |(head, _)| head)
                    .trim()
                    .to_string()
            })
            .filter(|h| !h.is_empty() && !h.starts_with('^'))
            .map(|h| if link.wiki { format!("#{h}") } else { h });
        if name.is_empty() {
            return match heading {
                Some(h) => Target::Heading(h),
                None => Target::Note {
                    path: from.to_path_buf(),
                    heading: None,
                },
            };
        }
        let found = if link.wiki {
            self.wiki(name, from)
        } else {
            Self::relative(&percent_decode(name), from)
        };
        match found {
            Some(path) if is_markdown(&path) => Target::Note { path, heading },
            Some(path) => Target::Other(path),
            None => Target::Missing(name.to_string()),
        }
    }

    /// The file a wiki link names: a path from the vault's top, or a file
    /// name anywhere in it. A name with no extension is a note.
    pub(crate) fn wiki(&self, name: &str, from: &Path) -> Option<PathBuf> {
        let name = name.trim_start_matches('/');
        let file = if has_extension(name) {
            name.to_string()
        } else {
            format!("{name}.md")
        };
        if file.contains('/') {
            let candidates = [self.root.join(&file), folder(from).join(&file)];
            if let Some(path) = candidates.into_iter().find(|p| p.is_file()) {
                return Some(path);
            }
        }
        // A path that is not there is matched by its end, as Obsidian does.
        let base = file.rsplit('/').next().unwrap_or(&file).to_lowercase();
        let suffix = format!("/{}", file.to_lowercase());
        let found = self.index().get(&base)?;
        // One may be gone since the files were looked at.
        let matching = found.iter().filter(|p| {
            let named = !file.contains('/') || lower(p).ends_with(&suffix);
            let there = named && p.is_file();
            if named && !there {
                self.stale.set(true);
            }
            there
        });
        nearest(matching, from)
    }

    /// The file a markdown link points at, relative to the linking note. A
    /// path with no extension may leave off `.md`.
    fn relative(name: &str, from: &Path) -> Option<PathBuf> {
        let path = folder(from).join(name);
        if path.is_file() {
            return Some(path);
        }
        let md = folder(from).join(format!("{name}.md"));
        (!has_extension(name) && md.is_file()).then_some(md)
    }

    fn index(&self) -> &HashMap<String, Vec<PathBuf>> {
        let index = || index_files(&self.root, MAX_FILES);
        &self.index.get_or_init(index).0
    }

    /// Point every wiki-embedded image at its file in the vault, so it loads
    /// like any other image. One that cannot be found is left as it is.
    pub fn resolve_embeds(&self, blocks: &mut [Block], from: &Path) {
        for block in blocks {
            match &mut block.kind {
                BlockKind::Image { src, wiki, .. } if *wiki => {
                    if let Some(path) = self.wiki(src, from) {
                        *src = path.to_string_lossy().to_string();
                        *wiki = false;
                    }
                }
                BlockKind::Quote(inner)
                | BlockKind::Callout { blocks: inner, .. }
                | BlockKind::Details { blocks: inner, .. } => self.resolve_embeds(inner, from),
                BlockKind::List { items, .. } => {
                    for item in items {
                        self.resolve_embeds(&mut item.blocks, from);
                    }
                }
                BlockKind::Definition { definitions, .. } => {
                    for details in definitions {
                        self.resolve_embeds(details, from);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Every file under `root`, outside the folders in [`SKIP`], by its name in
/// lower case: at most `max` of them, after which no more folders are read.
/// Gives the index and how many folders it read.
fn index_files(root: &Path, max: usize) -> (HashMap<String, Vec<PathBuf>>, usize) {
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut dirs = vec![root.to_path_buf()];
    let mut seen = 0;
    let mut read = 0;
    while let Some(dir) = dirs.pop() {
        // A full index needs no more folders read.
        if seen >= max {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        read += 1;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !SKIP.contains(&name.as_str()) {
                    dirs.push(entry.path());
                }
            } else if seen < max {
                seen += 1;
                index
                    .entry(name.to_lowercase())
                    .or_default()
                    .push(entry.path());
            }
        }
    }
    (index, read)
}

/// The folder `file` is in.
fn folder(file: &Path) -> PathBuf {
    match file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn lower(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Of `paths`, the one in the folder nearest `from`: the one sharing the
/// most folders with it, then the shortest.
fn nearest<'a>(paths: impl Iterator<Item = &'a PathBuf>, from: &Path) -> Option<PathBuf> {
    let here = folder(from);
    paths
        .max_by_key(|p| {
            let shared = p
                .components()
                .zip(here.components())
                .take_while(|(a, b)| a == b)
                .count();
            (shared, std::cmp::Reverse(p.components().count()))
        })
        .cloned()
}

/// Whether `dest` is an address with a scheme, `https://`, `obsidian://` or
/// `mailto:`, rather than a path.
fn is_web(dest: &str) -> bool {
    let scheme = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic());
    dest.to_ascii_lowercase().starts_with("mailto:")
        || dest.split_once("://").is_some_and(|(s, _)| scheme(s))
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// Whether the last part of `name` has a file extension. Note names may have
/// dots in them, so only a known kind of file counts.
fn has_extension(name: &str) -> bool {
    let last = name.rsplit('/').next().unwrap_or(name);
    let ext = last.rsplit_once('.').map_or("", |(_, ext)| ext);
    is_image(last)
        || [
            "md", "markdown", "pdf", "canvas", "txt", "csv", "json", "html", "mp3", "mp4",
        ]
        .iter()
        .any(|e| ext.eq_ignore_ascii_case(e))
}

/// `%20` and the like decoded, for a markdown link's path. Bad escapes are
/// kept as written.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// A heading, or the name of an HTML tag, as a link's `#heading` is looked up.
#[derive(Default)]
struct Heading<'a> {
    text: String,
    typed: &'a str,
    /// GitHub's address for it.
    address: String,
    /// Where it starts in the source.
    at: usize,
    /// Whether it is inside another block, such as a quote or list.
    nested: bool,
    level: u8,
    /// The index of the heading whose section it is in.
    parent: Option<usize>,
}

impl Heading<'_> {
    /// Whether its text is `wanted`, in any case.
    fn is(&self, wanted: &str) -> bool {
        self.text.trim().to_lowercase() == wanted.to_lowercase()
    }

    /// Whether it matches `wanted` loosely. One with `:tada:` in it is shown
    /// with an emoji, so what was typed is looked at too.
    fn is_like(&self, wanted: &str) -> bool {
        heading_matches(&self.text, wanted) || heading_matches(self.typed, wanted)
    }
}

/// Where the heading that `wanted`, from a [`Target`], leads to starts in the
/// source of `doc`. The heading with that address on GitHub wins, then one
/// whose text is `wanted`, then the first that matches loosely. For a wiki
/// link the address comes last, as Obsidian has none, and `One#Two` is a
/// heading Two under One, unless a heading has that text. The name of an HTML
/// tag is an address too, and the first one drawn wins. Headings inside
/// quotes, lists and the like always count towards GitHub's numbers, but they
/// and names are found only when `nested` is set.
pub fn find_heading(doc: &Document, wanted: &str, nested: bool) -> Option<usize> {
    // Footnotes come last, as they are drawn, and start at the source's end.
    let end = doc
        .blocks
        .partition_point(|b| b.span.start < doc.source.len());
    let blocks: Vec<&Block> = doc.blocks.iter().collect();
    let mut all = Vec::new();
    headings(&doc.source, &blocks[..end], false, None, &mut all);
    let in_body = all.len();
    headings(&doc.source, &blocks[end..], false, None, &mut all);
    number(&mut all);
    let (wiki, wanted) = (wanted.starts_with('#'), wanted.trim_start_matches('#'));
    let under = wiki.then(|| find_under(&all, wanted, nested)).flatten();
    let mut notes = all.split_off(in_body);
    all.extend(doc.names.iter().map(|(name, at)| Heading {
        address: name.clone(),
        at: *at,
        nested: true,
        ..Heading::default()
    }));
    all.sort_by_key(|h| h.at);
    all.append(&mut notes);
    all.retain(|h| nested || !h.nested);
    let address = |h: &Heading| h.address == wanted;
    let same = |h: &Heading| h.is(wanted);
    let loose = |h: &Heading| h.is_like(wanted);
    let nested_path = |h: &Heading| under == Some(h.at);
    let order: &[&dyn Fn(&Heading) -> bool] = if wiki {
        &[&same, &nested_path, &loose, &address]
    } else {
        &[&address, &same, &loose]
    };
    let found = order.iter().find_map(|is| all.iter().find(|h| is(h)));
    found.map(|h| h.at)
}

/// Where the heading that `wanted`, the `One#Two` of a wiki link, leads to
/// starts: the first Two in the section of a One, however many levels below
/// it. Exact matches win over loose ones. `None` when `wanted` has one part.
fn find_under(all: &[Heading], wanted: &str, nested: bool) -> Option<usize> {
    let parts = wanted.split('#').map(str::trim);
    let mut above: Vec<&str> = parts.filter(|p| !p.is_empty()).collect();
    let last = above.pop().filter(|_| !above.is_empty())?;
    let matches = |h: &Heading, part: &str, exact: bool| h.is(part) || (!exact && h.is_like(part));
    let ranks = [(true, true), (true, false), (false, true), (false, false)];
    ranks.iter().find_map(|&(above_exact, last_exact)| {
        let found = all.iter().find(|h| {
            if (h.nested && !nested) || !matches(h, last, last_exact) {
                return false;
            }
            // Go up through the headings it is under, passing over any that
            // the link leaves out.
            let mut above = above.iter().rev().peekable();
            let mut parent = h.parent;
            while let Some(h) = parent.map(|i| &all[i]) {
                above.next_if(|part| matches(h, part, above_exact));
                parent = h.parent;
            }
            above.peek().is_none()
        });
        found.map(|h| h.at)
    })
}

/// Add the headings in `blocks` to `out`, in order. The blocks are in the
/// section of the heading `outer`, which none of them ends.
fn headings<'a>(
    source: &'a str,
    blocks: &[&Block],
    nested: bool,
    outer: Option<usize>,
    out: &mut Vec<Heading<'a>>,
) {
    let mut parent = outer;
    for b in blocks {
        if let BlockKind::Heading { level, content } = &b.kind {
            while parent != outer
                && let Some(i) = parent
                && out[i].level >= *level
            {
                parent = out[i].parent;
            }
            let text = content.iter().map(|i| match i {
                Inline::Text { text, .. } => text.as_str(),
                Inline::Break => " ",
            });
            let typed = source.get(b.span.clone()).unwrap_or("");
            out.push(Heading {
                address: address(content, typed),
                text: text.collect(),
                typed,
                at: b.span.start,
                nested,
                level: *level,
                parent,
            });
            parent = Some(out.len() - 1);
        }
        headings(source, &b.inner(), true, parent, out);
    }
}

/// GitHub's address for a heading, before any number: in lower case, with
/// `-` for each space and without punctuation, images or HTML tags. An emoji
/// typed as `:tada:` is in it as `tada`.
fn address(content: &[Inline], typed: &str) -> String {
    let mut text = String::new();
    for inline in content {
        match inline {
            Inline::Text { text: t, style } if !style.code => {
                // `&lt;b>` and `\<b>` are text that only looks like a tag.
                let is_tag = |raw| typed.contains(raw) && !typed.contains(&format!("\\{raw}"));
                let kept = html::pieces(t).into_iter().filter(|p| match p {
                    Piece::Tag(tag) => !is_tag(tag.raw),
                    _ => true,
                });
                text.extend(kept.map(|p| p.source()));
            }
            Inline::Text { text: t, .. } => text.push_str(t),
            Inline::Break => text.push(' '),
        }
    }
    // An image is in the text as `[image: alt]`.
    while !typed.contains("[image: ")
        && let Some(start) = text.find("[image: ")
    {
        let mut open = 0;
        let end = text[start..].find(|c| {
            open += i32::from(c == '[') - i32::from(c == ']');
            open == 0
        });
        text.replace_range(start..end.map_or(text.len(), |e| start + e + 1), "");
    }
    for code in typed.split(':') {
        if let Some(emoji) = emojis::get_by_shortcode(code) {
            text = text.replacen(emoji.as_str(), code, 1);
        }
    }
    // GitHub keeps digits, but not `²`, `½` or `①`. It keeps marks that join
    // the letter before them, which take no room.
    let digit = |c: char| c.is_numeric() && !matches!(c, '²'..='¾' | '⁰'..='㋿');
    let kept =
        |&c: &char| c.is_alphabetic() || digit(c) || "-_".contains(c) || c.width() == Some(0);
    let dashed = text.to_lowercase().replace(' ', "-");
    dashed.chars().filter(kept).collect()
}

/// Number the addresses that repeat an earlier one, as GitHub does: `usage`,
/// `usage-1`, `usage-2`, passing over any already taken.
fn number(headings: &mut [Heading]) {
    // Each address taken, and the last number put after it.
    let mut taken: HashMap<String, usize> = HashMap::new();
    for h in headings {
        let plain = h.address.clone();
        while taken.contains_key(&h.address) {
            let last = taken.entry(plain.clone()).or_default();
            *last += 1;
            h.address = format!("{plain}-{last}");
        }
        taken.insert(h.address.clone(), 0);
    }
}

/// Whether heading text matches a link's `#heading`. Case, spaces and
/// punctuation are ignored, so `#my-heading` finds "My heading".
fn heading_matches(text: &str, wanted: &str) -> bool {
    let key = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let wanted = key(wanted);
    !wanted.is_empty() && key(text) == wanted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz;

    use crate::testdir::TempVault;

    fn wiki(dest: &str) -> Link {
        Link {
            dest: dest.into(),
            wiki: true,
        }
    }

    fn note(path: PathBuf, heading: Option<&str>) -> Target {
        Target::Note {
            path,
            heading: heading.map(str::to_string),
        }
    }

    #[test]
    fn the_vault_is_the_folder_with_obsidian_in_it() {
        let v = TempVault::empty("vault-root", &["HOME.md", "a/b/deep.md"]);
        let vault = Vault::for_file(&v.path("a/b/deep.md"));
        assert_eq!(vault.root, v.0.path());
        assert!(vault.holds(&v.path("HOME.md")));
        assert!(!vault.holds(Path::new("/elsewhere/x.md")));
    }

    #[test]
    fn wiki_links_find_notes_by_name_or_path() {
        let v = TempVault::empty(
            "vault-names",
            &[
                "HOME.md",
                "work/AFC/README.md",
                "personal/README.md",
                "work/Plan.md",
            ],
        );
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        // By name, ignoring case.
        assert_eq!(
            vault.follow(&wiki("plan"), &home),
            note(v.path("work/Plan.md"), None)
        );
        // By path from the top, and by the end of a path.
        assert_eq!(
            vault.follow(&wiki("work/AFC/README"), &home),
            note(v.path("work/AFC/README.md"), None)
        );
        assert_eq!(
            vault.follow(&wiki("AFC/README"), &home),
            note(v.path("work/AFC/README.md"), None)
        );
        // A shared name goes to the one nearest the linking note.
        assert_eq!(
            vault.follow(&wiki("README"), &v.path("personal/x.md")),
            note(v.path("personal/README.md"), None)
        );
        assert_eq!(
            vault.follow(&wiki("Nope"), &home),
            Target::Missing("Nope".into())
        );
    }

    #[test]
    fn headings_and_block_references() {
        let v = TempVault::empty("vault-headings", &["HOME.md", "Plan.md"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        assert_eq!(
            vault.follow(&wiki("Plan#Next steps"), &home),
            note(v.path("Plan.md"), Some("#Next steps"))
        );
        assert_eq!(
            vault.follow(&wiki("#Tasks"), &home),
            Target::Heading("#Tasks".into())
        );
        assert_eq!(
            vault.follow(&wiki("Plan#^abc123"), &home),
            note(v.path("Plan.md"), None)
        );
        // A backslash ending a name is kept: the parser has already dropped
        // the one that escapes an alias's pipe.
        assert_eq!(
            vault.follow(&wiki("Nope\\"), &home),
            Target::Missing("Nope\\".into())
        );
        // Spaces around the name and before the heading are dropped.
        assert_eq!(
            vault.follow(&wiki(" Plan #Next steps "), &home),
            note(v.path("Plan.md"), Some("#Next steps"))
        );
        assert!(heading_matches("✅ Next steps!", "next-steps"));
        assert!(!heading_matches("Next", "next-steps"));
    }

    #[test]
    fn markdown_links_are_relative_and_web_links_go_out() {
        let v = TempVault::empty(
            "vault-relative",
            &["a/HOME.md", "a/My Note.md", "a/doc.pdf"],
        );
        let vault = Vault::for_file(&v.path("a/HOME.md"));
        let home = v.path("a/HOME.md");
        assert_eq!(
            vault.follow(&"My%20Note.md#Part%20two".into(), &home),
            note(v.path("a/My Note.md"), Some("Part two"))
        );
        assert_eq!(
            vault.follow(&"My%20Note".into(), &home),
            note(v.path("a/My Note.md"), None)
        );
        assert_eq!(
            vault.follow(&"doc.pdf".into(), &home),
            Target::Other(v.path("a/doc.pdf"))
        );
        assert_eq!(
            vault.follow(&"https://x.org/a#b".into(), &home),
            Target::Web("https://x.org/a#b".into())
        );
    }

    #[test]
    fn embedded_images_are_found_in_the_vault() {
        let v = TempVault::empty("vault-embeds", &["HOME.md", "attachments/pic.png"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let mut doc = crate::doc::parse("![[pic.png|300]]\n\n- ![[gone.png]]\n");
        vault.resolve_embeds(&mut doc.blocks, &v.path("HOME.md"));
        let BlockKind::Image { src, wiki, .. } = &doc.blocks[0].kind else {
            panic!("not an image: {:?}", doc.blocks[0]);
        };
        assert_eq!(Path::new(src), v.path("attachments/pic.png"));
        assert!(!wiki);
        // Spaces around the name and a fragment after it are dropped.
        let mut doc = crate::doc::parse("![[ pic.png #small|300]]\n");
        vault.resolve_embeds(&mut doc.blocks, &v.path("HOME.md"));
        let BlockKind::Image { src, .. } = &doc.blocks[0].kind else {
            panic!("not an image: {:?}", doc.blocks[0]);
        };
        assert_eq!(Path::new(src), v.path("attachments/pic.png"));
    }

    fn md(dest: &str) -> Link {
        dest.into()
    }

    #[test]
    fn a_wiki_link_with_a_heading_and_a_block_reference() {
        let v = TempVault::empty("vault-wikihb", &["HOME.md", "Plan.md"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        // A block reference after a heading goes to the heading.
        assert_eq!(
            vault.follow(&wiki("Plan#Goals#^abc"), &home),
            note(v.path("Plan.md"), Some("#Goals"))
        );
        assert_eq!(
            vault.follow(&md("Plan.md#Goals#^abc"), &home),
            note(v.path("Plan.md"), Some("Goals"))
        );
        assert_eq!(
            vault.follow(&wiki("#Goals#^abc"), &home),
            Target::Heading("#Goals".into())
        );
        // With no heading before it, the whole link is a block reference.
        assert_eq!(
            vault.follow(&wiki("Plan##^abc"), &home),
            note(v.path("Plan.md"), None)
        );
        // An empty heading is no heading.
        assert_eq!(
            vault.follow(&wiki("Plan#"), &home),
            note(v.path("Plan.md"), None)
        );
        // A block reference alone in the open note goes to the note itself.
        assert_eq!(
            vault.follow(&wiki("#^abc"), &home),
            note(home.clone(), None)
        );
        assert_eq!(vault.follow(&wiki("#"), &home), note(home.clone(), None));
        // Wiki headings are not percent-decoded.
        assert_eq!(
            vault.follow(&wiki("#100%25"), &home),
            Target::Heading("#100%25".into())
        );
    }

    #[test]
    fn block_references_and_spaces_are_found_after_decoding() {
        let v = TempVault::empty("vault-decodeorder", &["HOME.md", "Plan.md"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        let plan = v.path("Plan.md");
        // An encoded `^` still makes a block reference.
        assert_eq!(
            vault.follow(&md("Plan.md#%5Eabc"), &home),
            note(plan.clone(), None)
        );
        // An encoded `#^` after a heading is cut like a plain one.
        assert_eq!(
            vault.follow(&md("Plan.md#Goals%23%5Eabc"), &home),
            note(plan.clone(), Some("Goals"))
        );
        assert_eq!(
            vault.follow(&md("#Goals%23%5Eabc"), &home),
            Target::Heading("Goals".into())
        );
        // Space before the block reference is not part of the heading.
        assert_eq!(
            vault.follow(&wiki("Plan#Goals #^abc"), &home),
            note(plan.clone(), Some("#Goals"))
        );
        assert_eq!(
            vault.follow(&md("Plan.md#Goals%20#^abc"), &home),
            note(plan, Some("Goals"))
        );
    }

    #[test]
    fn a_markdown_link_to_a_heading_in_the_open_note() {
        let v = TempVault::empty("vault-mdheading", &["HOME.md"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        assert_eq!(
            vault.follow(&md("#Part%20two"), &home),
            Target::Heading("Part two".into())
        );
        assert_eq!(vault.follow(&md("#^blk"), &home), note(home.clone(), None));
        assert_eq!(vault.follow(&md("  "), &home), note(home, None));
    }

    #[test]
    fn web_and_mail_links_are_not_looked_up() {
        let v = TempVault::empty("vault-web", &["HOME.md"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        for dest in [
            "http://example.com",
            "https://example.com/a%20b#frag",
            "obsidian://open?vault=x",
            "mailto:me@example.com",
            "MAILTO:me@example.com",
            "HTTPS://Example.com",
        ] {
            assert_eq!(vault.follow(&md(dest), &home), Target::Web(dest.into()));
        }
        // Surrounding space is trimmed.
        assert_eq!(
            vault.follow(&md("  https://x.org  "), &home),
            Target::Web("https://x.org".into())
        );
        // A wiki link is always a note name, even one that looks like an address.
        assert_eq!(
            vault.follow(&wiki("https://x.org"), &home),
            Target::Missing("https://x.org".into())
        );
        // A scheme must be letters only, so this is a path.
        assert_eq!(
            vault.follow(&md("a1b://x"), &home),
            Target::Missing("a1b://x".into())
        );
        assert_eq!(
            vault.follow(&md("://x"), &home),
            Target::Missing("://x".into())
        );
    }

    #[test]
    fn links_to_files_that_are_not_notes() {
        let v = TempVault::empty(
            "vault-other",
            &[
                "HOME.md",
                "docs/spec.pdf",
                "img/pic.png",
                "Old.markdown",
                "data.csv",
            ],
        );
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        assert_eq!(
            vault.follow(&wiki("spec.pdf"), &home),
            Target::Other(v.path("docs/spec.pdf"))
        );
        assert_eq!(
            vault.follow(&wiki("pic.png"), &home),
            Target::Other(v.path("img/pic.png"))
        );
        assert_eq!(
            vault.follow(&wiki("data.csv#x"), &home),
            Target::Other(v.path("data.csv"))
        );
        assert_eq!(
            vault.follow(&md("docs/spec.pdf"), &home),
            Target::Other(v.path("docs/spec.pdf"))
        );
        assert_eq!(
            vault.follow(&md("img/pic.png"), &home),
            Target::Other(v.path("img/pic.png"))
        );
        // `.markdown` is a note too.
        assert_eq!(
            vault.follow(&md("Old.markdown"), &home),
            note(v.path("Old.markdown"), None)
        );
        assert_eq!(
            vault.follow(&wiki("Old.markdown"), &home),
            note(v.path("Old.markdown"), None)
        );
    }

    #[test]
    fn missing_notes_report_what_was_looked_for() {
        let v = TempVault::empty("vault-missing", &["HOME.md", "docs/a.md"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        assert_eq!(
            vault.follow(&md("nope.md#Head"), &home),
            Target::Missing("nope.md".into())
        );
        // The name is shown as written, not decoded.
        assert_eq!(
            vault.follow(&md("no%20pe"), &home),
            Target::Missing("no%20pe".into())
        );
        assert_eq!(
            vault.follow(&wiki("docs/zzz"), &home),
            Target::Missing("docs/zzz".into())
        );
        // A path that exists only by its end in another folder is not a match.
        assert_eq!(
            vault.follow(&wiki("other/a"), &home),
            Target::Missing("other/a".into())
        );
        // A markdown link is relative to the note, not looked up by name.
        assert_eq!(
            vault.follow(&md("a.md"), &home),
            Target::Missing("a.md".into())
        );
        // A dotted name with no known extension gets `.md` added.
        assert_eq!(
            vault.follow(&wiki("v1.2 notes"), &home),
            Target::Missing("v1.2 notes".into())
        );
        // A directory is not a note.
        assert_eq!(
            vault.follow(&md("docs"), &home),
            Target::Missing("docs".into())
        );
    }

    #[test]
    fn markdown_links_go_up_folders_and_decode_escapes() {
        let v = TempVault::empty(
            "vault-up",
            &["a/b/HOME.md", "a/Top.md", "a/b/caf\u{e9}.md", "a/b/100%.md"],
        );
        let vault = Vault::for_file(&v.path("a/b/HOME.md"));
        let home = v.path("a/b/HOME.md");
        assert_eq!(
            vault.follow(&md("../Top"), &home),
            note(v.path("a/b/../Top.md"), None)
        );
        assert_eq!(
            vault.follow(&md("caf%C3%A9.md"), &home),
            note(v.path("a/b/caf\u{e9}.md"), None)
        );
        // Bad escapes are kept as written.
        assert_eq!(
            vault.follow(&md("100%.md"), &home),
            note(v.path("a/b/100%.md"), None)
        );
        assert_eq!(
            vault.follow(&md("100%zz.md"), &home),
            Target::Missing("100%zz.md".into())
        );
        // Escapes that are not UTF-8 are kept as written.
        assert_eq!(percent_decode("%ff%fe"), "%ff%fe");
        assert_eq!(percent_decode("a%2"), "a%2");
        // A sign is not a hex digit, though `from_str_radix` takes one.
        assert_eq!(percent_decode("a%+1b"), "a%+1b");
        assert_eq!(percent_decode("%-1"), "%-1");
        assert_eq!(percent_decode("%"), "%");
    }

    #[test]
    fn a_name_shared_by_notes_goes_to_the_nearest_folder() {
        let v = TempVault::empty(
            "vault-clash",
            &[
                "Idea.md",
                "work/Idea.md",
                "work/team/Idea.md",
                "work/team/sub/Note.md",
                "work/Other.md",
                "play/Idea.md",
            ],
        );
        let vault = Vault::for_file(&v.path("Idea.md"));
        // Sharing the most folders wins.
        assert_eq!(
            vault.follow(&wiki("Idea"), &v.path("work/team/sub/Note.md")),
            note(v.path("work/team/Idea.md"), None)
        );
        assert_eq!(
            vault.follow(&wiki("Idea"), &v.path("work/Other.md")),
            note(v.path("work/Idea.md"), None)
        );
        assert_eq!(
            vault.follow(&wiki("idea"), &v.path("play/x.md")),
            note(v.path("play/Idea.md"), None)
        );
        // From the top, the shortest path wins.
        assert_eq!(
            vault.follow(&wiki("Idea"), &v.path("Elsewhere.md")),
            note(v.path("Idea.md"), None)
        );
        // A path that is only the end of others picks by the same rule.
        assert_eq!(
            vault.follow(&wiki("team/Idea"), &v.path("play/x.md")),
            note(v.path("work/team/Idea.md"), None)
        );
        assert_eq!(
            vault.follow(&wiki("/work/Idea"), &v.path("play/x.md")),
            note(v.path("work/Idea.md"), None)
        );
    }

    #[test]
    fn a_path_is_tried_from_the_vault_top_then_the_linking_folder() {
        let v = TempVault::empty(
            "vault-paths",
            &["HOME.md", "sub/HOME2.md", "sub/x/Page.md", "x/Page.md"],
        );
        let vault = Vault::for_file(&v.path("HOME.md"));
        // From the top first.
        assert_eq!(
            vault.follow(&wiki("x/Page"), &v.path("sub/HOME2.md")),
            note(v.path("x/Page.md"), None)
        );
        // With `.md` written out it is found the same way.
        assert_eq!(
            vault.follow(&wiki("x/Page.md"), &v.path("sub/HOME2.md")),
            note(v.path("x/Page.md"), None)
        );
        // Names are trimmed.
        assert_eq!(
            vault.follow(&wiki(" x/Page "), &v.path("sub/HOME2.md")),
            note(v.path("x/Page.md"), None)
        );
    }

    #[test]
    fn a_path_relative_to_the_linking_folder_is_found_when_not_at_the_top() {
        let v = TempVault::empty("vault-rel", &["HOME.md", "sub/x/Page.md"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        assert_eq!(
            vault.follow(&wiki("x/Page"), &v.path("sub/y.md")),
            note(v.path("sub/x/Page.md"), None)
        );
    }

    #[test]
    fn skipped_folders_are_not_indexed() {
        let v = TempVault::empty(
            "vault-skip",
            &[
                "HOME.md",
                ".trash/Gone.md",
                ".git/Hidden.md",
                "node_modules/Dep.md",
                "target/Out.md",
                "kept/Kept.md",
            ],
        );
        let vault = Vault::for_file(&v.path("HOME.md"));
        let home = v.path("HOME.md");
        for name in ["Gone", "Hidden", "Dep", "Out"] {
            assert_eq!(
                vault.follow(&wiki(name), &home),
                Target::Missing(name.into())
            );
        }
        assert_eq!(
            vault.follow(&wiki("Kept"), &home),
            note(v.path("kept/Kept.md"), None)
        );
    }

    #[test]
    fn a_deleted_note_does_not_hide_another_of_its_name() {
        let files = ["a/HOME.md", "a/Plan.md", "b/Plan.md"];
        let v = TempVault::empty("vault-hidden", &files);
        let home = v.path("a/HOME.md");
        let vault = Vault::for_file(&home);
        assert_eq!(vault.wiki("Plan", &home), Some(v.path("a/Plan.md")));
        // The one in b is not of this name.
        assert_eq!(vault.wiki("c/a/Plan", &home), None);
        assert!(!vault.stale());
        std::fs::remove_file(v.path("a/Plan.md")).unwrap();
        assert_eq!(vault.wiki("Plan", &home), Some(v.path("b/Plan.md")));
        assert!(vault.stale());
    }

    #[test]
    fn a_large_vault_is_not_walked_again_for_a_link_that_is_not_found() {
        let v = TempVault::empty("vault-again", &["HOME.md"]);
        let mut vault = Vault::for_file(&v.path("HOME.md"));
        for (folders, again) in [(MAX_AGAIN - 1, true), (MAX_AGAIN, false)] {
            let one = HashMap::from([("home.md".into(), vec![v.path("HOME.md")])]);
            vault.index = OnceLock::from((one, folders));
            assert_eq!(vault.look_again(), again);
            assert_eq!(vault.index.get().is_none(), again);
        }
    }

    #[test]
    fn the_walk_stops_once_the_index_is_full() {
        // Two notes fill it, so the folders below are not read.
        let files = ["a.md", "b.md", "deep/c.md", "deep/er/d.md", "wide/e.md"];
        let v = TempVault::empty("vault-walk-stops", &files);
        let (index, read) = index_files(&v.0, 2);
        assert_eq!(index.values().map(Vec::len).sum::<usize>(), 2);
        assert_eq!(read, 1);
    }

    #[test]
    fn the_index_stops_at_max_files() {
        let v = TempVault::empty("vault-max-files", &["a.md", "b.md", "c.md", "d.md"]);
        let (index, read) = index_files(&v.0, 3);
        let indexed: usize = index.values().map(Vec::len).sum();
        assert_eq!(indexed, 3);
        // Only the vault's own folder: `.obsidian` is passed over.
        assert_eq!(read, 1);
    }

    #[test]
    fn a_note_outside_a_vault_looks_in_its_own_folder_and_below() {
        // Removes the folder on drop, even when an assertion fails.
        let root = crate::testdir::TempDir::new("vault-novault");
        std::fs::create_dir_all(root.join("notes/deep")).unwrap();
        std::fs::write(root.join("notes/a.md"), "").unwrap();
        std::fs::write(root.join("notes/deep/b.md"), "").unwrap();
        std::fs::write(root.join("above.md"), "").unwrap();
        let from = root.join("notes/a.md");
        let vault = Vault::for_file(&from);
        assert!(!root.join("notes/.obsidian").exists());
        assert!(vault.root.starts_with(&root));
        assert_eq!(vault.root, root.join("notes"));
        assert!(vault.holds(&root.join("notes/deep/b.md")));
        assert!(!vault.holds(&root.join("above.md")));
        assert_eq!(
            vault.follow(&wiki("b"), &from),
            note(root.join("notes/deep/b.md"), None)
        );
        assert_eq!(
            vault.follow(&wiki("above"), &from),
            Target::Missing("above".into())
        );
        // A markdown link can still reach above, relative to the note.
        assert_eq!(
            vault.follow(&md("../above.md"), &from),
            note(root.join("notes/../above.md"), None)
        );
    }

    #[test]
    fn a_bare_file_name_uses_the_current_folder() {
        let vault = Vault::for_file(Path::new("x.md"));
        assert!(vault.holds(Path::new("y.md")));
        assert_eq!(folder(Path::new("x.md")), PathBuf::from("."));
        assert_eq!(folder(Path::new("/")), PathBuf::from("."));
    }

    #[test]
    fn extensions_that_count_as_files() {
        assert!(has_extension("a.md"));
        assert!(has_extension("dir.v2/a.PDF"));
        assert!(has_extension("pic.JPG"));
        assert!(!has_extension("v1.2 notes"));
        assert!(!has_extension("dir.pdf/note"));
        assert!(!has_extension("plain"));
        assert!(is_markdown(Path::new("a.MD")));
        assert!(is_markdown(Path::new("a.Markdown")));
        assert!(!is_markdown(Path::new("a.txt")));
        assert!(!is_markdown(Path::new("md")));
    }

    #[test]
    fn heading_matches_ignores_case_spaces_and_punctuation() {
        assert!(heading_matches("My Heading", "my-heading"));
        assert!(heading_matches("Café au lait", "CAFÉ AU LAIT"));
        assert!(heading_matches("1. Intro", "1 intro"));
        assert!(!heading_matches("Anything", ""));
        assert!(!heading_matches("Anything", "---"));
        assert!(!heading_matches("", ""));
        assert!(!heading_matches("Intro two", "intro"));
    }

    /// The line of the heading in `md` that `#wanted` leads to.
    fn found<'a>(md: &'a str, wanted: &str) -> Option<&'a str> {
        let at = find_heading(&crate::doc::parse(md), wanted, true)?;
        md[at..].lines().next()
    }

    /// The number of the heading in `md` that `#wanted` leads to, from 1.
    fn nth(md: &str, wanted: &str) -> Option<usize> {
        let at = find_heading(&crate::doc::parse(md), wanted, true)?;
        Some(md[..at].matches("# ").count() + 1)
    }

    #[test]
    fn repeated_headings_are_numbered_as_on_github() {
        let md = "# Usage\n\n# Usage\n\n> # Usage\n\n# Other\n\n# Usage\n";
        assert_eq!(nth(md, "usage"), Some(1));
        assert_eq!(nth(md, "Usage"), Some(1));
        assert_eq!(nth(md, "usage-1"), Some(2));
        assert_eq!(nth(md, "usage-2"), Some(3));
        assert_eq!(nth(md, "usage-3"), Some(5));
        assert_eq!(nth(md, "usage-4"), None);
        // Punctuation is not in an address, so these repeat one another.
        let md = "# C\n\n# C#\n\n# C++\n";
        assert_eq!(nth(md, "c"), Some(1));
        assert_eq!(nth(md, "c-1"), Some(2));
        assert_eq!(nth(md, "c-2"), Some(3));
    }

    #[test]
    fn a_heading_that_ends_in_a_number_keeps_or_loses_its_address_as_on_github() {
        let md = "# Usage 1\n\n# Usage\n\n# Usage\n";
        assert_eq!(nth(md, "usage-1"), Some(1));
        assert_eq!(nth(md, "usage-2"), Some(3));
        // github-slugger's own cases, taken from GitHub.
        let md = "# echo\n\n# echo\n\n# echo 1\n\n# echo-1\n\n# echo\n";
        assert_eq!(nth(md, "echo-1"), Some(2));
        assert_eq!(nth(md, "echo-1-1"), Some(3));
        assert_eq!(nth(md, "echo-1-2"), Some(4));
        assert_eq!(nth(md, "echo-2"), Some(5));
    }

    #[test]
    fn a_nested_wiki_link_leads_to_the_heading_under_the_others() {
        let md = "# Two\n\n# One\n\n## Mid\n\n### Two\n\n## Three\n\n# Four\n\n## Two\n\n\
                  # One\n\n## Five\n";
        assert_eq!(nth(md, "#Two"), Some(1));
        assert_eq!(nth(md, "#One#Two"), Some(4));
        assert_eq!(nth(md, "#one # two"), Some(4));
        assert_eq!(nth(md, "#One#Mid#Two"), Some(4));
        assert_eq!(nth(md, "#Four#Two"), Some(7));
        // The second One.
        assert_eq!(nth(md, "#One#Five"), Some(9));
        // Not under it, under it in another order, or not there at all.
        assert_eq!(nth(md, "#Three#Two"), None);
        assert_eq!(nth(md, "#Mid#One#Two"), None);
        assert_eq!(nth(md, "#Two#Two"), None);
        assert_eq!(nth(md, "#One#Six"), None);
        // Only in a wiki link.
        assert_eq!(nth(md, "One#Two"), None);
    }

    #[test]
    fn a_nested_wiki_link_finds_the_exact_heading_before_a_loose_match() {
        let md = "# C++\n\n## Use!\n\n## Use\n\n# C\n\n## Use\n\n# D!\n\n## Use\n";
        assert_eq!(nth(md, "#C#Use"), Some(5));
        assert_eq!(nth(md, "#C++#Use"), Some(3));
        assert_eq!(nth(md, "#D#use"), Some(7));
    }

    #[test]
    fn a_wiki_link_to_a_heading_with_a_hash_leads_to_it() {
        let md = "# C\n\n# C# notes\n\n## F#\n\n### Two\n";
        for whole in ["#C# notes", "#c#notes", "#C#notes!", "#C notes"] {
            assert_eq!(found(md, whole), Some("# C# notes"), "{whole}");
        }
        assert_eq!(found(md, "#F#"), Some("## F#"));
        assert_eq!(found(md, "#F##Two"), Some("### Two"));
        assert_eq!(found(md, "#C notes#Two"), Some("### Two"));
        // Its exact text comes first, then a heading under another, and then
        // a loose match.
        let md = "# C\n\n## notes\n\n# C# notes\n\n# Issue\n\n## 1\n\n# Issue #1\n";
        assert_eq!(found(md, "#C# notes"), Some("# C# notes"));
        assert_eq!(found(md, "#C#notes"), Some("## notes"));
        assert_eq!(found(md, "#Issue#1"), Some("## 1"));
        assert_eq!(found(md, "#Issue #1"), Some("# Issue #1"));
    }

    #[test]
    fn a_heading_in_a_quote_does_not_end_the_section_around_it() {
        let md = "## One\n\n> # Note\n>\n> ## In\n\n### Two\n";
        assert_eq!(found(md, "#One#Two"), Some("### Two"));
        assert_eq!(found(md, "#One#Note#In"), Some("## In"));
        assert_eq!(found(md, "#Note#Two"), None);
    }

    #[test]
    fn a_tags_name_is_found_only_with_the_headings_inside_blocks() {
        let doc = crate::doc::parse("<a name=\"x\"></a>\n\n> # Note\n");
        for (wanted, at) in [("x", 0), ("note", 20)] {
            assert_eq!(find_heading(&doc, wanted, true), Some(at));
            assert_eq!(find_heading(&doc, wanted, false), None);
        }
    }

    #[test]
    fn an_exact_heading_wins_over_an_earlier_loose_match() {
        let md = "# v1.10\n\n# v11.0\n\n# C++\n\n# C\n\n# Foo-bar\n\n# Foobar\n";
        assert_eq!(found(md, "v11.0"), Some("# v11.0"));
        assert_eq!(found(md, "v1.10"), Some("# v1.10"));
        assert_eq!(found(md, "C"), Some("# C"));
        // On GitHub "C++" has the address `c` here, and "C" has `c-1`.
        assert_eq!(found(md, "c"), Some("# C++"));
        assert_eq!(found(md, "c-1"), Some("# C"));
        assert_eq!(found(md, "c++"), Some("# C++"));
        assert_eq!(found(md, "foobar"), Some("# Foobar"));
        // The first of several loose matches.
        assert_eq!(found(md, "foo bar"), Some("# Foo-bar"));
    }

    #[test]
    fn addresses_keep_what_github_keeps() {
        let of = |heading: &str| {
            let mut all = Vec::new();
            let md = format!("# {heading}\n");
            let doc = crate::doc::parse(&md);
            headings(&md, &[&doc.blocks[0]], false, None, &mut all);
            all.remove(0).address
        };
        assert_eq!(of("Foo & Bar"), "foo--bar");
        assert_eq!(of("snake_case: a.b"), "snake_case-ab");
        assert_eq!(of("Привет 日本語"), "привет-日本語");
        assert_eq!(of("हिन्दी"), "हिन्दी");
        assert_eq!(of("\u{1f389} Release"), "-release");
        assert_eq!(of("Area in m²"), "area-in-m");
        assert_eq!(of("½ ① 5₂"), "--5");
        assert_eq!(of("Ⅳ ٣ ３ 〇"), "ⅳ-٣-３-〇");
        assert_eq!(of("![logo [x]](logo.png) Setup"), "-setup");
        assert_eq!(of("<img src=\"a.png\" alt=\"b\"> Setup"), "-setup");
        assert_eq!(of("<font color=\"red\">Red</font> hat"), "red-hat");
        assert_eq!(of("`Vec<u8>` and Vec&lt;T&gt; \\<b>"), "vecu8-and-vect-b");
        assert_eq!(of("The \\[image: x] tag"), "the-image-x-tag");
        // One typed as a shortcode, twice.
        let md = "# :tada: Release\n\n# :tada: Release\n";
        assert_eq!(nth(md, "#tada: release"), Some(1));
        assert_eq!(nth(md, "tada-release"), Some(1));
        assert_eq!(nth(md, "tada-release-1"), Some(2));
    }

    #[test]
    fn embeds_inside_quotes_and_lists_are_resolved() {
        let v = TempVault::empty("vault-nested", &["HOME.md", "pics/a.png", "pics/b.png"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let mut doc = crate::doc::parse("> ![[a.png]]\n\n- ![[b.png]]\n\n![](web.png)\n");
        vault.resolve_embeds(&mut doc.blocks, &v.path("HOME.md"));
        let srcs = srcs(&doc.blocks);
        assert_eq!(
            srcs,
            [
                (v.path("pics/a.png").to_string_lossy().to_string(), false),
                (v.path("pics/b.png").to_string_lossy().to_string(), false),
                ("web.png".to_string(), false),
            ]
        );
    }

    fn srcs(blocks: &[Block]) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        for block in blocks {
            match &block.kind {
                BlockKind::Image { src, wiki, .. } => out.push((src.clone(), *wiki)),
                BlockKind::Quote(inner)
                | BlockKind::Callout { blocks: inner, .. }
                | BlockKind::Details { blocks: inner, .. } => out.extend(srcs(inner)),
                BlockKind::List { items, .. } => {
                    for item in items {
                        out.extend(srcs(&item.blocks));
                    }
                }
                BlockKind::Definition { definitions, .. } => {
                    for details in definitions {
                        out.extend(srcs(details));
                    }
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn embeds_in_definitions_are_resolved_and_plain_images_are_not() {
        let v = TempVault::empty("vault-definitions", &["HOME.md", "pics/a.png", "b.png"]);
        let vault = Vault::for_file(&v.path("HOME.md"));
        let mut doc = crate::doc::parse("Term\n: ![[a.png]]\n\n![](b.png)\n");
        vault.resolve_embeds(&mut doc.blocks, &v.path("HOME.md"));
        assert_eq!(
            srcs(&doc.blocks),
            [
                (v.path("pics/a.png").to_string_lossy().to_string(), false),
                // A markdown image is read beside the note, as written.
                ("b.png".to_string(), false),
            ]
        );
    }

    #[test]
    fn fuzz_links() {
        let vault = TempVault::new(
            "vault-fuzz",
            &[
                ("main.md", ""),
                ("b.md", "# Heading\n"),
                ("a b.md", ""),
                ("sub/c.md", ""),
                ("日本.md", ""),
                ("a.png", ""),
            ],
        );
        let from = vault.path("main.md");
        let v = Vault::for_file(&from);
        const PARTS: &[&str] = &[
            "%",
            "%2",
            "%20",
            "%ff",
            "%e6%97%a5",
            "%+1",
            "日",
            "/",
            "..",
            "#",
            "^",
            "#^id",
            " ",
            ".",
            "md",
            "b",
            "sub/c",
            "a.png",
            "://",
            "mailto:",
            "\0",
            "?",
            "\\",
            "İ",
        ];
        let dest = |rng: &mut fuzz::Rng| {
            let start = rng.pick(fuzz::DESTS).to_string();
            (0..rng.below(6)).fold(start, |dest, _| dest + rng.pick(PARTS))
        };
        fuzz::run(1000, dest, |_, dest| {
            let decoded = percent_decode(dest);
            assert!(decoded.len() <= dest.len(), "decoding made it longer");
            for wiki in [false, true] {
                let dest = dest.clone();
                let target = v.follow(&Link { dest, wiki }, &from);
                if let Target::Note { path, .. } | Target::Other(path) = target {
                    assert!(path.is_file(), "leads to {path:?}, which is not there");
                }
            }
            heading_matches(dest, &decoded);
            is_image(dest);
        });
    }
}
