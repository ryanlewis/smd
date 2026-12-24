//! Notes embedded in notes: an Obsidian `![[note]]` alone in a paragraph is
//! shown as the note's blocks in place, and `![[note#Heading]]` as that
//! heading's section. An embed of a block, `![[note#^id]]`, shows the whole
//! note. One that cannot be found, that would embed a note already being
//! embedded, or that is deeper than [`MAX_DEPTH`] stays a link.

use std::path::{Path, PathBuf};

use crate::doc::{self, Block, BlockKind, Callout, Document, Inline, Link};
use crate::images;
use crate::theme::Theme;
use crate::vault::{self, Target, Vault};

/// The most notes nested inside one another below the note shown.
pub const MAX_DEPTH: usize = 3;

/// Swap each lone note embed in `doc`, the note at `path`, for the note.
pub fn embed_notes(vault: &Vault, doc: &mut Document, path: &Path, theme: Option<Theme>) {
    let mut embedder = Embedder {
        vault,
        theme,
        host: path,
        seen: vec![same_file(path)],
    };
    embedder.embed_in(&mut doc.blocks, &doc.source, path);
}

struct Embedder<'a> {
    vault: &'a Vault,
    theme: Option<Theme>,
    /// The note shown, as it was named.
    host: &'a Path,
    /// The notes being embedded, the note shown first.
    seen: Vec<PathBuf>,
}

impl Embedder<'_> {
    fn embed_in(&mut self, blocks: &mut [Block], source: &str, from: &Path) {
        for block in blocks {
            if let Some((title, link)) = lone_embed(block, source) {
                if let Some(doc) = self.embedded(&link, from) {
                    block.kind = BlockKind::Embed { title, link, doc };
                }
                continue;
            }
            match &mut block.kind {
                BlockKind::Quote(inner)
                | BlockKind::Callout { blocks: inner, .. }
                | BlockKind::Details { blocks: inner, .. } => self.embed_in(inner, source, from),
                BlockKind::List { items, .. } => {
                    for item in items {
                        self.embed_in(&mut item.blocks, source, from);
                    }
                }
                BlockKind::Definition { definitions, .. } => {
                    for details in definitions {
                        self.embed_in(details, source, from);
                    }
                }
                _ => {}
            }
        }
    }

    /// The note, or its section, that `link` in the note at `from` embeds,
    /// parsed, with its own embeds swapped in and its links and images made
    /// to work from the note shown.
    fn embedded(&mut self, link: &Link, from: &Path) -> Option<Document> {
        if self.seen.len() > MAX_DEPTH {
            return None;
        }
        let Target::Note { path, heading } = self.vault.follow(link, from) else {
            return None;
        };
        let path = absolute(path);
        let file = same_file(&path);
        if self.seen.contains(&file) {
            return None;
        }
        let text = std::fs::read_to_string(&path).ok()?;
        let mut doc = doc::parse_for(&text, self.theme);
        doc.blocks
            .retain(|b| !matches!(b.kind, BlockKind::Frontmatter(_)));
        if let Some(heading) = heading {
            let at = vault::find_heading(&doc, &heading, false)?;
            doc.blocks = section(std::mem::take(&mut doc.blocks), at)?;
        }
        self.seen.push(file);
        self.embed_in(&mut doc.blocks, &doc.source, &path);
        self.seen.pop();
        self.rebase(&mut doc.blocks, &path);
        Some(doc)
    }

    /// Point the links and images in blocks from the note at `from` at what
    /// they lead to there, so they lead to the same place from the note
    /// shown.
    fn rebase(&self, blocks: &mut [Block], from: &Path) {
        for block in blocks {
            match &mut block.kind {
                BlockKind::Paragraph(content) | BlockKind::Heading { content, .. } => {
                    self.rebase_links(content, from);
                }
                BlockKind::Image { src, wiki, .. } => {
                    let found = if *wiki {
                        self.vault.wiki(src, from)
                    } else {
                        is_relative(src).then(|| folder(from).join(&*src))
                    };
                    if let Some(path) = found {
                        *src = absolute(path).to_string_lossy().into_owned();
                        *wiki = false;
                    }
                }
                BlockKind::Table { rows, .. } => {
                    for cell in rows.iter_mut().flatten() {
                        self.rebase_links(cell, from);
                    }
                }
                BlockKind::Quote(inner) => self.rebase(inner, from),
                BlockKind::Callout {
                    callout: Callout { title: head, .. },
                    blocks: inner,
                }
                | BlockKind::Details {
                    summary: head,
                    blocks: inner,
                    ..
                } => {
                    self.rebase_links(head, from);
                    self.rebase(inner, from);
                }
                BlockKind::List { items, .. } => {
                    for item in items {
                        self.rebase(&mut item.blocks, from);
                    }
                }
                BlockKind::Definition { term, definitions } => {
                    self.rebase_links(term, from);
                    for details in definitions {
                        self.rebase(details, from);
                    }
                }
                // Its own blocks were rebased on its own note.
                BlockKind::Embed { link, .. } => *link = self.rebased(link, from),
                _ => {}
            }
        }
    }

    /// Point the links in `content` from the note at `from` at what they
    /// lead to there.
    fn rebase_links(&self, content: &mut [Inline], from: &Path) {
        for inline in content {
            if let Inline::Text { style, .. } = inline
                && let Some(link) = &mut style.link
            {
                *link = self.rebased(link, from);
            }
        }
    }

    /// `link` in the note at `from` as a path to the file it leads to, with
    /// the heading, if any. A link back to the note shown leads into it, as
    /// that note's own links do. A web address is kept, and so is a wiki
    /// link that leads nowhere, which leads nowhere from any note in the
    /// vault.
    fn rebased(&self, link: &Link, from: &Path) -> Link {
        let (path, heading) = match self.vault.follow(link, from) {
            Target::Note { path, heading } => (path, heading),
            Target::Heading(heading) => (from.to_path_buf(), Some(heading)),
            Target::Other(path) => (path, None),
            Target::Missing(name) if !link.wiki => (folder(from).join(name), None),
            Target::Web(_) | Target::Missing(_) => return link.clone(),
        };
        // `follow` decodes these, and takes a `#` as the start of a heading.
        let encode = |s: &str| s.replace('%', "%25");
        let mut dest = if same_file(&path) == self.seen[0] {
            match &heading {
                Some(_) => String::new(),
                None => self
                    .host
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            }
        } else {
            absolute(path).to_string_lossy().into_owned()
        };
        dest = encode(&dest).replace('#', "%23");
        if let Some(heading) = heading {
            dest.push('#');
            dest.push_str(&encode(&heading));
        }
        Link { dest, wiki: false }
    }
}

/// The text and link of a paragraph that is nothing but one `![[note]]`.
fn lone_embed(block: &Block, source: &str) -> Option<(String, Link)> {
    let BlockKind::Paragraph(content) = &block.kind else {
        return None;
    };
    // A paragraph in a callout can start at its line's quote marker.
    let written = source.get(block.span.clone())?.trim();
    let written = written.trim_start_matches(|c: char| c == '>' || c.is_whitespace());
    let inside = written.strip_prefix("![[")?.strip_suffix("]]")?;
    if inside.contains("[[") || inside.contains("]]") {
        return None;
    }
    let mut link: Option<&Link> = None;
    let mut title = String::new();
    for inline in content {
        let Inline::Text { text, style } = inline else {
            return None;
        };
        let this = style.link.as_ref().filter(|l| l.wiki)?;
        if link.is_some_and(|l| l != this) {
            return None;
        }
        link = Some(this);
        title.push_str(text);
    }
    Some((title, link?.clone()))
}

/// The heading that starts at `at` in the source and the blocks under it, up
/// to the next heading as high or higher.
fn section(blocks: Vec<Block>, at: usize) -> Option<Vec<Block>> {
    let level = |b: &Block| match &b.kind {
        BlockKind::Heading { level, .. } => Some(*level),
        _ => None,
    };
    let start = blocks
        .iter()
        .position(|b| b.span.start == at && level(b).is_some())?;
    let top = level(&blocks[start])?;
    let mut out: Vec<Block> = blocks.into_iter().skip(start).collect();
    let end = out[1..]
        .iter()
        .position(|b| level(b).is_some_and(|l| l <= top))
        .map_or(out.len(), |i| i + 1);
    out.truncate(end);
    Some(out)
}

fn is_relative(src: &str) -> bool {
    images::is_local(src) && Path::new(src).is_relative()
}

fn folder(file: &Path) -> &Path {
    file.parent().unwrap_or(Path::new("."))
}

fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// The same path for any way of naming one file, to spot a loop.
fn same_file(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| absolute(path.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::Images;
    use crate::render::render;

    use crate::testdir::TempVault;

    impl TempVault {
        /// The note `file`, parsed with its embeds swapped in.
        fn open(&self, file: &str) -> Document {
            let path = self.0.join(file);
            let source = std::fs::read_to_string(&path).unwrap();
            let vault = Vault::for_file(&path);
            let mut doc = doc::parse(&source);
            embed_notes(&vault, &mut doc, &path, None);
            doc
        }

        /// The note `file` as plain lines.
        fn lines(&self, file: &str) -> Vec<String> {
            let doc = self.open(file);
            render(&doc, 40, &Images::new((8, 16)))
                .lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        }
    }

    #[test]
    fn a_lone_embed_shows_the_note_in_a_frame_without_its_frontmatter() {
        let v = TempVault::new(
            "embed-lone",
            &[
                ("a.md", "Before\n\n![[b]]\n\nAfter"),
                ("b.md", "---\ntags: [x]\n---\n# B\n\nBody"),
            ],
        );
        assert_eq!(
            v.lines("a.md"),
            [
                "Before", "", "╭─ b", "│ B", "│", "│ Body", "╰─", "", "After"
            ]
        );
    }

    #[test]
    fn a_note_with_a_byte_order_mark_is_embedded_as_without() {
        let b = "\u{feff}# One\n\nx\n\n## Two\n\ny\n";
        let files = [("a.md", "![[b]]\n\n![[b#One]]"), ("b.md", b)];
        let v = TempVault::new("embed-bom", &files);
        let one = ["│ One", "│", "│ x", "│", "│ Two", "│", "│ y", "╰─"];
        let lines = v.lines("a.md");
        assert_eq!(lines[1..9], one);
        assert_eq!(lines[11..], one);
    }

    #[test]
    fn a_heading_embed_shows_only_its_section() {
        let v = TempVault::new(
            "embed-section",
            &[
                ("a.md", "![[b#Two]]"),
                (
                    "b.md",
                    "# One\n\nx\n\n## Two\n\ny\n\n### Deeper\n\nz\n\n## Three\n\nw",
                ),
            ],
        );
        let doc = v.open("a.md");
        let BlockKind::Embed { title, doc, .. } = &doc.blocks[0].kind else {
            panic!("not embedded: {:?}", doc.blocks);
        };
        assert_eq!(title, "b#Two");
        let text: Vec<&str> = doc
            .blocks
            .iter()
            .map(|b| doc.source[b.span.clone()].trim())
            .collect();
        assert_eq!(text, ["## Two", "y", "### Deeper", "z"]);
    }

    #[test]
    fn a_nested_heading_embed_shows_the_section_under_the_first() {
        let b = "# Two\n\nx\n\n# One\n\n## Two\n\ny\n\n### Deeper\n\n## Three\n\nz\n";
        let v = TempVault::new(
            "embed-nested",
            &[("a.md", "![[b#One#Two]]\n\n![[b#Three#Two]]"), ("b.md", b)],
        );
        let doc = v.open("a.md");
        let BlockKind::Embed { doc: shown, .. } = &doc.blocks[0].kind else {
            panic!("not embedded: {:?}", doc.blocks);
        };
        let text = shown
            .blocks
            .iter()
            .map(|b| shown.source[b.span.clone()].trim());
        assert_eq!(text.collect::<Vec<_>>(), ["## Two", "y", "### Deeper"]);
        // One that is not found stays a link.
        assert!(matches!(doc.blocks[1].kind, BlockKind::Paragraph(_)));
    }

    #[test]
    fn a_heading_embed_finds_the_heading_a_link_would() {
        let v = TempVault::new(
            "embed-numbered",
            &[
                (
                    "a.md",
                    "![[b#usage-2]]\n\n![[b#v11.0]]\n\n![[b#Usage]]\n\n![[b#step-1]]\n",
                ),
                (
                    "b.md",
                    "> # Usage\n\n# Usage\n\none\n\n# Usage\n\ntwo\n\n\
                     # v1.10\n\nold\n\n# v11.0\n\nnew\n\n\
                     # step\n\n# step\n\n# step-1\n\nthree\n",
                ),
            ],
        );
        let doc = v.open("a.md");
        let last = |i: usize| match &doc.blocks[i].kind {
            BlockKind::Embed { doc, .. } => {
                doc.source[doc.blocks.last().unwrap().span.clone()].trim()
            }
            other => panic!("not embedded: {other:?}"),
        };
        assert_eq!(last(0), "two");
        assert_eq!(last(1), "new");
        // One in a quote has no section, so the first that has is shown.
        assert_eq!(last(2), "one");
        // The text itself comes before a number for a repeat.
        assert_eq!(last(3), "three");
    }

    #[test]
    fn a_named_html_tag_beside_an_embed_leaves_it_embedded() {
        for (i, item) in ["<a name=\"x\"></a>![[b]]", "![[b]]<a id=\"x\"></a>"]
            .iter()
            .enumerate()
        {
            let v = TempVault::new(
                &format!("embed-named-{i}"),
                &[("a.md", &format!("- one\n- {item}\n")), ("b.md", "Body")],
            );
            let doc = v.open("a.md");
            let inner = doc.blocks[0].inner();
            assert!(matches!(inner[1].kind, BlockKind::Embed { .. }), "{item}");
            let at = vault::find_heading(&doc, "x", true).unwrap();
            assert_eq!(doc.block_start(at), Some(inner[1].span.start), "{item}");
        }
    }

    #[test]
    fn what_cannot_be_embedded_stays_a_link() {
        let v = TempVault::new(
            "embed-links",
            &[
                (
                    "a.md",
                    "![[gone]]\n\n![[b#Nowhere]]\n\nsee ![[b]] here\n\n![[a]]\n\n![[b]] ![[b]]",
                ),
                ("b.md", "# B"),
            ],
        );
        let doc = v.open("a.md");
        assert_eq!(doc.blocks.len(), 5);
        for block in &doc.blocks {
            assert!(matches!(block.kind, BlockKind::Paragraph(_)), "{block:?}");
        }
    }

    #[test]
    fn a_block_embed_shows_the_whole_note() {
        let v = TempVault::new(
            "embed-block",
            &[("a.md", "![[b#^id]]"), ("b.md", "x\n\ny ^id")],
        );
        let doc = v.open("a.md");
        let BlockKind::Embed { doc, .. } = &doc.blocks[0].kind else {
            panic!("not embedded");
        };
        assert_eq!(doc.blocks.len(), 2);
    }

    /// How deep the embeds go from the note's first block.
    fn depth(blocks: &[Block]) -> usize {
        match blocks.first().map(|b| &b.kind) {
            Some(BlockKind::Embed { doc, .. }) => 1 + depth(&doc.blocks),
            _ => 0,
        }
    }

    #[test]
    fn a_loop_of_embeds_stops_at_the_note_it_started_from() {
        let v = TempVault::new("embed-loop", &[("a.md", "![[b]]"), ("b.md", "![[a]]")]);
        assert_eq!(depth(&v.open("a.md").blocks), 1);
    }

    #[test]
    fn embeds_nest_no_deeper_than_the_cap() {
        let files: Vec<(String, String)> = (0..6)
            .map(|i| (format!("n{i}.md"), format!("![[n{}]]", i + 1)))
            .collect();
        let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (&a[..], &b[..])).collect();
        let v = TempVault::new("embed-deep", &files);
        assert_eq!(depth(&v.open("n0.md").blocks), MAX_DEPTH);
    }

    #[test]
    fn links_in_an_embed_lead_where_they_do_from_its_note() {
        let v = TempVault::new(
            "embed-rebase",
            &[
                ("a.md", "![[sub/b]]"),
                (
                    "sub/b.md",
                    "[[#Top]] [[c]] [rel](c.md) [web](https://x.y/)\n\n![p](p.png)",
                ),
                ("sub/c.md", ""),
                ("c.md", ""),
            ],
        );
        let doc = v.open("a.md");
        let BlockKind::Embed { doc, .. } = &doc.blocks[0].kind else {
            panic!("not embedded");
        };
        let BlockKind::Paragraph(content) = &doc.blocks[0].kind else {
            panic!("no paragraph");
        };
        let dests: Vec<String> = content
            .iter()
            .filter_map(|i| match i {
                Inline::Text { style, .. } => style.link.as_ref().map(|l| l.dest.clone()),
                Inline::Break => None,
            })
            .collect();
        let sub = absolute(v.0.join("sub"));
        let sub = sub.display();
        assert_eq!(
            dests,
            [
                format!("{sub}/b.md##Top"),
                format!("{sub}/c.md"),
                format!("{sub}/c.md"),
                "https://x.y/".to_string(),
            ]
        );
        let BlockKind::Image { src, .. } = &doc.blocks[1].kind else {
            panic!("no image");
        };
        assert_eq!(*src, format!("{sub}/p.png"));
    }

    #[test]
    fn a_task_in_an_embed_cannot_be_ticked() {
        let v = TempVault::new(
            "embed-task",
            &[("a.md", "- [ ] mine\n\n![[b]]"), ("b.md", "- [ ] theirs")],
        );
        let doc = v.open("a.md");
        let layout = render(&doc, 40, &Images::new((8, 16)));
        assert_eq!(layout.tasks.len(), 1);
        assert_eq!(layout.tasks[0].mark, 3);
    }

    #[test]
    fn the_title_links_to_the_note_and_blocks_inside_take_the_embeds_span() {
        let v = TempVault::new(
            "embed-title",
            &[("a.md", "x\n\n![[b]]"), ("b.md", "one\n\ntwo")],
        );
        let doc = v.open("a.md");
        let layout = render(&doc, 40, &Images::new((8, 16)));
        assert_eq!(layout.links[0].link.dest, "b");
        assert_eq!(layout.links[0].cells, [(2, 3..4)]);
        let spans: Vec<_> = layout.blocks.iter().map(|b| b.span.clone()).collect();
        assert_eq!(spans, [0..2, 3..9, 3..9, 3..9]);
    }

    #[test]
    fn an_embed_in_a_list_or_quote_is_framed_there_under_its_alias() {
        let v = TempVault::new(
            "embed-nested",
            &[("a.md", "- ![[b|Bee]]\n\n> ![[b]]"), ("b.md", "hi")],
        );
        assert_eq!(
            v.lines("a.md"),
            ["• ╭─ Bee", "  │ hi", "  ╰─", "", "│ ╭─ b", "│ │ hi", "│ ╰─"]
        );
    }

    #[test]
    fn an_embed_in_a_callout_is_framed_there_and_its_links_rebased() {
        let v = TempVault::new(
            "embed-callout",
            &[
                ("a.md", "> [!note] Seen\n> ![[sub/b]]"),
                ("sub/b.md", "[[c]]\n\n> [!tip]- Folded\n> [[c]]"),
                ("sub/c.md", ""),
            ],
        );
        let doc = v.open("a.md");
        let BlockKind::Callout { blocks, .. } = &doc.blocks[0].kind else {
            panic!("no callout: {:?}", doc.blocks);
        };
        let BlockKind::Embed { doc: inner, .. } = &blocks[0].kind else {
            panic!("not embedded: {blocks:?}");
        };
        let c = format!("{}/c.md", absolute(v.0.join("sub")).display());
        let BlockKind::Callout { blocks, .. } = &inner.blocks[1].kind else {
            panic!("no inner callout");
        };
        for paragraph in [&inner.blocks[0], &blocks[0]] {
            let BlockKind::Paragraph(content) = &paragraph.kind else {
                panic!("no paragraph");
            };
            let Inline::Text { style, .. } = &content[0] else {
                panic!("no text");
            };
            assert_eq!(style.link.as_ref().unwrap().dest, c);
        }
        // The folded callout inside the embed is not a stop.
        let layout = render(&doc, 40, &Images::new((8, 16)));
        assert_eq!(layout.folds.len(), 0);
    }

    #[test]
    fn an_embed_in_a_definition_is_framed_there_and_its_links_rebased() {
        let v = TempVault::new(
            "embed-definition",
            &[
                (
                    "a.md",
                    "Term
: ![[sub/b]]",
                ),
                (
                    "sub/b.md",
                    "[[c]] term
: [[c]] details",
                ),
                ("sub/c.md", ""),
            ],
        );
        let doc = v.open("a.md");
        let BlockKind::Definition { definitions, .. } = &doc.blocks[0].kind else {
            panic!("no definition: {:?}", doc.blocks);
        };
        let BlockKind::Embed { doc: inner, .. } = &definitions[0][0].kind else {
            panic!("not embedded: {definitions:?}");
        };
        let BlockKind::Definition { term, definitions } = &inner.blocks[0].kind else {
            panic!("no inner definition: {:?}", inner.blocks);
        };
        let BlockKind::Paragraph(details) = &definitions[0][0].kind else {
            panic!("no paragraph");
        };
        let c = format!("{}/c.md", absolute(v.0.join("sub")).display());
        for content in [term, details] {
            let Inline::Text { style, .. } = &content[0] else {
                panic!("no text");
            };
            assert_eq!(style.link.as_ref().unwrap().dest, c);
        }
    }

    #[test]
    fn an_embed_in_details_is_framed_there_and_its_links_rebased() {
        let v = TempVault::new(
            "embed-details",
            &[
                (
                    "a.md",
                    "<details><summary>S</summary>\n\n![[sub/b]]\n\n</details>\n",
                ),
                ("sub/b.md", "<details>\n\n[[c]]\n\n</details>\n"),
                ("sub/c.md", ""),
            ],
        );
        let doc = v.open("a.md");
        let BlockKind::Details { blocks, .. } = &doc.blocks[0].kind else {
            panic!("no details: {:?}", doc.blocks);
        };
        let BlockKind::Embed { doc: inner, .. } = &blocks[0].kind else {
            panic!("not embedded: {blocks:?}");
        };
        let BlockKind::Details { blocks, .. } = &inner.blocks[0].kind else {
            panic!("no inner details: {:?}", inner.blocks);
        };
        let BlockKind::Paragraph(content) = &blocks[0].kind else {
            panic!("no paragraph");
        };
        let Inline::Text { style, .. } = &content[0] else {
            panic!("no text");
        };
        let c = format!("{}/c.md", absolute(v.0.join("sub")).display());
        assert_eq!(style.link.as_ref().unwrap().dest, c);
    }

    #[test]
    fn links_in_an_embedded_callout_title_or_summary_are_rebased() {
        let v = TempVault::new(
            "embed-titles",
            &[
                ("a.md", "![[sub/b]]"),
                (
                    "sub/b.md",
                    "> [!note] See [[c]]\n> body\n\n<details><summary><a href=\"c.md\">c</a></summary>\n\nx\n\n</details>\n",
                ),
                ("sub/c.md", ""),
            ],
        );
        let doc = v.open("a.md");
        let BlockKind::Embed { doc: inner, .. } = &doc.blocks[0].kind else {
            panic!("not embedded: {:?}", doc.blocks);
        };
        let dest = |content: &[Inline]| {
            content.iter().find_map(|i| match i {
                Inline::Text { style, .. } => style.link.as_ref().map(|l| l.dest.clone()),
                Inline::Break => None,
            })
        };
        let c = format!("{}/c.md", absolute(v.0.join("sub")).display());
        let BlockKind::Callout { callout, .. } = &inner.blocks[0].kind else {
            panic!("no callout: {:?}", inner.blocks);
        };
        assert_eq!(dest(&callout.title), Some(c.clone()));
        let BlockKind::Details { summary, .. } = &inner.blocks[1].kind else {
            panic!("no details: {:?}", inner.blocks);
        };
        assert_eq!(dest(summary), Some(c));
    }

    #[test]
    fn a_shut_callout_or_details_in_an_embed_is_shown_open() {
        let v = TempVault::new(
            "embed-shut",
            &[
                ("a.md", "![[b]]"),
                (
                    "b.md",
                    "> [!faq]- Shut\n> inside\n\n<details><summary>Sum</summary>\n\nwithin\n\n</details>\n",
                ),
            ],
        );
        // Folding it would take a stop in the note shown, which has no
        // source for it, so its body is shown.
        let lines = v.lines("a.md");
        assert!(lines.iter().any(|l| l.contains("inside")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("within")), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains('▸')), "{lines:?}");
    }

    #[test]
    fn an_embed_in_a_comment_stays_hidden() {
        let v = TempVault::new(
            "embed-comment",
            &[
                ("a.md", "x\n\n%%![[b]]%%\n\n%%\n![[b]]\n%%"),
                ("b.md", "secret"),
            ],
        );
        assert_eq!(v.lines("a.md"), ["x"]);
    }

    /// `path` relative to the current folder, as when smd is started there.
    fn relative(path: &Path) -> PathBuf {
        let here = std::env::current_dir().unwrap();
        let ups = here.components().count() - 1;
        let mut out: PathBuf = std::iter::repeat_n("..", ups).collect();
        out.push(path.strip_prefix("/").unwrap());
        out
    }

    /// The link destinations in the first paragraph of the first embed.
    fn embedded_dests(doc: &Document) -> Vec<String> {
        let BlockKind::Embed { doc, .. } = &doc.blocks[0].kind else {
            panic!("not embedded: {:?}", doc.blocks);
        };
        let BlockKind::Paragraph(content) = &doc.blocks[0].kind else {
            panic!("no paragraph");
        };
        content
            .iter()
            .filter_map(|i| match i {
                Inline::Text { style, .. } => style.link.as_ref().map(|l| l.dest.clone()),
                Inline::Break => None,
            })
            .collect()
    }

    #[test]
    fn links_in_a_table_in_an_embed_lead_where_they_do_from_its_note() {
        let v = TempVault::new(
            "embed-table",
            &[
                ("a.md", "![[sub/b]]\n\nx[^1]\n\n[^1]: Of a."),
                (
                    "sub/b.md",
                    "| [h](c.md) | b |\n|---|---|\n| [docs][1] | y[^n] |\n\n\
                     [1]: c.md\n\n[^n]: Of b.",
                ),
                ("sub/c.md", ""),
            ],
        );
        let doc = v.open("a.md");
        let sub = absolute(v.0.join("sub"));
        let sub = sub.display();
        let links = render(&doc, 40, &Images::new((8, 16))).links;
        let dests: Vec<&str> = links.iter().map(|l| l.link.dest.as_str()).collect();
        assert_eq!(
            // After the link in the embed's title.
            dests[1..4],
            [
                format!("{sub}/c.md"),
                format!("{sub}/c.md"),
                format!("{sub}/b.md#fn:1"),
            ]
        );
    }

    #[test]
    fn a_wiki_image_in_an_embed_is_found_from_a_vault_named_relatively() {
        let v = TempVault::new(
            "embed-relimage",
            &[
                ("a.md", "![[sub/b]]"),
                ("sub/b.md", "![[p.png]]"),
                ("pics/p.png", ""),
            ],
        );
        let path = relative(&v.0.join("a.md"));
        let source = std::fs::read_to_string(&path).unwrap();
        let mut doc = doc::parse(&source);
        embed_notes(&Vault::for_file(&path), &mut doc, &path, None);
        let BlockKind::Embed { doc, .. } = &doc.blocks[0].kind else {
            panic!("not embedded");
        };
        let BlockKind::Image { src, .. } = &doc.blocks[0].kind else {
            panic!("no image");
        };
        assert_eq!(
            same_file(Path::new(src)),
            same_file(&v.0.join("pics/p.png"))
        );
    }

    #[test]
    fn a_link_from_an_embed_back_to_the_note_shown_stays_in_it() {
        let v = TempVault::new(
            "embed-back",
            &[
                ("a.md", "![[sub/b]]\n\n# Top"),
                ("sub/b.md", "[[a#Top]] [[a]]"),
            ],
        );
        let path = relative(&v.0.join("a.md"));
        let source = std::fs::read_to_string(&path).unwrap();
        let mut doc = doc::parse(&source);
        let vault = Vault::for_file(&path);
        embed_notes(&vault, &mut doc, &path, None);
        let dests = embedded_dests(&doc);
        assert_eq!(dests, ["##Top", "a.md"]);
        let back = Link::from("a.md");
        assert_eq!(
            vault.follow(&back, &path),
            Target::Note {
                path: path.clone(),
                heading: None
            }
        );
    }

    #[test]
    fn a_link_missing_from_an_embed_does_not_find_a_file_beside_the_note_shown() {
        let v = TempVault::new(
            "embed-missing",
            &[
                ("a.md", "![[sub/b]]"),
                ("sub/b.md", "[t](todo.md)"),
                ("todo.md", ""),
            ],
        );
        let doc = v.open("a.md");
        let dests = embedded_dests(&doc);
        let vault = Vault::for_file(&v.0.join("a.md"));
        let got = vault.follow(&Link::from(dests[0].as_str()), &v.0.join("a.md"));
        assert!(matches!(got, Target::Missing(_)), "{got:?}");
    }

    #[test]
    fn links_in_quotes_lists_and_embeds_inside_an_embed_are_rebased() {
        let v = TempVault::new(
            "embed-rebase-nested",
            &[
                ("a.md", "![[sub/b]]"),
                (
                    "sub/b.md",
                    "> [q](c.md)\n\n- [l](c.md)\n\n![[d]]\n\n[[nowhere]]\n\n![w](https://x.org/w.png)",
                ),
                ("sub/c.md", ""),
                ("sub/d.md", "D"),
                // Found from the host instead, `[[d]]` would lead here.
                ("d.md", "Root D"),
            ],
        );
        let doc = v.open("a.md");
        let BlockKind::Embed { doc, .. } = &doc.blocks[0].kind else {
            panic!("not embedded: {:?}", doc.blocks);
        };
        let sub = absolute(v.0.join("sub"));
        let sub = sub.display();
        let link = |blocks: &[Block]| -> Link {
            let BlockKind::Paragraph(content) = &blocks[0].kind else {
                panic!("no paragraph: {blocks:?}");
            };
            let Inline::Text { style, .. } = &content[0] else {
                panic!("no text: {content:?}");
            };
            style.link.clone().expect("a link")
        };
        let BlockKind::Quote(quote) = &doc.blocks[0].kind else {
            panic!("no quote: {:?}", doc.blocks);
        };
        assert_eq!(link(quote).dest, format!("{sub}/c.md"));
        let BlockKind::List { items, .. } = &doc.blocks[1].kind else {
            panic!("no list: {:?}", doc.blocks);
        };
        assert_eq!(link(&items[0].blocks).dest, format!("{sub}/c.md"));
        let BlockKind::Embed { link: inner, .. } = &doc.blocks[2].kind else {
            panic!("no inner embed: {:?}", doc.blocks);
        };
        assert_eq!(
            *inner,
            Link {
                dest: format!("{sub}/d.md"),
                wiki: false
            }
        );
        // A wiki link that leads nowhere is kept, as it leads nowhere from
        // any note.
        assert_eq!(
            link(std::slice::from_ref(&doc.blocks[3])),
            Link {
                dest: "nowhere".into(),
                wiki: true
            }
        );
        // A web image is left as it is.
        let BlockKind::Image { src, .. } = &doc.blocks[4].kind else {
            panic!("no image: {:?}", doc.blocks);
        };
        assert_eq!(src, "https://x.org/w.png");
    }

    #[test]
    fn an_embed_with_a_styled_alias_is_framed_under_the_whole_alias() {
        let v = TempVault::new(
            "embed-styled-alias",
            &[("a.md", "![[b|x *y* z]]"), ("b.md", "B")],
        );
        let doc = v.open("a.md");
        let BlockKind::Embed { title, .. } = &doc.blocks[0].kind else {
            panic!("not embedded: {:?}", doc.blocks);
        };
        assert_eq!(title, "x y z");
    }
}
