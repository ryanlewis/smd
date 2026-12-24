//! Lays a document out as styled lines for a given width.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use ratatui::buffer::CellWidth;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::parsing::SyntaxSet;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::doc::{
    self, Block, BlockKind, Callout, CalloutKind, Document, Frontmatter, Inline, InlineStyle, Link,
    ListItem,
};
use crate::heading;
use crate::highlight::{self, Segments};
use crate::images::{self, Images, Placement};
use crate::kitty;
use crate::table::Table;
use crate::theme;

const TAB_WIDTH: usize = 4;

/// A document laid out for one width.
#[derive(Debug, Default)]
pub struct Layout {
    pub lines: Vec<Line<'static>>,
    /// Where each block landed, in document order. A block that holds others
    /// comes before them.
    pub blocks: Vec<BlockRows>,
    /// Every link drawn as text, in document order.
    pub links: Vec<LinkSpot>,
    /// Every task's checkbox, in document order.
    pub tasks: Vec<TaskSpot>,
    /// Every title that folds a block open or shut, in document order.
    pub folds: Vec<FoldSpot>,
    /// Every line of a heading the terminal draws larger, in document order.
    pub sized: Vec<heading::SizedLine>,
    /// The image of every heading drawn as one, for the width it was laid
    /// out at, in document order. Each is drawn as text until it is ready.
    pub headings: Vec<heading::Wanted>,
    /// Every line that carries on the text of the one before it, where the
    /// text wrapped, in order.
    pub joins: Vec<Join>,
}

/// A line whose text carries on from the last line with text above it,
/// where wrapping broke the text in two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    pub row: usize,
    /// The column its text starts at, after any quote or list prefix.
    pub col: u16,
    /// Whether a space was dropped at the break, rather than a word broken.
    pub space: bool,
    /// Where the text of the line above ends, when filler follows it.
    pub end: Option<u16>,
}

/// A link and the cells its text takes, which may be on several lines.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkSpot {
    pub link: Link,
    /// The line and the columns on it, for each line the link is on.
    pub cells: Vec<(usize, Range<u16>)>,
}

/// A task's checkbox and the cells it takes.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSpot {
    /// Where its mark is in the source: the byte between the brackets.
    pub mark: usize,
    pub done: bool,
    /// The line and the columns of `[ ]` on it.
    pub cell: (usize, Range<u16>),
}

/// The title line of a block that folds, such as a callout with `+` or `-`.
#[derive(Debug, Clone, PartialEq)]
pub struct FoldSpot {
    /// Where the block starts in the source, which names it across layouts.
    pub at: usize,
    /// Whether the block is drawn open.
    pub open: bool,
    /// The line and the columns of the title's first line.
    pub cell: (usize, Range<u16>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct BlockRows {
    /// The block's byte range in the source.
    pub span: Range<usize>,
    /// The lines the block takes.
    pub rows: Range<usize>,
    /// The image drawn on those lines, when the block is drawn as one.
    pub image: Option<Placement>,
    /// The text of a heading, to search it when it is drawn as an image.
    pub heading: Option<String>,
}

impl Layout {
    /// Each image in the layout, once, with the size it was laid out at.
    pub fn placements(&self) -> Vec<Placement> {
        let mut out: Vec<Placement> = Vec::new();
        for p in self.blocks.iter().filter_map(|b| b.image) {
            if !out.iter().any(|q| q.id == p.id) {
                out.push(p);
            }
        }
        out
    }

    /// The block to keep in place when `row` is the top line of the view, as
    /// its index in `blocks` and the row's offset from the block's first line.
    /// That is the innermost block holding the row, or the next block when the
    /// row falls between blocks, even inside a quote or list, giving a
    /// negative offset.
    pub fn anchor(&self, row: usize) -> Option<(usize, isize)> {
        let holder = self.blocks.iter().rposition(|b| b.rows.contains(&row));
        let next = self.blocks.iter().position(|b| b.rows.start > row);
        let index = match (holder, next) {
            (Some(h), Some(n)) if self.blocks[n].rows.end <= self.blocks[h].rows.end => n,
            (Some(h), _) => h,
            (None, n) => n?,
        };
        Some((index, row as isize - self.blocks[index].rows.start as isize))
    }
}

struct Ctx<'a> {
    /// The markdown the blocks' spans point into.
    source: &'a str,
    images: &'a Images,
    layout: Layout,
    /// The size each image was given where it first appeared. One image has
    /// one placement, so a later block showing it must use the same size.
    sizes: HashMap<u32, (u16, u16)>,
    /// The colour code blocks are drawn on, when the background is known.
    panel: Option<Color>,
    /// The syntaxes code is coloured with, once they have loaded.
    syntaxes: Option<&'a SyntaxSet>,
    /// The starts of the blocks that fold, drawn the other way from how
    /// they start.
    flipped: &'a HashSet<usize>,
    /// Inside an embedded note, the span of the embed in the note shown,
    /// which every block inside is put down as. Its tasks cannot be ticked.
    embedded: Option<Range<usize>>,
}

/// Lay out the whole document for a view `width` columns wide. Blocks whose
/// image is ready in `images` are drawn as placeholder cells.
#[cfg(test)]
pub fn render(doc: &Document, width: u16, images: &Images) -> Layout {
    render_folds(doc, width, images, &HashSet::new())
}

/// [`render`] with the blocks that start at `flipped` folded the other way
/// from how they start.
pub fn render_folds(
    doc: &Document,
    width: u16,
    images: &Images,
    flipped: &HashSet<usize>,
) -> Layout {
    let panel = theme::code_panel();
    layout_folds(doc, width, images, panel, highlight::ready(), flipped)
}

#[cfg(test)]
fn layout(
    doc: &Document,
    width: u16,
    images: &Images,
    panel: Option<Color>,
    syntaxes: Option<&SyntaxSet>,
) -> Layout {
    layout_folds(doc, width, images, panel, syntaxes, &HashSet::new())
}

fn layout_folds(
    doc: &Document,
    width: u16,
    images: &Images,
    panel: Option<Color>,
    syntaxes: Option<&SyntaxSet>,
    flipped: &HashSet<usize>,
) -> Layout {
    let mut ctx = Ctx {
        source: &doc.source,
        images,
        layout: Layout::default(),
        sizes: HashMap::new(),
        panel,
        syntaxes,
        flipped,
        embedded: None,
    };
    blocks(&doc.blocks, width as usize, &[], &[], false, &mut ctx);
    ctx.layout
}

/// Render blocks one after another. `first` prefixes the first line and
/// `rest` every other line, which is how list markers and quote bars nest.
fn blocks(
    blocks: &[Block],
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    tight: bool,
    ctx: &mut Ctx,
) {
    for (i, b) in blocks.iter().enumerate() {
        if i > 0 && !tight {
            emit(rest, Vec::new(), &mut ctx.layout.lines);
        }
        block(b, width, if i == 0 { first } else { rest }, rest, ctx);
    }
}

fn block(
    block: &Block,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) {
    let index = ctx.layout.blocks.len();
    let start = ctx.layout.lines.len();
    let heading = match &block.kind {
        BlockKind::Heading { content, .. } => Some(heading::text(content)),
        _ => None,
    };
    ctx.layout.blocks.push(BlockRows {
        span: ctx.embedded.clone().unwrap_or_else(|| block.span.clone()),
        rows: start..start,
        image: None,
        heading,
    });
    let image = placement(block, width, first, rest, ctx);
    match image {
        Some(p) => image_rows(p, first, rest, &mut ctx.layout.lines),
        None => contents(block, width, first, rest, ctx),
    }
    let entry = &mut ctx.layout.blocks[index];
    entry.rows = start..ctx.layout.lines.len();
    entry.image = image;
}

/// The size to draw a block's image at, if it has one ready.
fn placement(
    block: &Block,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) -> Option<Placement> {
    let prefix = spans_width(first).max(spans_width(rest));
    let avail = width.saturating_sub(prefix).clamp(1, u16::MAX as usize) as u16;
    let key = match &block.kind {
        BlockKind::Heading { level, content } if ctx.images.graphics() => {
            let wanted = heading::wanted(*level, content, theme::current(), avail)?;
            let key = images::Key(wanted.name.clone());
            ctx.layout.headings.push(wanted);
            key
        }
        _ => images::key(block)?,
    };
    let ready = ctx.images.ready(&key)?;
    let fitted = images::fit(ready.px, ctx.images.cell(), avail)?;
    let size = *ctx.sizes.entry(ready.id).or_insert(fitted);
    // Shown at a different size elsewhere: keep this one as text.
    if size != fitted {
        return None;
    }
    Some(Placement {
        id: ready.id,
        cols: size.0,
        rows: size.1,
    })
}

/// One line of placeholder cells per image row.
fn image_rows(
    p: Placement,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    out: &mut Vec<Line<'static>>,
) {
    let style = Style::new().fg(kitty::colour(p.id));
    for row in 0..p.rows {
        let cells: String = (0..p.cols).map(|col| kitty::cell(row, col)).collect();
        let prefix = if row == 0 { first } else { rest };
        emit(prefix, vec![Span::styled(cells, style)], out);
    }
}

fn contents(
    block: &Block,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) {
    let graphics = ctx.images.graphics();
    let layout = &mut ctx.layout;
    match &block.kind {
        BlockKind::Paragraph(content) => {
            let links = wrap(content, Style::default(), width, first, rest, layout);
            layout.links.extend(links);
        }
        BlockKind::Heading { level, content } => {
            let prefix = spans_width(first).max(spans_width(rest));
            let scale = heading::scale(*level, width.saturating_sub(prefix));
            if scale > 1 {
                sized_heading(content, *level, scale, width, first, rest, layout);
            } else {
                let style = heading_style(*level);
                let links = wrap(content, style, width, first, rest, layout);
                layout.links.extend(links);
            }
        }
        BlockKind::Code { lang, code } => {
            let colours = lang
                .as_deref()
                .and_then(|lang| highlight::highlight(ctx.syntaxes, lang, code));
            let colours = colours.as_deref();
            match ctx.panel {
                Some(bg) => code_panel(code, colours, bg, width, first, rest, layout),
                None => code_indented(code, colours, width, first, rest, layout),
            }
        }
        BlockKind::Table { aligns, rows } => {
            let table = Table::new(aligns, rows);
            let links = self::table(&table, width, first, rest, &mut layout.lines);
            layout.links.extend(links);
        }
        // Without graphics an image block is never drawn, so it shows its
        // source as code.
        BlockKind::Figure { source, .. } if !graphics => {
            preformatted(source, CODE, width, first, rest, layout);
        }
        BlockKind::Image { src, alt, .. } if !graphics => {
            let text = image_source(ctx.source, block, src, alt);
            preformatted(&text, CODE, width, first, rest, layout);
        }
        BlockKind::Figure { source, .. } => {
            let error = images::key(block).and_then(|key| ctx.images.error(&key));
            figure(source, error, width, first, rest, layout);
        }
        BlockKind::Frontmatter(front) => {
            let links = frontmatter(front, width, first, rest, layout);
            layout.links.extend(links);
        }
        BlockKind::Html(html) => {
            let dim = Style::new().add_modifier(Modifier::DIM);
            preformatted(html, dim, width, first, rest, layout);
        }
        BlockKind::Image { alt, .. } => {
            let text = note(format!("[image: {alt}]"));
            wrap(&[text], Style::default(), width, first, rest, layout);
        }
        BlockKind::Rule => {
            let avail = width.saturating_sub(spans_width(first)).max(1);
            let rule = Span::styled("─".repeat(avail), Style::new().add_modifier(Modifier::DIM));
            emit(first, vec![rule], &mut layout.lines);
        }
        BlockKind::Quote(inner) => {
            let bar = Span::styled("│ ", Style::new().fg(Color::DarkGray));
            let first = with(first, bar.clone());
            let rest = with(rest, bar);
            blocks(inner, width, &first, &rest, false, ctx);
        }
        BlockKind::Callout { callout, blocks } => {
            self::callout(block.span.start, callout, blocks, width, first, rest, ctx);
        }
        BlockKind::Details {
            summary,
            open,
            blocks: inner,
            ..
        } => {
            let at = block.span.start;
            let style = Style::default();
            if fold_title(at, Some(*open), "", summary, style, width, first, rest, ctx) {
                // The body sits under the summary, past the ▾.
                let indent = with(rest, Span::raw("  "));
                blocks(inner, width, &indent, &indent, false, ctx);
            }
        }
        BlockKind::List {
            start,
            tight,
            items,
        } => list(*start, *tight, items, width, first, rest, ctx),
        BlockKind::Embed { title, link, doc } => {
            let span = block.span.clone();
            embed(title, link, doc, span, width, first, rest, ctx);
        }
        BlockKind::Definition { term, definitions } => {
            definition(term, definitions, width, first, rest, ctx);
        }
    }
}

/// A heading the terminal draws `scale` times larger (see
/// [`heading::draw_sized`]). Each character takes `scale` times its columns
/// and `scale` rows, so here it is followed by spaces to its full width and
/// each line by blank rows. Its links take all the cells it covers.
fn sized_heading(
    content: &[Inline],
    level: u8,
    scale: u8,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    layout: &mut Layout,
) {
    let s = usize::from(scale);
    let prefix = spans_width(first).max(spans_width(rest));
    let avail = (width.saturating_sub(prefix) / s).max(1);
    let style = heading_style(level);
    // unicode-width can count a sequence as narrower than the pieces it is
    // drawn in, as with a skin tone joined to flag letters, so wrap a column
    // narrower at a time until the pieces of every line fit. A piece wider
    // than a line cannot fit however it is wrapped, so its width is allowed.
    let mut at = avail;
    let mut fit = None;
    let (wrapped, links) = loop {
        let mut wrapped = Layout::default();
        let links = wrap(content, style, at, &[], &[], &mut wrapped);
        let fit = *fit.get_or_insert_with(|| avail.max(widest_piece(&wrapped.lines)));
        let widest = wrapped.lines.iter().map(sized_width).max().unwrap_or(0);
        if widest <= fit || at == 1 {
            break (wrapped, links);
        }
        at -= 1;
    };
    let left = |i: usize| spans_width(if i == 0 { first } else { rest });
    let mut rows = Vec::new();
    for (i, line) in wrapped.lines.into_iter().enumerate() {
        let row = layout.lines.len();
        rows.push(row);
        let mut col = left(i);
        let mut spans = Vec::new();
        let mut cells: Vec<heading::SizedCell> = Vec::new();
        for span in line.spans {
            for piece in drawn_pieces(&span.content) {
                let w = drawn_width(piece);
                spans.push(Span::styled(piece.to_string(), span.style));
                if w > 0 {
                    spans.push(Span::styled(" ".repeat((s - 1) * w), span.style));
                    cells.push(heading::SizedCell {
                        col: col as u16,
                        width: w as u8,
                        text: piece.to_string(),
                    });
                } else if let Some(cell) = cells.last_mut() {
                    // A mark that starts a span, after emphasis say, still
                    // belongs to the character before it.
                    cell.text.push_str(piece);
                }
                col += s * w;
            }
        }
        emit(if i == 0 { first } else { rest }, spans, &mut layout.lines);
        // An empty heading takes one row, as it does at the size of text.
        if cells.is_empty() {
            continue;
        }
        for _ in 1..s {
            emit(rest, Vec::new(), &mut layout.lines);
        }
        layout.sized.push(heading::SizedLine { row, scale, cells });
    }
    layout.joins.extend(wrapped.joins.into_iter().map(|j| Join {
        row: rows[j.row],
        col: left(j.row) as u16,
        ..j
    }));
    for mut spot in links {
        spot.cells = spot
            .cells
            .iter()
            .flat_map(|(r, cols)| {
                let (row, x) = (rows[*r], left(*r) as u16);
                let cols = x + cols.start * scale as u16..x + cols.end * scale as u16;
                (row..row + s).map(move |row| (row, cols.clone()))
            })
            .collect();
        layout.links.push(spot);
    }
}

/// How many columns `line` takes at the size of text when its characters
/// are laid out one by one, as [`sized_heading`] does.
fn sized_width(line: &Line) -> usize {
    let pieces = line.spans.iter().flat_map(|s| drawn_pieces(&s.content));
    pieces.map(drawn_width).sum()
}

/// The most columns any one piece of `lines` takes at the size of text.
fn widest_piece(lines: &[Line]) -> usize {
    let spans = lines.iter().flat_map(|l| &l.spans);
    let pieces = spans.flat_map(|s| drawn_pieces(&s.content));
    pieces.map(drawn_width).max().unwrap_or(0)
}

/// `s` in the pieces each drawn as one character: [`clusters`], with
/// a flag's two letters and an emoji's skin tone kept with it, as the
/// terminal would only join them if they were drawn together.
fn drawn_pieces(s: &str) -> Vec<&str> {
    let flag = |c: char| matches!(c, '\u{1F1E6}'..='\u{1F1FF}');
    let tone = |c: char| matches!(c, '\u{1F3FB}'..='\u{1F3FF}');
    let mut out: Vec<&str> = Vec::new();
    let mut start = 0;
    for piece in clusters(s) {
        let end = start + piece.len();
        let first = piece.chars().next().unwrap_or(' ');
        let joins = out.last().is_some_and(|last| {
            let pair = flag(first) && last.chars().count() == 1 && last.chars().all(flag);
            pair || (tone(first) && !last.chars().all(char::is_whitespace))
        });
        match out.last_mut() {
            Some(last) if joins => *last = &s[end - piece.len() - last.len()..end],
            _ => out.push(piece),
        }
        start = end;
    }
    out
}

/// A note's properties, dimmed, one `key  value` row each with the values
/// lined up. A key too wide for its column has its value on the lines under
/// it. Frontmatter that could not be read shows as its text. Returns where
/// the links in one-line values landed.
fn frontmatter(
    front: &Frontmatter,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    layout: &mut Layout,
) -> Vec<LinkSpot> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let mut links = Vec::new();
    let props = match &front.properties {
        Some(props) if !props.is_empty() => props,
        _ => {
            preformatted(&front.raw, dim, width, first, rest, layout);
            return links;
        }
    };
    // The widest key that fits in a third of the view.
    let most = width.saturating_sub(spans_width(rest)) / 3;
    let keys = props.iter().map(|(k, _)| drawn_width(k));
    let column = keys.filter(|&w| w <= most).max().unwrap_or(0);
    let under = with(rest, Span::raw(" ".repeat(column + 2)));
    for (i, (key, value)) in props.iter().enumerate() {
        let prefix = if i == 0 { first } else { rest };
        let key_first = if drawn_width(key) > column {
            preformatted(key, dim, width, prefix, rest, layout);
            under.clone()
        } else {
            let pad = column - drawn_width(key) + 2;
            with(
                prefix,
                Span::styled(format!("{key}{}", " ".repeat(pad)), dim),
            )
        };
        if value.contains('\n') {
            preformatted(value, dim, width, &key_first, &under, layout);
        } else {
            let content = doc::value_inlines(value);
            links.extend(wrap(&content, dim, width, &key_first, &under, layout));
        }
    }
    links
}

/// A callout: a bar in its type's colour, a title line with the type's
/// mark, then the body unless it is folded shut.
fn callout(
    at: usize,
    callout: &Callout,
    inner: &[Block],
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) {
    let (colour, mark) = callout_look(callout.kind);
    let bar = Span::styled("│ ", Style::new().fg(colour));
    let first = with(first, bar.clone());
    let rest = with(rest, bar);
    let style = Style::new().fg(colour).add_modifier(Modifier::BOLD);
    let open = fold_title(
        at,
        callout.fold,
        mark,
        &callout.title,
        style,
        width,
        &first,
        &rest,
        ctx,
    );
    if open {
        blocks(inner, width, &rest, &rest, false, ctx);
    }
}

/// Draw the title of a block that may fold: `fold` is `Some(open)` for one
/// that does, saying how it starts, and `None` for one that cannot. A
/// folding title has a ▾ or ▸ in front and is a stop that folds the block
/// starting at `at`; `mark` goes between that and the title. Returns
/// whether to draw the block's body.
#[allow(clippy::too_many_arguments)]
fn fold_title(
    at: usize,
    fold: Option<bool>,
    mark: &str,
    title: &[Inline],
    style: Style,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) -> bool {
    // A block in an embedded note cannot fold, as it would need a stop in
    // the note shown, where its start is not. So its body is always shown.
    let fold = fold.filter(|_| ctx.embedded.is_none());
    let open = fold.is_none_or(|open| open != ctx.flipped.contains(&at));
    let mut lead = String::new();
    if fold.is_some() {
        lead.push_str(if open { "▾ " } else { "▸ " });
    }
    if !mark.is_empty() {
        lead.push_str(mark);
        lead.push(' ');
    }
    let mut content = vec![note(lead)];
    content.extend_from_slice(title);
    let row = ctx.layout.lines.len();
    let links = wrap(&content, style, width, first, rest, &mut ctx.layout);
    ctx.layout.links.extend(links);
    if fold.is_some()
        && let Some(line) = ctx.layout.lines.get(row)
    {
        let from = column(spans_width(first));
        let to = column(spans_width(&line.spans));
        ctx.layout.folds.push(FoldSpot {
            at,
            open,
            cell: (row, from..to.max(from.saturating_add(1))),
        });
    }
    open
}

/// The colour and mark a callout of `kind` is drawn with.
fn callout_look(kind: CalloutKind) -> (Color, &'static str) {
    use CalloutKind::{
        Abstract, Bug, Caution, Danger, Example, Failure, Important, Info, Note, Question, Quote,
        Success, Tip, Todo, Warning,
    };
    match kind {
        Note => (Color::Blue, "✎"),
        Abstract => (Color::Cyan, "≡"),
        Info => (Color::Blue, "ℹ"),
        Todo => (Color::Blue, "☐"),
        Tip => (Color::Cyan, "✦"),
        Important => (Color::Magenta, "‼"),
        Success => (Color::Green, "✓"),
        Question => (Color::Yellow, "?"),
        Warning => (Color::Yellow, "⚠"),
        Caution => (Color::Red, "⚠"),
        Failure => (Color::Red, "✗"),
        Danger => (Color::Red, "↯"),
        Bug => (Color::Red, "¤"),
        Example => (Color::Magenta, "»"),
        Quote => (Color::DarkGray, "❝"),
    }
}

/// An embedded note in a frame, under its name as a link to it.
#[allow(clippy::too_many_arguments)]
fn embed(
    title: &str,
    link: &Link,
    doc: &Document,
    span: Range<usize>,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let title = Inline::Text {
        text: title.to_string(),
        style: InlineStyle {
            link: Some(link.clone()),
            ..InlineStyle::default()
        },
    };
    let top = with(first, Span::styled("╭─ ", dim));
    let under = with(rest, Span::styled("│  ", dim));
    let links = wrap(&[title], dim, width, &top, &under, &mut ctx.layout);
    ctx.layout.links.extend(links);
    let bar = with(rest, Span::styled("│ ", dim));
    let mut inner = Ctx {
        source: &doc.source,
        images: ctx.images,
        layout: std::mem::take(&mut ctx.layout),
        sizes: std::mem::take(&mut ctx.sizes),
        panel: ctx.panel,
        syntaxes: ctx.syntaxes,
        flipped: &HashSet::new(),
        embedded: Some(ctx.embedded.clone().unwrap_or(span)),
    };
    blocks(&doc.blocks, width, &bar, &bar, false, &mut inner);
    ctx.layout = inner.layout;
    ctx.sizes = inner.sizes;
    emit(rest, vec![Span::styled("╰─", dim)], &mut ctx.layout.lines);
}

/// A term in bold on its own line, and under it each definition indented.
fn definition(
    term: &[Inline],
    definitions: &[Vec<Block>],
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let indent = with(rest, Span::raw(" ".repeat(DEFINITION_INDENT)));
    // With no term, as when it was only an image left out for the theme, the
    // first definition takes its line.
    let mut lead = &indent;
    let after_first = with(first, Span::raw(" ".repeat(DEFINITION_INDENT)));
    if term.is_empty() {
        lead = &after_first;
    } else {
        let links = wrap(term, bold, width, first, rest, &mut ctx.layout);
        ctx.layout.links.extend(links);
    }
    for (i, details) in definitions.iter().enumerate() {
        blocks(
            details,
            width,
            if i == 0 { lead } else { &indent },
            &indent,
            false,
            ctx,
        );
    }
}

const DEFINITION_INDENT: usize = 4;

/// Plain text as inline content.
fn note(text: String) -> Inline {
    Inline::Text {
        text,
        style: InlineStyle::default(),
    }
}

/// Code with no panel, where indenting sets it apart instead.
fn code_indented(
    code: &str,
    colours: Option<&[Segments]>,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    layout: &mut Layout,
) {
    let indent = Span::raw("  ");
    let first = with(first, indent.clone());
    let rest = with(rest, indent);
    let mut lines = Lines::new(width, &first, &rest, layout);
    lines.code(code, colours, Style::new());
    lines.finish_last();
}

/// A table drawn as text in the width its prefix leaves. Returns where the
/// links in it landed.
fn table(
    table: &Table,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    out: &mut Vec<Line<'static>>,
) -> Vec<LinkSpot> {
    let prefix = spans_width(first).max(spans_width(rest));
    let avail = width.saturating_sub(prefix).max(1);
    let drawn = table.lines(avail, inline_style);
    let top = out.len();
    let line_prefix = |i: usize| if i == 0 { first } else { rest };
    for (i, line) in drawn.lines.into_iter().enumerate() {
        emit(line_prefix(i), line, out);
    }
    let place = |(row, cols): (usize, Range<u16>)| {
        let indent = spans_width(line_prefix(row));
        let at = |c: u16| column(usize::from(c) + indent);
        (top + row, at(cols.start)..at(cols.end))
    };
    let spot = |spot: LinkSpot| LinkSpot {
        cells: spot.cells.into_iter().map(place).collect(),
        ..spot
    };
    drawn.links.into_iter().map(spot).collect()
}

/// An image block's markdown as written, unless it spans lines, which in a
/// quote or list would bring their markers along.
fn image_source(source: &str, block: &Block, src: &str, alt: &str) -> String {
    match source.get(block.span.clone()).map(str::trim) {
        Some(text) if !text.contains('\n') => text.to_string(),
        _ => format!("![{alt}]({src})"),
    }
}

/// A figure not drawn as an image shows its source, and when drawing it
/// failed, says why above it.
fn figure(
    source: &str,
    error: Option<&str>,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    layout: &mut Layout,
) {
    let first = match error {
        Some(error) => {
            let dim = Style::new().add_modifier(Modifier::DIM);
            wrap(
                &[note(format!("{error}; showing the source"))],
                dim,
                width,
                first,
                rest,
                layout,
            );
            rest
        }
        None => first,
    };
    preformatted(
        source,
        Style::new().fg(Color::Cyan),
        width,
        first,
        rest,
        layout,
    );
}

/// List items, each under a marker: a number counting from `start` for an
/// ordered list, a bullet otherwise, and a checkbox for a task.
fn list(
    start: Option<u64>,
    tight: bool,
    items: &[ListItem],
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    ctx: &mut Ctx,
) {
    let markers: Vec<String> = (0..items.len() as u64)
        .map(|n| match start {
            Some(s) => format!("{}. ", s + n),
            None => "• ".to_string(),
        })
        .collect();
    let marker_width = markers.iter().map(|m| m.width()).max().unwrap_or(0);
    for (i, (item, marker)) in items.iter().zip(markers).enumerate() {
        if i > 0 && !tight {
            emit(rest, Vec::new(), &mut ctx.layout.lines);
        }
        let mut marker = format!("{marker:>marker_width$}");
        let mut indent = marker_width;
        let prefix = if i == 0 { first } else { rest };
        if let Some(done) = item.task {
            marker.push_str(if done { "[x] " } else { "[ ] " });
            indent += 4;
            if let Some(mark) = item.mark.filter(|_| ctx.embedded.is_none()) {
                // The item's first line is the next one out.
                let at = column(spans_width(prefix) + marker_width);
                ctx.layout.tasks.push(TaskSpot {
                    mark,
                    done,
                    cell: (ctx.layout.lines.len(), at..at.saturating_add(3)),
                });
            }
        }
        let item_first = with(prefix, Span::styled(marker, Style::new().fg(Color::Blue)));
        let item_rest = with(rest, Span::raw(" ".repeat(indent)));
        if item.blocks.is_empty() {
            emit(&item_first, Vec::new(), &mut ctx.layout.lines);
        }
        blocks(&item.blocks, width, &item_first, &item_rest, tight, ctx);
    }
}

const CODE: Style = Style::new().fg(Color::Yellow);

fn heading_style(level: u8) -> Style {
    let style = Style::new().add_modifier(Modifier::BOLD);
    match level {
        1 => style.fg(Color::Magenta).add_modifier(Modifier::UNDERLINED),
        2 => style.fg(Color::Cyan),
        3 => style.fg(Color::Green),
        _ => style,
    }
}

fn inline_style(base: Style, style: &InlineStyle) -> Style {
    let mut s = base;
    if style.emphasis {
        s = s.add_modifier(Modifier::ITALIC);
    }
    if style.strong {
        s = s.add_modifier(Modifier::BOLD);
    }
    if style.strikethrough {
        s = s.add_modifier(Modifier::CROSSED_OUT);
    }
    if style.underline {
        s = s.add_modifier(Modifier::UNDERLINED);
    }
    if style.kbd {
        s = s.add_modifier(Modifier::REVERSED);
    }
    // Text with no raised or lowered form.
    if style.superscript || style.subscript {
        s = s.add_modifier(Modifier::DIM);
    }
    if style.code {
        s = s.fg(Color::Yellow);
    }
    if style.math {
        s = s.fg(Color::Cyan);
    }
    if style.tag {
        s = s.fg(Color::Magenta);
        if let Some(bg) = theme::code_panel() {
            s = s.bg(bg);
        }
    }
    if style.highlight {
        s = match theme::highlight() {
            Some(bg) => s.bg(bg),
            None => s.add_modifier(Modifier::REVERSED),
        };
    }
    if style.link.is_some() {
        s = s.fg(Color::Blue).add_modifier(Modifier::UNDERLINED);
    }
    s
}

/// Text in one style, and the link it is part of as an index into the
/// links [`units`] found.
type Segment = (String, Style, Option<usize>);

/// A unit of inline content for line breaking.
enum Unit {
    /// A run of text with no space to break at, possibly in several styles.
    Word(Vec<Segment>),
    Space(Style, Option<usize>),
    Break,
}

/// The content as units, and the links in it. Text next to text with the
/// same link is one link, even when its style changes inside it.
fn units(content: &[Inline], base: Style) -> (Vec<Unit>, Vec<Link>) {
    let mut units = Units::default();
    for inline in content {
        match inline {
            Inline::Text { text, style } => units.text(text, style, base),
            Inline::Break => units.hard_break(),
        }
    }
    units.finish()
}

/// Inline content turned into units so far.
#[derive(Default)]
struct Units {
    units: Vec<Unit>,
    links: Vec<Link>,
    /// The word being built.
    word: Vec<Segment>,
    /// The link the last inline was part of.
    open: Option<usize>,
}

impl Units {
    fn text(&mut self, text: &str, inline: &InlineStyle, base: Style) {
        self.open = self.link(inline.link.as_ref());
        let (text, inline) = scripted(text, inline);
        let style = inline_style(base, &inline);
        for c in text.chars() {
            // Code keeps its spaces and is not broken at them, and nor is
            // text at a no-break space.
            if breaks_at(c) && !inline.code {
                self.space(style);
            } else if !c.is_control() {
                self.push(c, style);
            } else if breaks_at(c) {
                // A tab in code.
                self.push(' ', style);
            }
            // Any other control character is dropped, as a file could use one
            // to send the terminal commands.
        }
    }

    /// The index of `link` in the links: the open one when it is the same,
    /// otherwise a new one.
    fn link(&mut self, link: Option<&Link>) -> Option<usize> {
        let link = link?;
        if self.open.is_some_and(|i| self.links[i] == *link) {
            return self.open;
        }
        self.links.push(link.clone());
        Some(self.links.len() - 1)
    }

    /// End the word, and add a space unless one is already there.
    fn space(&mut self, style: Style) {
        self.end_word();
        if !matches!(self.units.last(), Some(Unit::Space(..))) {
            self.units.push(Unit::Space(style, self.open));
        }
    }

    /// Add `c` to the word, in the last segment when its style and link match.
    fn push(&mut self, c: char, style: Style) {
        match self.word.last_mut() {
            Some((s, st, l)) if *st == style && *l == self.open => s.push(c),
            _ => self.word.push((c.to_string(), style, self.open)),
        }
    }

    fn hard_break(&mut self) {
        self.end_word();
        self.units.push(Unit::Break);
        self.open = None;
    }

    fn end_word(&mut self) {
        if !self.word.is_empty() {
            self.units.push(Unit::Word(std::mem::take(&mut self.word)));
        }
    }

    /// The units and links. A link whose text is only spaces or has no width
    /// is left out, as its spaces may merge away or fall at a line break, and
    /// is left out at every width so the links keep their indices across a
    /// resize.
    fn finish(mut self) -> (Vec<Unit>, Vec<Link>) {
        self.end_word();
        let mut drawn = vec![false; self.links.len()];
        for unit in &self.units {
            if let Unit::Word(segments) = unit {
                for (s, _, link) in segments {
                    if let Some(i) = link.filter(|_| s.width() > 0) {
                        drawn[i] = true;
                    }
                }
            }
        }
        // Each link's new index, if it is kept.
        let mut index = Vec::with_capacity(drawn.len());
        let mut links = Vec::new();
        for (link, drawn) in self.links.into_iter().zip(drawn) {
            index.push(drawn.then_some(links.len()));
            if drawn {
                links.push(link);
            }
        }
        let renumber = |link: &mut Option<usize>| *link = link.and_then(|i| index[i]);
        for unit in &mut self.units {
            match unit {
                Unit::Word(segments) => segments.iter_mut().for_each(|(.., l)| renumber(l)),
                Unit::Space(_, l) => renumber(l),
                Unit::Break => {}
            }
        }
        (self.units, links)
    }
}

/// Characters with a superscript form, and those forms.
const SUPERSCRIPT: (&str, &str) = (
    "0123456789+-=()abcdefghijklmnoprstuvwxyz",
    "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁼⁽⁾ᵃᵇᶜᵈᵉᶠᵍʰⁱʲᵏˡᵐⁿᵒᵖʳˢᵗᵘᵛʷˣʸᶻ",
);

/// Characters with a subscript form, and those forms.
const SUBSCRIPT: (&str, &str) = (
    "0123456789+-=()aehijklmnoprstuvx",
    "₀₁₂₃₄₅₆₇₈₉₊₋₌₍₎ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓ",
);

/// `text` in its raised or lowered form and no longer styled as such, when
/// `style` is superscript or subscript and every character has one.
/// Otherwise it is as it was, and [`inline_style`] dims it.
pub(crate) fn scripted(text: &str, style: &InlineStyle) -> (String, InlineStyle) {
    let raised = match (style.superscript, style.subscript) {
        (true, _) => script(text, SUPERSCRIPT),
        (_, true) => script(text, SUBSCRIPT),
        _ => None,
    };
    let mut style = style.clone();
    if raised.is_some() {
        style.superscript = false;
        style.subscript = false;
    }
    (raised.unwrap_or_else(|| text.to_string()), style)
}

/// `text` in the forms in `table`, if every character but a space has one.
fn script(text: &str, (from, to): (&str, &str)) -> Option<String> {
    text.chars()
        .map(|c| match c {
            ' ' => Some(' '),
            c => from
                .chars()
                .position(|f| f == c)
                .and_then(|i| to.chars().nth(i)),
        })
        .collect()
}

/// Whether a line may break at `c`: any space but a no-break one.
pub(crate) fn breaks_at(c: char) -> bool {
    c.is_whitespace() && !matches!(c, '\u{a0}' | '\u{2007}' | '\u{202f}')
}

/// Fill lines greedily with inline content, breaking at spaces, and put
/// each line that carries on the one before in the layout's joins. Returns
/// where the links in it landed.
fn wrap(
    content: &[Inline],
    base: Style,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    layout: &mut Layout,
) -> Vec<LinkSpot> {
    let (units, links) = units(content, base);
    let mut spots: Vec<LinkSpot> = links
        .into_iter()
        .map(|link| LinkSpot {
            link,
            cells: Vec::new(),
        })
        .collect();
    let mut lines = Lines::new(width, first, rest, layout);
    // The space before the next word, held back until it is known whether
    // the word fits on the line after it.
    let mut space: Option<(Style, Option<usize>)> = None;
    for unit in units {
        match unit {
            Unit::Break => {
                lines.finish();
                space = None;
            }
            Unit::Space(style, link) => {
                if lines.used > 0 {
                    space = Some((style, link));
                }
            }
            Unit::Word(segments) => lines.word(&segments, space.take(), &mut spots),
        }
    }
    lines.finish_last();
    spots
}

/// Text shown as is, broken at the edge of the view rather than reflowed.
/// Each line that carries on one broken at the edge goes in the layout's
/// joins.
fn preformatted(
    text: &str,
    style: Style,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    layout: &mut Layout,
) {
    let mut lines = Lines::new(width, first, rest, layout);
    lines.preformatted(text, style);
    lines.finish_last();
}

/// Code on a panel of colour `bg` reaching to the right edge, with a blank
/// panel row above and below. There is no space inside the panel's left edge,
/// so copied code has no added indent.
fn code_panel(
    code: &str,
    colours: Option<&[Segments]>,
    bg: Color,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
    layout: &mut Layout,
) {
    let mut lines = Lines::new(width, first, rest, layout);
    lines.pad = Some(Style::new().bg(bg));
    lines.finish();
    lines.code(code, colours, Style::new().bg(bg));
    lines.finish();
    lines.finish();
}

/// `text` with its tabs turned to spaces, where it starts at column `col`,
/// which is moved on past it.
fn expand_tabs(text: &str, col: &mut usize) -> String {
    let mut out = String::new();
    for (i, part) in text.split('\t').enumerate() {
        if i > 0 {
            let n = TAB_WIDTH - *col % TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', n));
            *col += n;
        }
        out.push_str(part);
        *col += drawn_width(part);
    }
    out
}

/// Builds prefixed lines, tracking how much of the current one is used.
struct Lines<'a> {
    width: usize,
    first: &'a [Span<'static>],
    rest: &'a [Span<'static>],
    out: &'a mut Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    used: usize,
    emitted: usize,
    /// When set, each line is filled to the edge with spaces in this style.
    pad: Option<Style>,
    /// Each line that carries on the text of the one before.
    joins: &'a mut Vec<Join>,
}

impl<'a> Lines<'a> {
    fn new(
        width: usize,
        first: &'a [Span<'static>],
        rest: &'a [Span<'static>],
        layout: &'a mut Layout,
    ) -> Self {
        Lines {
            width,
            first,
            rest,
            out: &mut layout.lines,
            current: Vec::new(),
            used: 0,
            emitted: 0,
            pad: None,
            joins: &mut layout.joins,
        }
    }

    fn prefix(&self) -> &'a [Span<'static>] {
        if self.emitted == 0 {
            self.first
        } else {
            self.rest
        }
    }

    /// Columns available for content on the current line.
    fn avail(&self) -> usize {
        self.width.saturating_sub(spans_width(self.prefix())).max(1)
    }

    fn push(&mut self, s: &str, style: Style) {
        self.used += drawn_width(s);
        match self.current.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push_str(s),
            _ => self.current.push(Span::styled(s.to_string(), style)),
        }
    }

    /// Push `s`, and when it is part of link `link`, note its cells there.
    fn push_link(&mut self, s: &str, style: Style, link: Option<usize>, spots: &mut [LinkSpot]) {
        let start = spans_width(self.prefix()) + self.used;
        self.push(s, style);
        let Some(spot) = link.and_then(|i| spots.get_mut(i)) else {
            return;
        };
        let row = self.out.len();
        let end = spans_width(self.prefix()) + self.used;
        let (start, end) = (column(start), column(end));
        match spot.cells.last_mut() {
            Some((r, cols)) if *r == row && cols.end == start => cols.end = end,
            _ => spot.cells.push((row, start..end)),
        }
    }

    /// Push a word, after `space` when it fits on the line after it and on a
    /// new line when not. A word longer than a whole line is broken anywhere.
    /// Each new line it starts is a join.
    fn word(
        &mut self,
        segments: &[Segment],
        space: Option<(Style, Option<usize>)>,
        spots: &mut [LinkSpot],
    ) {
        let width: usize = segments.iter().map(|(s, ..)| drawn_width(s)).sum();
        if let Some((style, link)) = space {
            if self.used + 1 + width > self.avail() {
                self.finish();
                self.joins.push(self.join(true));
            } else {
                self.push_link(" ", style, link, spots);
            }
        }
        let breaking = width > self.avail();
        for (s, style, link) in segments {
            if breaking {
                for piece in clusters(s) {
                    if self.break_before(drawn_width(piece)) {
                        self.joins.push(self.join(false));
                    }
                    self.push_link(piece, *style, *link, spots);
                }
            } else {
                self.push_link(s, *style, *link, spots);
            }
        }
    }

    /// Start a new line when one `w` columns wide would not fit. Returns
    /// whether it did.
    fn break_before(&mut self, w: usize) -> bool {
        let full = self.used > 0 && self.used + w > self.avail();
        if full {
            self.finish();
        }
        full
    }

    /// The line just started, as carrying on the one before.
    fn join(&self, space: bool) -> Join {
        Join {
            row: self.out.len(),
            col: column(spans_width(self.prefix())),
            space,
            end: None,
        }
    }

    fn push_breaking(&mut self, s: &str, style: Style) {
        for piece in drawn_pieces(s) {
            // A panel fills the gap a wide character leaves at the edge.
            let end = self
                .pad
                .map(|_| column(spans_width(self.prefix()) + self.used));
            if self.break_before(drawn_width(piece)) {
                let join = self.join(false);
                self.joins.push(Join { end, ..join });
            }
            self.push(piece, style);
        }
    }

    /// Text as is, one line per line and broken at the edge. The last line is
    /// left open.
    fn preformatted(&mut self, text: &str, style: Style) {
        let text = text.trim_end_matches('\n');
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                self.finish();
            }
            self.push_breaking(&expand_tabs(line, &mut 0), style);
        }
    }

    /// Code on a `bg` style, in its `colours` when it has them and yellow
    /// otherwise. The last line is left open.
    fn code(&mut self, code: &str, colours: Option<&[Segments]>, bg: Style) {
        let Some(colours) = colours else {
            return self.preformatted(code, CODE.patch(bg));
        };
        for (i, line) in colours.iter().enumerate() {
            if i > 0 {
                self.finish();
            }
            let mut col = 0;
            for (text, style) in line {
                self.push_breaking(&expand_tabs(text, &mut col), bg.patch(*style));
            }
        }
    }

    fn finish(&mut self) {
        if let Some(pad) = self.pad {
            let gap = self.avail().saturating_sub(self.used);
            if gap > 0 {
                self.current.push(Span::styled(" ".repeat(gap), pad));
            }
        }
        let content = std::mem::take(&mut self.current);
        emit(self.prefix(), content, self.out);
        self.used = 0;
        self.emitted += 1;
    }

    /// Emit the last line, and at least one line for the block.
    fn finish_last(&mut self) {
        if !self.current.is_empty() || self.emitted == 0 {
            self.finish();
        }
    }
}

/// `s` in the pieces a line may break between: each character with those
/// after it that draw nothing, such as the U+FE0F that makes ❤ an emoji two
/// columns wide, and those joined to it by U+200D.
pub(crate) fn clusters(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        let mut end = first.len_utf8();
        let mut joined = false;
        for (i, c) in chars {
            if !joined && c.width() != Some(0) {
                break;
            }
            joined = c == '\u{200d}';
            end = i + c.len_utf8();
        }
        let (piece, tail) = rest.split_at(end);
        rest = tail;
        Some(piece)
    })
}

/// The columns `s` is drawn in, a cluster at a time, as ratatui places it.
/// Measured as a whole it can be fewer: lam and alef count as the one letter a
/// font joins them into, but each takes a cell.
pub(crate) fn drawn_width(s: &str) -> usize {
    if s.is_ascii() {
        return s.bytes().filter(|b| !b.is_ascii_control()).count();
    }
    let span = Span::raw(s);
    let clusters = span.styled_graphemes(Style::default());
    clusters.map(|c| usize::from(c.symbol.cell_width())).sum()
}

fn emit(prefix: &[Span<'static>], content: Vec<Span<'static>>, out: &mut Vec<Line<'static>>) {
    let mut spans = prefix.to_vec();
    if content.is_empty() {
        // No trailing spaces on blank lines, so copied text stays clean.
        while let Some(last) = spans.last_mut() {
            let trimmed = last.content.trim_end().to_string();
            if trimmed.is_empty() {
                spans.pop();
            } else {
                last.content = trimmed.into();
                break;
            }
        }
    }
    spans.extend(content);
    out.push(Line::from(spans));
}

fn with(prefix: &[Span<'static>], span: Span<'static>) -> Vec<Span<'static>> {
    let mut v = prefix.to_vec();
    v.push(span);
    v
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| drawn_width(&s.content)).sum()
}

/// Column `x` as a terminal column. One further right than a terminal can
/// be, past a list nested thousands deep, stays past the last column
/// rather than wrapping round into view.
fn column(x: usize) -> u16 {
    u16::try_from(x).unwrap_or(u16::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::doc::parse;
    use crate::fuzz;
    use crate::images::tests::{file_key, job, png, settle};
    use ratatui::{buffer::Buffer, layout::Rect};

    fn no_images() -> Images {
        Images::new((8, 16))
    }

    fn plain(md: &str, width: u16) -> Vec<String> {
        render(&parse(md), width, &no_images())
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// A heading's layout at `scale`, inside a quote.
    fn sized(md: &str, scale: u8, width: usize) -> Layout {
        let BlockKind::Heading { level, content } = parse(md).blocks.remove(0).kind else {
            panic!("not a heading");
        };
        let bar = [Span::raw("> ")];
        let mut layout = Layout::default();
        sized_heading(&content, level, scale, width, &bar, &bar, &mut layout);
        layout
    }

    fn texts(layout: &Layout) -> Vec<String> {
        let line = |l: &Line| l.spans.iter().map(|s| s.content.to_string()).collect();
        layout.lines.iter().map(line).collect()
    }

    /// A level 1 heading at twice the size in 42 columns, two of them a
    /// quote bar, so 20 columns of text. unicode-width counts a skin tone
    /// joined to flag letters as two columns, but its pieces take four.
    fn odd_sequence() -> Layout {
        sized("# aaaaaaaaaaaaaaaaaa🏻\u{200D}🇫🇧\n", 2, 42)
    }

    #[test]
    fn a_sized_heading_measured_wider_than_unicode_width_says_still_fits() {
        let layout = odd_sequence();
        for line in &layout.sized {
            for c in &line.cells {
                let end = usize::from(c.col) + 2 * usize::from(c.width);
                assert!(end <= 42, "{:?} ends at {end}", c.text);
            }
        }
        for line in &layout.lines {
            let wide: usize = line.spans.iter().map(|s| s.content.width()).sum();
            assert!(wide <= 42, "{wide}");
        }
        // Measured as 22 columns, it wraps at 18: the letters, then the
        // sequence on a line of its own.
        let mut want: Vec<(u16, u8, String)> =
            (0..18).map(|i| (2 + 2 * i, 1, "a".into())).collect();
        want.extend([(2, 3, "🏻\u{200D}🇫".into()), (8, 1, "🇧".into())]);
        assert_eq!(sized_texts(&layout), want);
        let rows: Vec<usize> = layout.sized.iter().map(|l| l.row).collect();
        assert_eq!(rows, [0, 2]);
        // Ten of the sequence, four columns each, wrap where one more would
        // not fit in the 21 there are.
        let layout = sized(&format!("# {}\n", "🏻\u{200D}🇫🇧".repeat(10)), 2, 42);
        let widths: Vec<usize> = layout
            .sized
            .iter()
            .map(|l| l.cells.iter().map(|c| usize::from(c.width)).sum())
            .collect();
        assert_eq!(widths, [20, 20]);
    }

    /// `layout` drawn by `draw_sized` in `area` of a buffer `screen` wide,
    /// from layout row `scroll`, its cells first all "M".
    fn draw_sized_in(layout: &Layout, screen: u16, area: Rect, scroll: usize) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, screen, area.height));
        for y in 0..area.height {
            buf.set_string(0, y, "M".repeat(usize::from(screen)), Style::default());
        }
        heading::draw_sized(&mut buf, area, scroll, &layout.sized);
        buf
    }

    #[test]
    fn a_sized_heading_shows_the_same_characters_whole_and_cut() {
        let layout = odd_sequence();
        let line = &layout.sized[0];
        // Whole, in two rows, each character is drawn larger where it was
        // laid out.
        let whole = draw_sized_in(&layout, 42, Rect::new(0, 0, 42, 2), 0);
        for c in &line.cells {
            let sized = format!(";{}\x1b\\", c.text);
            assert!(whole[(c.col, 0)].symbol().ends_with(&sized), "{:?}", c.text);
        }
        // Cut at the bottom of a view of one row, each is drawn at the size
        // of text, one after another.
        let cut = draw_sized_in(&layout, 42, Rect::new(0, 0, 42, 1), 0);
        let mut col = line.cells[0].col;
        for c in &line.cells {
            assert_eq!(cut[(col, 0)].symbol(), c.text);
            col += u16::from(c.width);
        }
    }

    /// 22 letters joined by U+200D: one piece, too wide for any line of 20.
    fn joined() -> String {
        vec!["a"; 22].join("\u{200D}")
    }

    /// A heading at twice the size in 42 columns with [`joined`] in it.
    fn oversize() -> Layout {
        sized(&format!("# hello {}\n", joined()), 2, 42)
    }

    #[test]
    fn a_piece_wider_than_a_line_does_not_spread_out_the_rest() {
        let layout = oversize();
        let texts: Vec<String> = layout
            .sized
            .iter()
            .map(|l| l.cells.iter().map(|c| c.text.as_str()).collect())
            .collect();
        assert_eq!(texts, ["hello".to_string(), joined()]);
    }

    #[test]
    fn a_piece_too_wide_for_the_view_is_drawn_at_the_size_of_text_when_cut() {
        // Scrolled so its line is cut at the bottom of a view of one row.
        let buf = draw_sized_in(&oversize(), 42, Rect::new(0, 0, 42, 1), 2);
        assert_eq!(buf[(2, 0)].symbol(), joined());
    }

    #[test]
    fn a_sized_heading_cut_at_the_bottom_leaves_the_margins_alone() {
        // A view narrower than the screen, as max_width makes it.
        let buf = draw_sized_in(&oversize(), 60, Rect::new(9, 0, 42, 1), 2);
        for x in (0..9).chain(51..60) {
            assert_eq!(buf[(x, 0)].symbol(), "M", "column {x}");
        }
    }

    #[test]
    fn sized_headings_of_wide_characters_and_emoji_wrap_as_measured() {
        // A line filling all 20 columns stays one line.
        let layout = sized("# aaaaaaaaaa aaaaaaaaa\n", 2, 42);
        assert_eq!(layout.sized.len(), 1);
        let layout = sized(
            "# 日本語の見出し 👋🏽 hello world 👩🏽\u{200D}💻 done 🇬🇧🇫🇷 end\n",
            2,
            42,
        );
        assert_eq!(
            texts(&layout),
            [
                "> 日  本  語  の  見  出  し    👋🏽  ",
                ">",
                "> h e l l o   w o r l d   👩🏽\u{200d}💻    d o n e ",
                ">",
                "> 🇬🇧  🇫🇷    e n d ",
                ">",
            ]
        );
        let layout = sized(
            "## Café ❤\u{FE0F} straße 한국어 1\u{FE0F}\u{20E3} wrapping words here\n",
            3,
            64,
        );
        assert_eq!(
            texts(&layout),
            [
                "> C  a  f  é     ❤\u{fe0f}       s  t  r  a  ß  e  ",
                ">",
                ">",
                "> 한    국    어       1\u{fe0f}\u{20e3}       w  r  a  p  p  i  n  g  ",
                ">",
                ">",
                "> w  o  r  d  s     h  e  r  e  ",
                ">",
                ">",
            ]
        );
    }

    #[test]
    fn sized_headings_are_spaced_out_with_rows_under_them() {
        // A narrow letter, a wide one and an emoji with U+FE0F.
        let layout = sized("# A 日❤\u{FE0F}\n", 2, 40);
        assert_eq!(texts(&layout), ["> A   日  ❤\u{FE0F}  ", ">"]);
        let cells: Vec<(u16, u8, &str)> = layout.sized[0]
            .cells
            .iter()
            .map(|c| (c.col, c.width, c.text.as_str()))
            .collect();
        assert_eq!(
            cells,
            [(2, 1, "A"), (4, 1, " "), (6, 2, "日"), (10, 2, "❤\u{FE0F}")]
        );
        assert_eq!(layout.sized[0].row, 0);
        assert_eq!(layout.sized[0].scale, 2);
        // The block is as wide as the larger text, so it fits the view.
        let wide: usize = layout.lines[0]
            .spans
            .iter()
            .map(|s| s.content.width())
            .sum();
        assert_eq!(wide, 14);
    }

    #[test]
    fn sized_headings_wrap_at_their_size_and_keep_their_links() {
        // 22 columns less the bar hold 6 characters three times the size.
        let layout = sized("# Going [to it](x.md)\n", 3, 22);
        assert_eq!(texts(&layout).len(), 6);
        let rows: Vec<usize> = layout.sized.iter().map(|l| l.row).collect();
        assert_eq!(rows, [0, 3]);
        let first: String = layout.sized[1]
            .cells
            .iter()
            .map(|c| c.text.as_str())
            .collect();
        assert_eq!(first, "to it");
        // The link is on all three rows of the second line, three columns
        // a character.
        assert_eq!(layout.links.len(), 1);
        let cells = &layout.links[0].cells;
        assert_eq!(cells, &[(3, 2..17), (4, 2..17), (5, 2..17)]);
        // The second line carries on the first, after the bar, so a search
        // finds a term across the break, past the rows under the first.
        let join = Join {
            row: 3,
            col: 2,
            space: true,
            end: None,
        };
        assert_eq!(layout.joins, [join]);
        let found = crate::search::find("going to", &layout);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].cells, [(0, 2..17), (3, 2..8)]);
    }

    fn sized_texts(layout: &Layout) -> Vec<(u16, u8, String)> {
        let cells = layout.sized.iter().flat_map(|l| &l.cells);
        cells.map(|c| (c.col, c.width, c.text.clone())).collect()
    }

    #[test]
    fn sized_headings_keep_flags_and_skin_tones_whole() {
        let layout = sized("## 🇬🇧👍🏽 🏽\n", 2, 40);
        let want = [(2, 2, "🇬🇧"), (6, 2, "👍🏽"), (10, 1, " "), (12, 2, "🏽")];
        let want: Vec<_> = want.iter().map(|&(c, w, t)| (c, w, t.into())).collect();
        assert_eq!(sized_texts(&layout), want);
        // Three flag letters: a pair, then one alone.
        assert_eq!(drawn_pieces("🇬🇧🇫"), ["🇬🇧", "🇫"]);
    }

    #[test]
    fn a_link_in_a_sized_heading_after_a_sound_mark_is_where_it_is_drawn() {
        let layout = sized("# ﾊﾟﾊﾟ [link](x.md)\n", 2, 60);
        let l = sized_texts(&layout)
            .into_iter()
            .find(|c| c.2 == "l")
            .unwrap();
        assert_eq!(layout.links[0].cells[0], (0, l.0..l.0 + 8));
    }

    #[test]
    fn a_mark_after_emphasis_stays_with_its_character() {
        let layout = sized("# *e*\u{301}x\n", 2, 40);
        let texts: Vec<String> = sized_texts(&layout).into_iter().map(|c| c.2).collect();
        assert_eq!(texts, ["e\u{301}", "x"]);
    }

    /// The bytes the terminal gets for `layout` in a view of `rows` rows.
    fn sent(layout: &Layout, rows: u16) -> String {
        use ratatui::backend::{Backend, CrosstermBackend};
        use ratatui::widgets::{Paragraph, Widget};
        let area = Rect::new(0, 0, 80, rows);
        let mut buf = Buffer::empty(area);
        Paragraph::new(layout.lines.clone()).render(area, &mut buf);
        heading::draw_sized(&mut buf, area, 0, &layout.sized);
        let mut bytes = Vec::new();
        CrosstermBackend::new(&mut bytes)
            .draw(Buffer::empty(area).diff(&buf).into_iter())
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn control_characters_in_a_sized_heading_never_reach_the_terminal() {
        let clean = sized("# a]52;c;QUFBb [x](y.md)\n", 2, 80);
        for (esc, bel) in [
            ("&#27;", "&#7;"),
            ("\x1b", "\x07"),
            ("&#128;", "&#159;"),
            ("\u{80}", "\u{9f}"),
            ("&#x9d;", "&#x9c;"),
            ("\u{9d}", "\u{9c}"),
            ("\x7f", "&#127;"),
            // In a style of its own.
            ("*\x1b*", "**\u{9c}**"),
        ] {
            let layout = sized(&format!("# a{esc}]52;c;QUFB{bel}b [x](y.md)\n"), 2, 80);
            // Cut by the bottom of the view, then whole: as if the control
            // characters were not there, so the columns are right too.
            for rows in [1, 2] {
                assert_eq!(sent(&layout, rows), sent(&clean, rows), "{esc:?} {rows}");
            }
            assert_eq!(sized_texts(&layout), sized_texts(&clean), "{esc:?}");
            assert_eq!(layout.links, clean.links, "{esc:?}");
        }
        // An entity in the alt text of an image in HTML.
        let image = |esc, bel| {
            let alt = format!("{esc}]52;c;QUFB{bel}");
            sized(&format!("# a<img src=\"i.png\" alt=\"{alt}\">\n"), 2, 80)
        };
        for (esc, bel) in [("&#27;", "&#7;"), ("&#x9d;", "&#x9d;")] {
            for rows in [1, 2] {
                let clean = sent(&image("", ""), rows);
                assert_eq!(sent(&image(esc, bel), rows), clean, "{esc:?} {rows}");
            }
        }
        // One joined to the character before it is dropped from the middle
        // of a cell.
        let layout = sized("# a\u{200D}\x1b]52;c;QUFB\n", 2, 80);
        assert!(!sent(&layout, 1).contains("\x1b]"));
        // A tab in code still separates the words.
        let layout = sized("# `a\tb`\n", 2, 80);
        let cells = [(2, 1, "a".into()), (4, 1, " ".into()), (6, 1, "b".into())];
        assert_eq!(sized_texts(&layout), cells);
    }

    #[test]
    fn an_empty_sized_heading_takes_one_row() {
        let layout = sized("#\n", 3, 40);
        assert_eq!(layout.lines.len(), 1);
        assert!(layout.sized.is_empty());
    }

    #[test]
    fn headings_are_text_of_one_size_unless_sized() {
        // Nothing is set in tests, so headings lay out as before.
        let layout = render(&parse("# Title\n"), 40, &Images::text());
        assert!(layout.sized.is_empty());
        assert_eq!(plain("# Title\n", 40), ["Title"]);
    }

    #[test]
    fn footnotes_with_smart_punctuation_emoji_and_a_definition_list() {
        let md = "\"Hi\" -- :tada: one[^a]... two[^b].\n\n[^a]: :tada: \"Quoted\"...\n\n\
                  [^b]: Term\n    : Details :tada:\n";
        let doc = parse(md);
        let at = |name| &doc.source[doc.anchor(name).unwrap()..][..4];
        assert_eq!(at("fnref:1"), "[^a]");
        assert_eq!(at("fnref:2"), "[^b]");
        assert_eq!(at("fn:1"), ":tad");
        assert_eq!(at("fn:2"), "Term");
        assert_eq!(
            plain(md, 40),
            vec![
                "“Hi” – 🎉 one[1]… two[2].",
                "",
                "────────────────────────────────────────",
                "",
                "1. 🎉 “Quoted”… ↩",
                "",
                "2. Term",
                "       Details 🎉",
                "",
                "   ↩",
            ]
        );
        let layout = render(&doc, 40, &no_images());
        let links: Vec<_> = layout
            .links
            .iter()
            .map(|l| (l.link.dest.as_str(), l.cells.clone()))
            .collect();
        assert_eq!(
            links,
            vec![
                ("#fn:1", vec![(0, 13..16)]),
                ("#fn:2", vec![(0, 21..24)]),
                ("#fnref:1", vec![(4, 16..17)]),
                ("#fnref:2", vec![(9, 3..4)]),
            ]
        );
    }

    #[test]
    fn footnotes_are_numbered_and_listed_at_the_end() {
        let md = "One[^b] two[^a] three[^b] none[^x].\n\n[^a]: First.\n\n\
                  [^b]: Second.\n\n    More.\n\n    ```\n    code\n    ```\n\nAfter.\n";
        assert_eq!(
            plain(md, 40),
            vec![
                "One[1] two[2] three[1] none[^x].",
                "",
                "After.",
                "",
                "────────────────────────────────────────",
                "",
                "1. Second.",
                "",
                "   More.",
                "",
                "     code",
                "",
                "   ↩",
                "",
                "2. First. ↩",
            ]
        );
        let layout = render(&parse(md), 40, &no_images());
        let links: Vec<_> = layout
            .links
            .iter()
            .map(|l| (l.link.dest.as_str(), l.cells.clone()))
            .collect();
        assert_eq!(
            links,
            vec![
                ("#fn:1", vec![(0, 3..6)]),
                ("#fn:2", vec![(0, 10..13)]),
                ("#fn:1", vec![(0, 19..22)]),
                ("#fnref:1", vec![(12, 3..4)]),
                ("#fnref:2", vec![(14, 10..11)]),
            ]
        );
    }

    #[test]
    fn each_checkbox_is_found_where_it_is_drawn() {
        let md = "- [ ] one\n- [x] two\n  - [ ] nested\n\n> 9. [ ] quoted\n> 10. [x] ten\n";
        let doc = parse(md);
        let layout = render(&doc, 40, &no_images());
        let text = |row: usize| -> String {
            layout.lines[row]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        let drawn: Vec<_> = layout
            .tasks
            .iter()
            .map(|t| {
                let (row, cols) = &t.cell;
                let chars: String = text(*row)
                    .chars()
                    .skip(cols.start.into())
                    .take(cols.len())
                    .collect();
                (chars, t.done, md.as_bytes()[t.mark])
            })
            .collect();
        assert_eq!(
            drawn,
            [
                ("[ ]".to_string(), false, b' '),
                ("[x]".to_string(), true, b'x'),
                ("[ ]".to_string(), false, b' '),
                ("[ ]".to_string(), false, b' '),
                ("[x]".to_string(), true, b'x'),
            ]
        );
    }

    #[test]
    fn smart_punctuation_keeps_checkboxes_and_links_in_place() {
        // Each "--" and "..." is drawn shorter than it is written.
        let md = "- [ ] \"a\" -- b... [it's](u) -- [\"c\"](v)\n> 1. [x] 'q' --- [d](w)\n";
        let layout = render(&parse(md), 80, &no_images());
        let text = |row: usize| -> String {
            layout.lines[row]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        assert_eq!(text(0), "• [ ] “a” – b… it’s – “c”");
        assert_eq!(text(2), "│ 1. [x] ‘q’ — d");
        let cells = |row: usize, cols: &Range<u16>| -> String {
            text(row)
                .chars()
                .skip(cols.start.into())
                .take(cols.len())
                .collect()
        };
        let tasks: Vec<_> = layout
            .tasks
            .iter()
            .map(|t| (cells(t.cell.0, &t.cell.1), md.as_bytes()[t.mark]))
            .collect();
        assert_eq!(
            tasks,
            [("[ ]".to_string(), b' '), ("[x]".to_string(), b'x')]
        );
        let links: Vec<_> = layout
            .links
            .iter()
            .map(|l| (l.link.dest.as_str(), cells(l.cells[0].0, &l.cells[0].1)))
            .collect();
        assert_eq!(
            links,
            [
                ("u", "it’s".to_string()),
                ("v", "“c”".to_string()),
                ("w", "d".to_string()),
            ]
        );
    }

    #[test]
    fn anchor_is_the_innermost_block_or_the_next_one() {
        // A quote (block 0) holding two paragraphs (1 and 2), then one more.
        let layout = render(&parse("> one\n>\n> two\n\nthree\n"), 20, &no_images());
        let rows: Vec<_> = layout.blocks.iter().map(|b| b.rows.clone()).collect();
        assert_eq!(rows, vec![0..3, 0..1, 2..3, 4..5]);
        assert_eq!(layout.anchor(0), Some((1, 0)));
        // Inside the quote but between its paragraphs.
        assert_eq!(layout.anchor(1), Some((2, -1)));
        assert_eq!(layout.anchor(2), Some((2, 0)));
        // Between blocks.
        assert_eq!(layout.anchor(3), Some((3, -1)));
        assert_eq!(layout.anchor(5), None);
    }

    #[test]
    fn paragraphs_reflow_to_width() {
        assert_eq!(
            plain("one two three four five\n\nsix\n", 10),
            vec!["one two", "three four", "five", "", "six"]
        );
    }

    #[test]
    fn long_words_break_anywhere() {
        assert_eq!(plain("abcdefghij\n", 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn wide_characters_count_two_columns() {
        assert_eq!(plain("日本語 日本\n", 6), vec!["日本語", "日本"]);
    }

    #[test]
    fn emoji_from_shortcodes_count_two_columns() {
        // ❤️ is a heart and U+FE0F, two characters drawn two columns wide.
        assert_eq!(
            plain(":tada: :heart: :+1: :tada:\n", 8),
            vec!["🎉 ❤️ 👍", "🎉"]
        );
        // A word broken anywhere keeps each emoji whole.
        assert_eq!(plain(":heart:,abcdef\n", 4), vec!["❤️,a", "bcde", "f"]);
    }

    #[test]
    fn list_items_wrap_under_their_text() {
        assert_eq!(
            plain("- alpha beta gamma\n- [x] done\n", 12),
            vec!["• alpha beta", "  gamma", "• [x] done"]
        );
    }

    #[test]
    fn ordered_markers_align() {
        let md: String = (1..=10).map(|n| format!("{n}. item\n")).collect();
        let lines = plain(&md, 20);
        assert_eq!(lines[0], " 1. item");
        assert_eq!(lines[9], "10. item");
    }

    #[test]
    fn nested_tight_list_has_no_blank_lines() {
        assert_eq!(plain("- a\n  - b\n- c\n", 20), vec!["• a", "  • b", "• c"]);
    }

    #[test]
    fn definitions_are_indented_under_a_bold_term() {
        let md = "Term\n: the first definition\n: second\n\n> Quoted\n> : inside\n";
        assert_eq!(
            plain(md, 16),
            vec![
                "Term",
                "    the first",
                "    definition",
                "    second",
                "",
                "│ Quoted",
                "│     inside",
            ]
        );
        let layout = render(&parse(md), 16, &no_images());
        let bold = |row: usize| {
            let span = layout.lines[row].spans.last().unwrap();
            span.style.add_modifier.contains(Modifier::BOLD)
        };
        assert!(bold(0) && bold(5) && !bold(1));
        // A term that was only a logo for the other background leaves no
        // blank line.
        let md = "![](logo.png#gh-dark-mode-only)\n: def\n";
        let layout = render(
            &crate::doc::parse_for(md, Some(crate::theme::Theme::Light)),
            16,
            &no_images(),
        );
        let lines: Vec<String> = layout.lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(lines, ["    def"]);
    }

    #[test]
    fn quotes_prefix_every_line() {
        assert_eq!(
            plain("> one two\n>\n> three\n", 9),
            vec!["│ one two", "│", "│ three"]
        );
    }

    #[test]
    fn nested_quotes_get_a_bar_for_each_level() {
        assert_eq!(plain("> > > x\n", 20), vec!["│ │ │ x"]);
        assert_eq!(
            plain("- item\n\n  > quoted\n  > > deeper\n", 20),
            vec!["• item", "", "  │ quoted", "  │", "  │ │ deeper"]
        );
    }

    #[test]
    fn a_callout_has_a_title_line_then_its_body() {
        assert_eq!(
            plain("> [!WARNING]\n> Mind the step.\n", 20),
            vec!["│ ⚠ Warning", "│ Mind the step."]
        );
        assert_eq!(
            plain("> [!tip] Short\n> > [!bug]\n> > x\n", 20),
            vec!["│ ✦ Short", "│ │ ¤ Bug", "│ │ x"]
        );
        assert_eq!(
            plain("- > [!todo] Buy\n  > - milk\n", 20),
            vec!["• │ ☐ Buy", "  │ • milk"]
        );
    }

    #[test]
    fn a_callouts_bar_and_title_take_its_colour() {
        let lines = render(&parse("> [!danger] Hot\n> x\n"), 20, &no_images()).lines;
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Red));
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Red));
        assert!(
            lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn a_folding_callout_starts_as_marked_and_flips() {
        let doc = parse("> [!note]- Shut\n> hidden\n\n> [!note]+ Open\n> shown\n");
        let text = |layout: &Layout| -> Vec<String> {
            let line = |l: &Line| l.spans.iter().map(|s| s.content.as_ref()).collect();
            layout.lines.iter().map(line).collect()
        };
        let layout = render(&doc, 20, &no_images());
        assert_eq!(
            text(&layout),
            vec!["│ ▸ ✎ Shut", "", "│ ▾ ✎ Open", "│ shown"]
        );
        let folds: Vec<_> = layout
            .folds
            .iter()
            .map(|f| (f.at, f.open, f.cell.clone()))
            .collect();
        assert_eq!(folds, vec![(0, false, (0, 2..10)), (26, true, (2, 2..10))]);
        let flipped = HashSet::from([0, 26]);
        let layout = render_folds(&doc, 20, &no_images(), &flipped);
        assert_eq!(
            text(&layout),
            vec!["│ ▾ ✎ Shut", "│ hidden", "", "│ ▸ ✎ Open"]
        );
        // One that cannot fold is not flipped.
        let doc = parse("> [!note] Fixed\n> body\n");
        let layout = render_folds(&doc, 20, &no_images(), &HashSet::from([0]));
        assert_eq!(text(&layout), vec!["│ ✎ Fixed", "│ body"]);
        assert!(layout.folds.is_empty());
    }

    #[test]
    fn every_callout_mark_is_one_column_wide() {
        use CalloutKind::*;
        for kind in [
            Note, Abstract, Info, Todo, Tip, Important, Success, Question, Warning, Caution,
            Failure, Danger, Bug, Example, Quote,
        ] {
            assert_eq!(callout_look(kind).1.width(), 1, "{kind:?}");
        }
    }

    const BG: Color = Color::Rgb(48, 48, 63);

    fn panel(md: &str, width: u16) -> Vec<Line<'static>> {
        layout(&parse(md), width, &no_images(), Some(BG), None).lines
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn code_keeps_lines_and_breaks_at_the_edge() {
        assert_eq!(
            text(&panel("```\nlet x = 1;\n\tindented\n```\n", 8)),
            vec![
                "        ", "let x = ", "1;      ", "    inde", "nted    ", "        ",
            ]
        );
    }

    #[test]
    fn code_panel_colours_every_cell_to_the_edge() {
        let lines = panel("text\n\n```\nab\n\ncd\n```\n\nmore\n", 6);
        assert_eq!(
            text(&lines),
            vec![
                "text", "", "      ", "ab    ", "      ", "cd    ", "      ", "", "more"
            ]
        );
        for line in &lines[2..7] {
            assert_eq!(line.width(), 6);
            assert!(
                line.spans.iter().all(|s| s.style.bg == Some(BG)),
                "{line:?}"
            );
        }
        assert_eq!(lines[3].spans[0].style, CODE.bg(BG));
        assert!(lines[0].spans.iter().all(|s| s.style.bg.is_none()));
    }

    #[test]
    fn code_panel_starts_after_list_and_quote_prefixes() {
        assert_eq!(
            text(&panel("- ```\n  ab\n  ```\n", 8)),
            vec!["•       ", "  ab    ", "        "]
        );
        let lines = panel("> ```\n> ab\n> ```\n", 8);
        assert_eq!(text(&lines), vec!["│       ", "│ ab    ", "│       "]);
        for line in &lines {
            assert_eq!(line.spans[0].content, "│ ");
            assert_eq!(line.spans[0].style.bg, None);
            assert!(line.spans[1..].iter().all(|s| s.style.bg == Some(BG)));
        }
    }

    #[test]
    fn code_is_indented_when_the_background_is_unknown() {
        let lines = layout(
            &parse("```\nlet x = 1;\n\nz\n```\n"),
            8,
            &no_images(),
            None,
            None,
        )
        .lines;
        assert_eq!(text(&lines), vec!["  let x ", "  = 1;", "", "  z"]);
        assert!(
            lines
                .iter()
                .flat_map(|l| &l.spans)
                .all(|s| s.style.bg.is_none())
        );
    }

    #[test]
    fn only_code_blocks_get_the_panel() {
        let lines = layout(
            &parse("```mermaid\ngraph TD\n```\n\n<div>x</div>\n"),
            40,
            &Images::text(),
            Some(BG),
            None,
        )
        .lines;
        assert_eq!(text(&lines), vec!["graph TD", "", "<div>x</div>"]);
        assert!(
            lines
                .iter()
                .flat_map(|l| &l.spans)
                .all(|s| s.style.bg.is_none())
        );
    }

    #[test]
    fn inline_code_keeps_its_spaces() {
        assert_eq!(plain("run `a  b c` now\n", 8), vec!["run", "a  b c", "now"]);
    }

    type Cells = Vec<(usize, Range<u16>)>;

    /// Each link in the layout as its destination and the cells it takes.
    fn spots(md: &str, width: u16) -> Vec<(String, Cells)> {
        render(&parse(md), width, &no_images())
            .links
            .into_iter()
            .map(|l| (l.link.dest, l.cells))
            .collect()
    }

    fn styled_md(md: &str, width: u16) -> Vec<String> {
        styled(&render(&parse(md), width, &no_images()).lines)
    }

    #[test]
    fn a_hard_break_ends_the_line_and_drops_the_space_before_it() {
        assert_eq!(plain("one  \ntwo three\n", 20), vec!["one", "two three"]);
        assert_eq!(plain("ab\\\ncd\n", 20), vec!["ab", "cd"]);
        assert_eq!(plain("a  \n  \nb\n", 20), vec!["a", "", "b"]);
    }

    #[test]
    fn a_hard_break_inside_a_link_splits_it_in_two() {
        assert_eq!(
            spots("[one  \ntwo](x)\n", 20),
            vec![
                ("x".to_string(), vec![(0, 0..3)]),
                ("x".to_string(), vec![(1, 0..3)])
            ]
        );
    }

    #[test]
    fn a_link_is_one_link_across_style_changes_and_spaces() {
        assert_eq!(
            spots("go [a **b** c](x) now\n", 20),
            vec![("x".to_string(), vec![(0, 3..8)])]
        );
        assert_eq!(
            styled_md("go [a **b** c](x) now\n", 20),
            vec![
                "[go |][a |fg=Blue,UNDERLINED][b|fg=Blue,BOLD | UNDERLINED][ c|fg=Blue,UNDERLINED][ now|]"
            ]
        );
    }

    #[test]
    fn neighbouring_links_merge_only_when_they_are_the_same() {
        assert_eq!(
            spots("[a](x)[b](x) [c](y)[d](z)\n", 20),
            vec![
                ("x".to_string(), vec![(0, 0..2)]),
                ("y".to_string(), vec![(0, 3..4)]),
                ("z".to_string(), vec![(0, 4..5)])
            ]
        );
        // The same link again after other text is a second link.
        assert_eq!(
            spots("[a](x) b [c](x)\n", 20),
            vec![
                ("x".to_string(), vec![(0, 0..1)]),
                ("x".to_string(), vec![(0, 4..5)])
            ]
        );
    }

    #[test]
    fn a_wrapped_link_takes_cells_on_each_line_without_the_broken_space() {
        assert_eq!(
            spots("see [one two three](x)\n", 9),
            vec![("x".to_string(), vec![(0, 4..7), (1, 0..9)])]
        );
        assert_eq!(
            spots("- [abcdefgh](x)\n", 6),
            vec![("x".to_string(), vec![(0, 2..6), (1, 2..6)])]
        );
    }

    #[test]
    fn no_break_spaces_keep_words_together() {
        assert_eq!(plain("go 10&nbsp;km\n", 6), vec!["go", "10\u{a0}km"]);
        assert_eq!(plain("a\u{a0}\u{a0}b\n", 20), vec!["a\u{a0}\u{a0}b"]);
    }

    #[test]
    fn a_link_of_only_spaces_is_left_out() {
        // Its space merges into the one before it, so nothing is drawn for it.
        assert_eq!(
            spots("a [ ](x) [b](y)\n", 20),
            vec![("y".to_string(), vec![(0, 2..3)])]
        );
        assert_eq!(spots("[ ](x) b\n", 20), vec![]);
        // A no-break space is drawn, so its link stays.
        assert_eq!(
            spots("a [\u{a0}](x) b\n", 20),
            vec![("x".to_string(), vec![(0, 2..3)])]
        );
    }

    #[test]
    fn a_link_in_a_table_cell_takes_its_cells() {
        let md = "| a | [bb](x) |\n|---|---|\n| 1 | 2 |\n";
        assert_eq!(spots(md, 40), vec![("x".to_string(), vec![(1, 6..8)])]);
        // Under a quote, after its bar.
        let quoted = "> | a | [bb](x) |\n> |---|---|\n";
        assert_eq!(spots(quoted, 40), vec![("x".to_string(), vec![(1, 8..10)])]);
    }

    #[test]
    fn a_link_wrapped_in_a_table_cell_takes_cells_on_each_line() {
        let md = "| name | note |\n|---|---|\n| a | [one two three four](x) |\n";
        assert_eq!(
            plain(md, 22)[3..5],
            ["│ a    │ one two     │", "│      │ three four  │"]
        );
        assert_eq!(
            spots(md, 22),
            vec![("x".to_string(), vec![(3, 9..16), (4, 9..19)])]
        );
    }

    #[test]
    fn a_link_in_a_card_takes_its_cells() {
        let md = "| tool | isolation mechanism | credentials |\n|---|---|---|\n\
                  | [srt](s) | seatbelt on macOS | runs as you |\n";
        assert_eq!(plain(md, 30)[1], "tool:       srt");
        assert_eq!(spots(md, 30), vec![("s".to_string(), vec![(1, 12..15)])]);
    }

    #[test]
    fn a_tables_links_are_the_same_as_a_grid_or_as_cards() {
        let md = "| [h](a) | b | c |\n|---|---|---|\n| [x](y) [ ](z) | w | [v](u) |\n";
        for width in [12, 60] {
            let dests: Vec<String> = spots(md, width).into_iter().map(|(d, _)| d).collect();
            assert_eq!(dests, vec!["a", "y", "u"], "width {width}");
        }
    }

    #[test]
    fn a_table_link_with_nothing_drawn_is_left_out() {
        // Spaces, even in code, are where a cell's lines break.
        let md = "| [`  `](x) | a [`  `](y) b | c |\n|---|---|---|\n| 1 | 2 | 3 |\n";
        // A header over a column with nothing in it has no card to be on.
        let empty = "| [h](a) | b | c |\n|---|---|---|\n|  | w | v |\n";
        for width in [12, 60] {
            assert_eq!(spots(md, width), vec![], "width {width}");
            let dests: Vec<String> = spots(empty, width).into_iter().map(|(d, _)| d).collect();
            assert_eq!(dests, Vec::<String>::new(), "width {width}");
        }
    }

    #[test]
    fn the_links_are_the_same_at_every_width() {
        let md = "[c](y) aaaa[ ](x)bbbb [d](z) [\u{200b}](w)\n";
        for width in [6, 20] {
            let dests: Vec<String> = spots(md, width).into_iter().map(|(d, _)| d).collect();
            assert_eq!(dests, vec!["y", "z"], "width {width}");
        }
    }

    #[test]
    fn a_style_change_inside_a_word_does_not_break_it() {
        assert_eq!(plain("xx a**b**c\n", 4), vec!["xx", "abc"]);
        assert_eq!(styled_md("a**b**c\n", 4), vec!["[a|][b|BOLD][c|]"]);
    }

    #[test]
    fn highlights_are_reversed_and_tags_coloured_with_no_background_known() {
        assert_eq!(
            styled_md("a ==b c== #d %%e%% f\n", 20),
            vec!["[a |][b c|REVERSED][ |][#d|fg=Magenta][ f|]"]
        );
    }

    #[test]
    fn runs_of_space_become_one_space_in_the_first_style() {
        assert_eq!(
            styled_md("a\n*b* **c** d\n", 20),
            vec!["[a |][b|ITALIC][ |][c|BOLD][ d|]"]
        );
        // A space ending a link and the one after it: the link keeps it.
        assert_eq!(
            styled_md("[a ](x)  b\n", 20),
            vec!["[a |fg=Blue,UNDERLINED][b|]"]
        );
        assert_eq!(
            spots("[a ](x)  b\n", 20),
            vec![("x".to_string(), vec![(0, 0..2)])]
        );
    }

    #[test]
    fn code_spans_keep_their_spaces_in_links_too() {
        assert_eq!(
            spots("x [`a  b`](y) z\n", 20),
            vec![("y".to_string(), vec![(0, 2..6)])]
        );
        assert_eq!(plain("x `a  b` z\n", 5), vec!["x", "a  b", "z"]);
    }

    #[test]
    fn figures_show_their_source() {
        assert_eq!(
            plain("```mermaid\ngraph TD\n  A --> B\n```\n", 40),
            vec!["graph TD", "  A --> B"]
        );
    }

    #[test]
    fn a_table_that_fits_is_drawn_as_text() {
        assert_eq!(
            plain("> | a | b |\n> |---|---|\n> | 1 | 2 |\n", 40),
            vec![
                "│ ┌───┬───┐",
                "│ │ a │ b │",
                "│ ├───┼───┤",
                "│ │ 1 │ 2 │",
                "│ └───┴───┘",
            ]
        );
    }

    /// The text drawn on each line of `layout`, a cell at a time.
    fn drawn_cells(layout: &Layout, width: u16) -> Vec<Vec<String>> {
        let lines = layout.lines.iter();
        let cells = lines.map(|line| {
            // Room to draw past the edge.
            let mut buf = Buffer::empty(Rect::new(0, 0, width * 2, 1));
            buf.set_line(0, 0, line, width * 2);
            buf.content.iter().map(|c| c.symbol().to_string()).collect()
        });
        cells.collect()
    }

    /// Lam followed by alef, which unicode-width counts as the one letter
    /// a font joins them into, and a terminal draws in two cells.
    const LAM_ALEF: &str = "\u{644}\u{627}";

    #[test]
    fn lam_alef_wraps_and_links_by_the_cells_it_is_drawn_in() {
        let words = [LAM_ALEF; 12].join(" ");
        let md = format!("{words} [{LAM_ALEF}](b.md) [end](c.md)\n");
        for width in 8..60 {
            let layout = render(&parse(&md), width, &no_images());
            let cells = drawn_cells(&layout, width);
            for line in &cells {
                let past: String = line[usize::from(width)..].concat();
                assert_eq!(past.trim(), "", "width {width}: {line:?}");
            }
            for (spot, text) in layout.links.iter().zip([LAM_ALEF, "end"]) {
                let (row, cols) = spot.cells[0].clone();
                let cols = usize::from(cols.start)..usize::from(cols.end);
                assert_eq!(cells[row][cols].concat(), text, "width {width}");
            }
        }
    }

    #[test]
    fn a_tab_stops_where_the_text_before_it_is_drawn() {
        for text in ["ab", "\u{1b}[1mab", LAM_ALEF, "ｶﾞ", "👍🏽", "日本語"] {
            let mut col = 0;
            let expanded = expand_tabs(&format!("{text}\t|"), &mut col);
            let mut buf = Buffer::empty(Rect::new(0, 0, 12, 1));
            buf.set_string(0, 0, expanded, Style::new());
            let bar = buf.content.iter().position(|c| c.symbol() == "|").unwrap();
            assert_eq!(bar % TAB_WIDTH, 0, "{text}");
            assert_eq!(bar + 1, col, "{text}");
        }
    }

    #[test]
    fn a_table_keeps_its_borders_in_line_whatever_its_characters() {
        for text in [LAM_ALEF, "ｶﾞ", "a\u{1b}b"] {
            let md = format!("| a | b |\n|---|---|\n| {text} {text} | [x](x.md) |\n| c | d |\n");
            let layout = render(&parse(&md), 40, &no_images());
            let cells = drawn_cells(&layout, 40);
            let borders = |row: &[String]| -> Vec<usize> {
                (0..row.len()).filter(|&i| row[i] == "│").collect()
            };
            assert_eq!(borders(&cells[1]).len(), 3);
            assert_eq!(borders(&cells[3]), borders(&cells[1]), "{text}");
            let (row, cols) = layout.links[0].cells[0].clone();
            assert_eq!(cells[row][usize::from(cols.start)], "x", "{text}");
        }
    }

    #[test]
    fn a_wide_table_wraps_to_the_width_left_by_its_prefix() {
        assert_eq!(
            plain(
                "> | name | note |\n> |---|---|\n> | a | one two three four |\n",
                24
            ),
            vec![
                "│ ┌──────┬─────────────┐",
                "│ │ name │ note        │",
                "│ ├──────┼─────────────┤",
                "│ │ a    │ one two     │",
                "│ │      │ three four  │",
                "│ └──────┴─────────────┘",
            ]
        );
    }

    #[test]
    fn a_table_is_text_even_with_graphics() {
        let md = "| alpha | beta |\n|---|---|\n| 1 | 2 |\n";
        let doc = parse(md);
        assert_eq!(images::key(&doc.blocks[0]), None);
        for width in [40, 15, 8] {
            let graphics = render(&doc, width, &Images::new((10, 20)));
            let text = render(&doc, width, &Images::text());
            assert!(graphics.placements().is_empty());
            assert_eq!(graphics.lines, text.lines, "width {width}");
        }
    }

    /// Images with `src` ready, each `px` pixels, in a store with 10x20 cells.
    fn ready(images: &[(&str, (u32, u32))]) -> Images {
        use crate::images::tests::{file_key, job, png, settle};
        let mut store = Images::new((10, 20));
        for (src, (w, h)) in images {
            store.request(file_key(src), job(png(*w, *h)));
        }
        settle(&mut store);
        store
    }

    fn id(images: &Images, src: &str) -> u32 {
        images
            .ready(&crate::images::tests::file_key(src))
            .unwrap()
            .id
    }

    #[test]
    fn text_mode_shows_image_blocks_as_their_source_in_code_style() {
        let md = "![a cat](cat.png)\n\n```mermaid\ngraph TD\n```\n\n| a |\n|---|\n\n# Title\n";
        let layout = render(&parse(md), 40, &Images::text());
        let text: Vec<String> = layout.lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(
            text,
            vec![
                "![a cat](cat.png)",
                "",
                "graph TD",
                "",
                "┌───┐",
                "│ a │",
                "└───┘",
                "",
                "Title"
            ]
        );
        for row in [0, 2] {
            assert_eq!(layout.lines[row].spans[0].style, CODE, "row {row}");
        }
        // Tables are drawn, not shown as code, and fit the width.
        for row in [4, 8] {
            assert_ne!(layout.lines[row].spans[0].style, CODE, "row {row}");
        }
        let wide = render(&parse("| aaaa | bbbb |\n|---|---|\n"), 8, &Images::text());
        let text: Vec<String> = wide.lines.iter().map(|l| l.to_string()).collect();
        assert!(text.iter().all(|l| l.width() <= 8), "{text:?}");
        assert!(layout.placements().is_empty());
        // The image is shown as written, not rebuilt from its parts.
        let md = "> ![a \\] b](<my diagram.png> \"Title\")\n";
        let layout = render(&parse(md), 60, &Images::text());
        assert_eq!(
            layout.lines[0].to_string(),
            "│ ![a \\] b](<my diagram.png> \"Title\")"
        );
    }

    #[test]
    fn an_image_not_ready_shows_its_alt_text() {
        assert_eq!(plain("![a cat](cat.png)\n", 40), vec!["[image: a cat]"]);
    }

    #[test]
    fn a_ready_image_reserves_rows_of_placeholder_cells() {
        let images = ready(&[("cat.png", (30, 40))]);
        let id = id(&images, "cat.png");
        let layout = render(&parse("one\n\n![cat](cat.png)\n\ntwo\n"), 40, &images);
        let text: Vec<String> = layout.lines.iter().map(|l| l.to_string()).collect();
        // 30x40 px is 3x2 cells; each row is one span coloured with the id.
        assert_eq!(
            text,
            vec![
                "one".to_string(),
                String::new(),
                kitty::cell(0, 0) + &kitty::cell(0, 1) + &kitty::cell(0, 2),
                kitty::cell(1, 0) + &kitty::cell(1, 1) + &kitty::cell(1, 2),
                String::new(),
                "two".to_string(),
            ]
        );
        assert_eq!(layout.lines[2].spans[0].style.fg, Some(kitty::colour(id)));
        let image = Placement {
            id,
            cols: 3,
            rows: 2,
        };
        assert_eq!(
            layout.blocks,
            vec![
                BlockRows {
                    span: 0..4,
                    rows: 0..1,
                    image: None,
                    heading: None,
                },
                BlockRows {
                    span: 5..21,
                    rows: 2..4,
                    image: Some(image),
                    heading: None,
                },
                BlockRows {
                    span: 22..26,
                    rows: 5..6,
                    image: None,
                    heading: None,
                },
            ]
        );
        assert_eq!(layout.placements(), vec![image]);
    }

    #[test]
    fn a_wide_image_fits_inside_its_prefix() {
        let images = ready(&[("wide.png", (1000, 100))]);
        let layout = render(&parse("> - ![w](wide.png)\n"), 24, &images);
        // The quote bar and list marker take 4 of the 24 columns.
        let image = layout.placements()[0];
        assert_eq!((image.cols, image.rows), (20, 1));
        assert!(layout.lines[0].to_string().starts_with("│ • \u{10EEEE}"));
        // Quote, list, then the image inside them.
        assert_eq!(layout.blocks.len(), 3);
        assert_eq!(layout.blocks[2].image, Some(image));
        for line in &layout.lines {
            assert!(line.width() <= 24, "{line:?}");
        }
    }

    #[test]
    fn one_image_shown_at_two_sizes_keeps_the_second_as_text() {
        let images = ready(&[("wide.png", (1000, 100))]);
        let layout = render(&parse("![w](wide.png)\n\n> ![w](wide.png)\n"), 41, &images);
        assert_eq!(layout.placements().len(), 1);
        assert_eq!(layout.lines.last().unwrap().to_string(), "│ [image: w]");
    }

    /// The key of the image of `doc`'s first block, a heading, laid out in
    /// `cols` columns, or `None` without a system font.
    fn heading_key(doc: &Document, cols: u16) -> Option<images::Key> {
        let BlockKind::Heading { level, content } = &doc.blocks[0].kind else {
            panic!("not a heading");
        };
        let wanted = heading::wanted(*level, content, theme::current(), cols)?;
        Some(images::Key(wanted.name))
    }

    #[test]
    fn a_long_heading_image_wraps_rather_than_shrinks() {
        use crate::images::tests::{job, png, settle};
        let md = format!("## {}\n", "a long heading ".repeat(10));
        let doc = parse(&md);
        let Some(narrow) = heading_key(&doc, 40) else {
            return;
        };
        // Wrapped at 40 columns, so drawn apart from the line at 400.
        assert_ne!(heading_key(&doc, 400), Some(narrow.clone()));
        let mut store = Images::new((10, 20));
        let layout = render(&doc, 40, &store);
        let names: Vec<_> = layout.headings.iter().map(|h| &h.name).collect();
        assert_eq!(names, [&narrow.0]);
        // Lines of two rows each, as wide as the view.
        store.request(narrow, job(png(400, 40 * 4)));
        settle(&mut store);
        let layout = render(&doc, 40, &store);
        let sizes: Vec<_> = layout
            .placements()
            .iter()
            .map(|p| (p.cols, p.rows))
            .collect();
        assert_eq!(sizes, [(40, 8)]);
    }

    #[test]
    fn an_image_among_html_paragraphs_shows_as_markdown_without_graphics() {
        for md in [
            "> <p>one</p>\n> <p><img src=\"a.png\"></p>\n> <p>two</p>\n",
            "<p>one</p>\r\n<p><img src=\"a.png\"></p>\r\n<p>two</p>\r\n",
            "  <p>one</p>\n<p><img src=\"a.png\"></p>\n<p>two</p>\n",
        ] {
            let doc = doc::parse(md);
            let layout = render(&doc, 40, &Images::text());
            let shown: Vec<String> = layout.lines.iter().map(Line::to_string).collect();
            let image = |l: &String| l.trim_start_matches("│ ") == "![](a.png)";
            assert!(shown.iter().any(image), "{md:?}: {shown:?}");
        }
    }

    #[test]
    fn heading_images_are_asked_for_only_with_graphics() {
        let doc = parse("# Title\n");
        assert!(render(&doc, 40, &Images::text()).headings.is_empty());
    }

    #[test]
    fn a_heading_image_shrinks_by_whole_rows_then_falls_back_to_text() {
        use crate::images::tests::{job, png, settle};
        let doc = parse("# Title\n");
        let mut store = Images::new((10, 20));
        // A level-one heading drawn 40 by 3 cells. One word wraps the same
        // at every width, so has one image.
        // No heading image without a system font.
        let Some(key) = heading_key(&doc, 80) else {
            return;
        };
        assert_eq!(heading_key(&doc, 13), Some(key.clone()));
        store.request(key, job(png(400, 60)));
        settle(&mut store);
        let size = |width| {
            let layout = render(&doc, width, &store);
            layout.placements().first().map(|p| (p.cols, p.rows))
        };
        assert_eq!(size(80), Some((40, 3)));
        assert_eq!(size(30), Some((27, 2)));
        assert_eq!(size(13), None);
        assert_eq!(plain("# Title\n", 13), vec!["Title"]);
    }

    #[test]
    fn no_line_is_wider_than_the_view() {
        let md = "# A heading that is long\n\n> - quoted list item with words\n\n```\na long line of code here\n```\n\n---\n\n- | a | 日本語 |\n  |---|---|\n  | b | c |\n";
        for panel in [None, Some(BG)] {
            for width in 8..30u16 {
                for line in layout(&parse(md), width, &no_images(), panel, None).lines {
                    assert!(line.width() <= width as usize, "width {width}: {line:?}");
                }
            }
        }
    }

    #[test]
    fn coloured_code_with_an_emoji_keeps_to_the_width() {
        // Outside a string, JSON matches each of these characters on its own.
        let doc = parse("```json\n[ ❤\u{fe0f} xxxx👍🏽xxxx\n```\n");
        let syntaxes = Some(highlight::syntax_set());
        for width in 6..20 {
            let layout = layout(&doc, width, &no_images(), Some(BG), syntaxes);
            for line in &layout.lines {
                assert_eq!(spans_width(&line.spans), usize::from(width), "{line:?}");
            }
        }
    }

    #[test]
    fn a_code_panel_broken_before_a_wide_character_is_searched_without_its_filler() {
        // One column is left for "界", so the panel fills it with a space.
        // An emoji and its skin tone, and a sound mark, take the columns they
        // are drawn in.
        for start in ["xxxx", "👍🏽", "👍🏽xx", "ｶﾞx"] {
            let doc = parse(&format!("```\n{start}xxxxx界\n```\n"));
            let layout = layout(&doc, 10, &no_images(), Some(BG), None);
            assert_eq!(crate::search::find("x界", &layout).len(), 1);
            assert_eq!(crate::search::find("x 界", &layout), []);
        }
    }

    #[test]
    fn a_figure_that_failed_shows_why_above_its_source() {
        let doc = parse("> ```mermaid\n> graph LR\n> ```\n");
        let BlockKind::Quote(inner) = &doc.blocks[0].kind else {
            panic!("not a quote");
        };
        let mut images = no_images();
        let key = images::key(&inner[0]).unwrap();
        images.request(key, Box::new(|| Err("mermaid: boom".into())));
        crate::images::tests::settle(&mut images);
        let lines: Vec<String> = render(&doc, 40, &images)
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(
            lines,
            vec!["│ mermaid: boom; showing the source", "│ graph LR"]
        );
        // A narrow pane wraps the note rather than cutting it off.
        let narrow: Vec<String> = render(&doc, 20, &images)
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(
            narrow,
            vec!["│ mermaid: boom;", "│ showing the source", "│ graph LR"]
        );
        // And the note is searched across its wrap.
        let found = crate::search::find("boom; showing", &render(&doc, 20, &images));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rows(), 0..2);
    }

    fn highlighted(md: &str, width: u16, ready: bool) -> Vec<Line<'static>> {
        let set = ready.then(highlight::syntax_set);
        layout(&parse(md), width, &no_images(), Some(BG), set).lines
    }

    /// The colour of the first piece of a line holding `text`.
    fn fg_of(lines: &[Line], text: &str) -> Option<Color> {
        let span = lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content.contains(text));
        span.unwrap().style.fg
    }

    #[test]
    fn code_is_coloured_by_its_language_on_the_panel() {
        let md = "```rust\n// note\nfn add(a: Vec<u8>) { \"hi\"; 1; add(2) }\n```\n";
        let lines = highlighted(md, 60, true);
        let dim = lines[1].spans[0].style;
        assert!(dim.add_modifier.contains(Modifier::DIM), "{dim:?}");
        let code = &lines[2..3];
        assert_eq!(fg_of(code, "fn"), Some(Color::Magenta));
        assert_eq!(fg_of(code, "add"), Some(Color::Blue));
        assert_eq!(fg_of(code, "Vec"), Some(Color::Yellow));
        assert_eq!(fg_of(code, "hi"), Some(Color::Green));
        assert_eq!(fg_of(code, "1"), Some(Color::Cyan));
        for line in &lines {
            assert_eq!(line.width(), 60, "{line:?}");
            assert!(
                line.spans.iter().all(|s| s.style.bg == Some(BG)),
                "{line:?}"
            );
        }
    }

    #[test]
    fn diff_lines_are_coloured_by_their_first_character() {
        let md =
            "```diff\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n same\n-old\n+new\n```\n";
        let lines = highlighted(md, 30, true);
        let style = |row: usize| lines[row].spans[0].style;
        for row in 1..=3 {
            assert!(
                style(row).add_modifier.contains(Modifier::BOLD),
                "row {row}"
            );
        }
        assert_eq!(style(4).fg, Some(Color::Cyan));
        assert_eq!(style(5).fg, None);
        assert_eq!(style(6).fg, Some(Color::Red));
        assert_eq!(style(7).fg, Some(Color::Green));
        assert!(
            lines
                .iter()
                .all(|l| l.spans.iter().all(|s| s.style.bg == Some(BG)))
        );
        let patch = highlighted("```patch\n+new\n```\n", 30, false);
        assert_eq!(patch[1].spans[0].style.fg, Some(Color::Green));
    }

    #[test]
    fn unknown_or_missing_languages_stay_yellow() {
        for md in ["```nosuchlang\nlet x = 1;\n```\n", "```\nlet x = 1;\n```\n"] {
            let lines = highlighted(md, 20, true);
            assert_eq!(lines[1].spans[0].style, CODE.bg(BG), "{md}");
        }
    }

    #[test]
    fn code_is_yellow_until_the_syntaxes_are_ready() {
        let lines = highlighted("```rust\nfn main() {}\n```\n", 20, false);
        assert_eq!(lines[1].spans[0].style, CODE.bg(BG));
    }

    #[test]
    fn highlighted_lines_break_at_the_edge_in_their_colours() {
        let md = "```rust\nlet s = \"abcdefghijkl\";\n\tlet t = 1;\n```\n";
        let lines = highlighted(md, 10, true);
        assert_eq!(
            text(&lines),
            vec![
                "          ",
                "let s = \"a",
                "bcdefghijk",
                "l\";       ",
                "    let t ",
                "= 1;      ",
                "          ",
            ]
        );
        for line in &lines {
            assert_eq!(line.width(), 10, "{line:?}");
        }
        assert_eq!(fg_of(&lines[2..3], "bcd"), Some(Color::Green));
        assert_eq!(fg_of(&lines[3..4], "l"), Some(Color::Green));
        assert_eq!(fg_of(&lines[4..5], "let"), Some(Color::Magenta));
    }

    /// Each line as its text, then each span's text and style in brackets,
    /// so a test pins both what is drawn and how.
    fn styled(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                let spans: Vec<String> = l
                    .spans
                    .iter()
                    .map(|s| {
                        let st = s.style;
                        let mut tags = Vec::new();
                        if let Some(fg) = st.fg {
                            tags.push(format!("fg={fg}"));
                        }
                        if let Some(bg) = st.bg {
                            tags.push(format!("bg={bg}"));
                        }
                        if !st.add_modifier.is_empty() {
                            tags.push(format!("{:?}", st.add_modifier));
                        }
                        format!("[{}|{}]", s.content, tags.join(","))
                    })
                    .collect();
                spans.concat()
            })
            .collect()
    }

    /// A document with every kind of block `contents` handles.
    const EVERY_KIND: &str = "\
# One [a](x)

## Two

### Three

#### Four

text with [a link](y) in it

---

<div>x</div>

3. three
4. [ ] open
5.

- loose

- [x] done

> - in a quote
>
>   ---

```mermaid
graph TD
```

- ![two
  lines](cat.png)

> ```
> code
> ```
";

    /// In text mode every block is text: headings, links, rules, HTML,
    /// ordered, task, empty and loose list items, quotes, figures and images
    /// as their source, and code indented inside a quote with no panel.
    #[test]
    fn every_block_kind_without_graphics_is_pinned() {
        let layout = layout(&parse(EVERY_KIND), 16, &Images::text(), None, None);
        let got = styled(&layout.lines);
        let want = vec![
            "[One |fg=Magenta,BOLD | UNDERLINED][a|fg=Blue,BOLD | UNDERLINED]",
            "",
            "[Two|fg=Cyan,BOLD]",
            "",
            "[Three|fg=Green,BOLD]",
            "",
            "[Four|BOLD]",
            "",
            "[text with |][a link|fg=Blue,UNDERLINED]",
            "[in it|]",
            "",
            "[────────────────|DIM]",
            "",
            "[<div>x</div>|DIM]",
            "",
            "[3. |fg=Blue][three|]",
            "[4. [ ] |fg=Blue][open|]",
            "[5.|fg=Blue]",
            "",
            "[• |fg=Blue][loose|]",
            "",
            "[• [x] |fg=Blue][done|]",
            "",
            "[│ |fg=DarkGray][• |fg=Blue][in a quote|]",
            "[│|fg=DarkGray]",
            "[│ |fg=DarkGray][  |][────────────|DIM]",
            "",
            "[graph TD|fg=Yellow]",
            "",
            "[• |fg=Blue][![two lines](c|fg=Yellow]",
            "[  |][at.png)|fg=Yellow]",
            "",
            "[│ |fg=DarkGray][  |][code|fg=Yellow]",
        ];
        assert_eq!(got, want);
        let links: Vec<_> = layout
            .links
            .iter()
            .map(|l| (l.link.dest.clone(), l.cells.clone()))
            .collect();
        assert_eq!(
            links,
            vec![
                ("x".to_string(), vec![(0, 4..5)]),
                ("y".to_string(), vec![(8, 10..16)])
            ]
        );
        let rows: Vec<_> = layout.blocks.iter().map(|b| b.rows.clone()).collect();
        assert_eq!(
            rows,
            vec![
                0..1,
                2..3,
                4..5,
                6..7,
                8..10,
                11..12,
                13..14,
                15..18,
                15..16,
                16..17,
                19..22,
                19..20,
                21..22,
                23..26,
                23..26,
                23..24,
                25..26,
                27..28,
                29..31,
                29..31,
                32..33,
                32..33,
            ]
        );
    }

    /// With graphics but nothing ready, figures show their source in cyan and
    /// images their alt text.
    #[test]
    fn every_block_kind_with_graphics_not_ready_is_pinned() {
        let layout = layout(&parse(EVERY_KIND), 16, &no_images(), None, None);
        let got = styled(&layout.lines);
        let want = vec![
            "[One |fg=Magenta,BOLD | UNDERLINED][a|fg=Blue,BOLD | UNDERLINED]",
            "",
            "[Two|fg=Cyan,BOLD]",
            "",
            "[Three|fg=Green,BOLD]",
            "",
            "[Four|BOLD]",
            "",
            "[text with |][a link|fg=Blue,UNDERLINED]",
            "[in it|]",
            "",
            "[────────────────|DIM]",
            "",
            "[<div>x</div>|DIM]",
            "",
            "[3. |fg=Blue][three|]",
            "[4. [ ] |fg=Blue][open|]",
            "[5.|fg=Blue]",
            "",
            "[• |fg=Blue][loose|]",
            "",
            "[• [x] |fg=Blue][done|]",
            "",
            "[│ |fg=DarkGray][• |fg=Blue][in a quote|]",
            "[│|fg=DarkGray]",
            "[│ |fg=DarkGray][  |][────────────|DIM]",
            "",
            "[graph TD|fg=Cyan]",
            "",
            "[• |fg=Blue][[image: two|]",
            "[  |][lines]|]",
            "",
            "[│ |fg=DarkGray][  |][code|fg=Yellow]",
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn code_is_coloured_without_a_panel_too() {
        let md = "```rust\nfn main() {}\n```\n";
        let set = Some(highlight::syntax_set());
        let lines = layout(&parse(md), 20, &no_images(), None, set).lines;
        assert_eq!(fg_of(&lines, "fn"), Some(Color::Magenta));
        assert!(
            lines
                .iter()
                .all(|l| l.spans.iter().all(|s| s.style.bg.is_none()))
        );
    }

    #[test]
    fn frontmatter_shows_as_dimmed_properties() {
        let md = "---\ntitle: A note\ntags: [one, two]\nurl: https://x.org\n---\n# Title\n";
        assert_eq!(
            plain(md, 40),
            vec![
                "title  A note",
                "tags   one, two",
                "url    https://x.org",
                "",
                "Title",
            ]
        );
        let layout = render(&parse(md), 40, &no_images());
        let spots: Vec<_> = layout.links.iter().map(|s| s.cells.clone()).collect();
        assert_eq!(spots, vec![vec![(2, 7..20)]]);
        assert_eq!(layout.links[0].link, Link::from("https://x.org"));
        let key = &layout.lines[0].spans[0];
        assert!(key.style.add_modifier.contains(Modifier::DIM), "{key:?}");
    }

    #[test]
    fn frontmatter_values_wrap_under_their_column() {
        let md = "---\nsummary: one two three four\nauthor:\n  name: Ann\n---\n";
        assert_eq!(
            plain(md, 21),
            vec![
                "summary  one two",
                "         three four",
                "author   name: Ann"
            ]
        );
        // A key wider than a third of the view has its value under it.
        let md = "---\na_very_long_key: v\nk: w\n---\n";
        assert_eq!(plain(md, 30), vec!["a_very_long_key", "   v", "k  w"]);
    }

    #[test]
    fn unreadable_frontmatter_shows_as_its_text() {
        assert_eq!(
            plain("---\njust words\n---\n\nAfter\n", 40),
            vec!["just words", "", "After"]
        );
        assert_eq!(plain("+++\nt = 1\n+++\n", 40), vec!["t = 1"]);
    }

    #[test]
    fn a_later_rule_and_heading_are_unchanged() {
        assert_eq!(
            plain("---\nk: v\n---\ntext\n\n---\n", 10),
            vec!["k  v", "", "text", "", "──────────"]
        );
    }

    #[test]
    fn wiki_links_in_frontmatter_can_be_followed() {
        let md = "---\nup: \"[[Parent]]\"\nrelated: [\"[[A|the a]]\", \"[[B]]\"]\n---\n";
        assert_eq!(plain(md, 40), vec!["up       Parent", "related  the a, B"]);
        let layout = render(&parse(md), 40, &no_images());
        let found: Vec<_> = layout
            .links
            .iter()
            .map(|s| (s.link.dest.as_str(), s.link.wiki, s.cells.clone()))
            .collect();
        assert_eq!(
            found,
            vec![
                ("Parent", true, vec![(0, 9..15)]),
                ("A", true, vec![(1, 9..14)]),
                ("B", true, vec![(1, 16..17)]),
            ]
        );
    }

    #[test]
    fn html_scripts_keys_and_underline_are_styled() {
        let lines = render(
            &parse("H<sub>2</sub>O <sup>2n</sup> <sup>Q</sup> <kbd>Ctrl</kbd> <u>u</u> <sub>a b</sub>\n"),
            40,
            &no_images(),
        )
        .lines;
        // Q and b have no raised or lowered form, so their runs are dim.
        assert_eq!(
            styled(&lines),
            ["[H₂O ²ⁿ |][Q|DIM][ |][Ctrl|REVERSED][ |][u|UNDERLINED][ |][a b|DIM]"]
        );
    }

    #[test]
    fn html_in_a_table_cell_reads_as_in_a_paragraph() {
        let html = "H<sub>2</sub>O <sup>Q</sup> <kbd>Ctrl</kbd> <b>b <i>i</i></b> <u>u</u> \
                    <s>s</s> <a href=\"x\">l</a> <x>y</x> <img src=\"i.png\" alt=\"A\"> z";
        let paragraph = styled(&render(&parse(html), 80, &no_images()).lines).remove(0);
        let table = format!("| h |\n|---|\n| {html} |\n| <b>open | </b>\n| c |");
        let lines = styled(&render(&parse(&table), 80, &no_images()).lines);
        assert!(lines[3].contains(&paragraph), "{paragraph}\n{}", lines[3]);
        // A tag left open ends with its cell.
        assert!(lines[4].contains("[open|BOLD]"), "{}", lines[4]);
        assert!(lines[5].contains("[c"), "{}", lines[5]);
        assert!(!lines[5].contains("BOLD"), "{}", lines[5]);
        assert_eq!(spots(&table, 80).len(), 1);
    }

    #[test]
    fn an_escaped_pipe_in_html_in_a_table_cell_is_a_pipe() {
        let md = "| <a href=\"u?q=a\\|b\">l</a> <img src=\"i.png\" alt=\"a \\| b\"> <x y=\"\\|\"> |\n|---|\n";
        assert_eq!(plain(md, 60)[1], "│ l [image: a | b] <x y=\"|\"> │");
        assert_eq!(spots(md, 60), [("u?q=a|b".to_string(), vec![(1, 2..3)])]);
    }

    #[test]
    fn references_in_a_table_cell_read_as_in_a_paragraph() {
        for (text, shown) in [
            ("[docs][1]", "docs"),
            ("[Guide][]", "Guide"),
            ("[guide]", "guide"),
            ("![pic][1]", "[image: pic]"),
            ("x[^note]", "x[1]"),
            ("[none][] and [^none]", "[none][] and [^none]"),
        ] {
            let md = format!(
                "{text}\n\n| h |\n|---|\n| {text} |\n\n\
                 [1]: https://x.y\n[guide]: https://g.h\n\n[^note]: In table.\n"
            );
            let layout = render(&parse(&md), 60, &no_images());
            let lines = styled(&layout.lines);
            assert_eq!(texts(&layout)[0], shown);
            assert!(lines[5].contains(&lines[0]), "{}\n{}", lines[0], lines[5]);
            let dests = |row| -> Vec<&str> {
                let on = layout.links.iter().filter(|l| l.cells[0].0 == row);
                on.map(|l| l.link.dest.as_str()).collect()
            };
            assert_eq!(dests(0), dests(5), "{text}");
        }
    }

    #[test]
    fn a_footnote_referenced_only_in_a_table_cell_is_numbered_and_listed() {
        let md = "a[^b]\n\n| h |\n|---|\n| x[^note] |\n\n[^note]: In table.\n[^b]: First.\n";
        let lines = plain(md, 40);
        assert_eq!(lines[5], "│ x[2] │");
        assert_eq!(lines[lines.len() - 2..], ["1. First. ↩", "2. In table. ↩"]);
    }

    #[test]
    fn a_comment_in_a_table_cell_is_hidden() {
        assert_eq!(
            plain(
                "| x <!-- hidden --> y | z <!-- c --> |\n|---|---|\n| <!-- a --> | w |\n",
                40
            ),
            [
                "┌─────┬───┐",
                "│ x y │ z │",
                "├─────┼───┤",
                "│     │ w │",
                "└─────┴───┘"
            ]
        );
    }

    #[test]
    fn links_either_side_of_a_br_in_a_table_cell_take_their_own_cells() {
        let md = "| [aa](x)<br>b [cc](y) | d |\n|---|---|\n| 1 | [2](z) |\n";
        let link = |dest: &str, row, cols| (dest.to_string(), vec![(row, cols)]);
        assert_eq!(
            spots(md, 40),
            [link("x", 1, 2..4), link("y", 2, 4..6), link("z", 4, 9..10)]
        );
    }

    #[test]
    fn html_comments_and_breaks_render() {
        assert_eq!(
            plain(
                "one <!-- hidden --> two<br>three\n\n<!--\nall\n-->\n\nend\n",
                40
            ),
            ["one two", "three", "", "end"]
        );
    }

    #[test]
    fn details_start_shut_unless_open_and_flip() {
        let md = "<details>\n<summary>More</summary>\n\nhidden\n\n</details>\n\n\
                  <details open><summary>Shown</summary>\n\n- body\n\n</details>\n";
        let doc = parse(md);
        let text = |layout: &Layout| -> Vec<String> {
            let line = |l: &Line| l.spans.iter().map(|s| s.content.as_ref()).collect();
            layout.lines.iter().map(line).collect()
        };
        let layout = render(&doc, 20, &no_images());
        assert_eq!(text(&layout), ["▸ More", "", "▾ Shown", "  • body"]);
        let folds: Vec<_> = layout.folds.iter().map(|f| (f.at, f.open)).collect();
        assert_eq!(folds, [(0, false), (55, true)]);
        let layout = render_folds(&doc, 20, &no_images(), &HashSet::from([0, 55]));
        assert_eq!(text(&layout), ["▾ More", "  hidden", "", "▸ Shown"]);
    }

    /// Columns past the last a terminal can have: what a list nested
    /// thousands deep puts before its text.
    const PAST_LAST: usize = u16::MAX as usize + 5;

    #[test]
    fn spots_past_the_last_column_stay_past_it() {
        let md = "a [l](u) bc\n\n- [ ] task\n\n| a |\n|-|\n| [t](v) |\n\n\
                  > [!note]- Title\n> body\n\n```\n界界\n```\n";
        let doc = parse(md);
        let images = no_images();
        let mut ctx = Ctx {
            source: &doc.source,
            images: &images,
            layout: Layout::default(),
            sizes: HashMap::new(),
            panel: Some(Color::Black),
            syntaxes: None,
            flipped: &HashSet::new(),
            embedded: None,
        };
        let wide = [Span::raw(" ".repeat(PAST_LAST))];
        blocks(&doc.blocks, 80, &wide, &wide, false, &mut ctx);
        let layout = ctx.layout;
        let mut cols: Vec<u16> = Vec::new();
        for spot in &layout.links {
            cols.extend(spot.cells.iter().map(|(_, c)| c.start));
        }
        cols.extend(layout.tasks.iter().map(|t| t.cell.1.start));
        cols.extend(layout.folds.iter().map(|f| f.cell.1.start));
        cols.extend(layout.joins.iter().map(|j| j.col));
        cols.extend(layout.joins.iter().filter_map(|j| j.end));
        assert_eq!(layout.links.len(), 2);
        assert_eq!(layout.tasks.len(), 1);
        assert_eq!(layout.folds.len(), 1);
        assert!(layout.joins.iter().any(|j| j.end.is_some()));
        assert!(cols.iter().all(|&c| c == u16::MAX), "{cols:?}");
    }

    #[test]
    fn nesting_too_deep_to_draw_shows_its_text_at_the_deepest_level() {
        // Far deeper than smd used to manage before running out of stack,
        // on a small stack so that would show quickly.
        for unit in ["> ", "- ", "> - "] {
            let md = format!("{}deep\n", unit.repeat(5000));
            let run = move || {
                let lines = plain(&md, 400);
                (lines.last().cloned(), lines.len())
            };
            let thread = std::thread::Builder::new().stack_size(512 << 10);
            let (last, rows) = thread.spawn(run).unwrap().join().unwrap();
            let last = last.unwrap_or_default();
            assert!(last.ends_with("deep"), "{unit:?}: {last:?}");
            assert!(last.width() < 250, "{unit:?}: {}", last.width());
            assert!(rows < 100, "{unit:?}: {rows}");
        }
    }

    #[test]
    fn a_long_word_with_wide_and_joined_characters_breaks_between_them() {
        let word = "abcdefghij日本語klmnop❤\u{fe0f}qrst👨\u{200d}👩\u{200d}👧uvwe\u{301}xyz";
        assert_eq!(
            plain(&format!("{word}\n"), 7),
            [
                "abcdefg",
                "hij日本",
                "語klmno",
                "p❤\u{fe0f}qrst",
                "👨\u{200d}👩\u{200d}👧uvwe\u{301}x",
                "yz"
            ]
        );
        assert_eq!(
            plain(&format!("```\n{word}\n```\n"), 7),
            [
                "  abcde",
                "  fghij",
                "  日本",
                "  語klm",
                "  nop❤\u{fe0f}",
                "  qrst",
                "  👨\u{200d}👩\u{200d}👧uvw",
                "  e\u{301}xyz"
            ]
        );
    }

    /// The most columns that prefixes such as quote bars take in `blocks`.
    fn deepest(blocks: &[Block]) -> usize {
        let of = |kind: &BlockKind| match kind {
            BlockKind::Quote(inner)
            | BlockKind::Callout { blocks: inner, .. }
            | BlockKind::Details { blocks: inner, .. } => 2 + deepest(inner),
            BlockKind::List { start, items, .. } => {
                let last = start.map_or(0, |s| s + items.len() as u64);
                let inner = items.iter().map(|i| deepest(&i.blocks)).max();
                6 + last.to_string().len() + inner.unwrap_or(0)
            }
            BlockKind::Definition { definitions, .. } => {
                let inner = definitions.iter().map(|d| deepest(d)).max();
                DEFINITION_INDENT + inner.unwrap_or(0)
            }
            BlockKind::Embed { doc, .. } => 3 + deepest(&doc.blocks),
            _ => 2,
        };
        blocks.iter().map(|b| of(&b.kind)).max().unwrap_or(0)
    }

    /// Whether `line` is drawn as wide as it is measured, a piece at a time.
    fn in_step(line: &Line) -> bool {
        line.spans.iter().all(|span| {
            let pieces: usize = clusters(&span.content).map(drawn_width).sum();
            let shown = span.styled_graphemes(Style::new());
            let shown: usize = shown.map(|g| usize::from(g.symbol.cell_width())).sum();
            shown == pieces && !span.content.contains('\u{200d}')
        })
    }

    /// Check what must hold for any layout: rows and columns that are there,
    /// in order, no line wider than `width` where the text has room, and
    /// links that are drawn where the layout says.
    fn check(doc: &Document, layout: &Layout, width: u16) {
        let rows = layout.lines.len();
        let widths: Vec<usize> = layout.lines.iter().map(|l| spans_width(&l.spans)).collect();
        let widest = clusters(&doc.source).map(drawn_width).max();
        // The room a table drawn as cards needs, at the most.
        let room = deepest(&doc.blocks) + 6 + 3 * widest.unwrap_or(0);
        if usize::from(width) >= room {
            for (line, &w) in layout.lines.iter().zip(&widths) {
                // Not where an emoji carries on in another style.
                let whole: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                if drawn_width(&whole) != w {
                    continue;
                }
                assert!(w <= usize::from(width), "{w} columns in {width}: {line:?}");
            }
        }
        for b in &layout.blocks {
            assert!(b.rows.start <= b.rows.end && b.rows.end <= rows, "{b:?}");
        }
        assert!(layout.blocks.is_sorted_by_key(|b| b.rows.start));
        assert!(layout.joins.is_sorted_by_key(|j| j.row));
        assert!(layout.joins.iter().all(|j| j.row < rows));
        let area = Rect::new(0, 0, width, 1);
        for spot in &layout.links {
            let seen = spot.cells.iter().any(|(_, cols)| !cols.is_empty());
            assert!(seen, "{:?} has no cells", spot.link);
            for (row, cols) in &spot.cells {
                assert!(
                    cols.start <= cols.end,
                    "{:?} ends before it starts",
                    spot.link
                );
                if !in_step(&layout.lines[*row]) {
                    continue;
                }
                assert!(usize::from(cols.end) <= widths[*row], "a link off its line");
                let mut buf = Buffer::empty(area);
                buf.set_line(0, 0, &layout.lines[*row], width);
                let mut x = 0;
                while cols.end <= width && x < cols.end {
                    let cell = &buf[(x, 0)];
                    let lit = cell.modifier.contains(Modifier::UNDERLINED);
                    assert!(lit || x < cols.start, "column {x} is not {:?}", spot.link);
                    x += cell.symbol().cell_width().max(1);
                }
            }
        }
        let tasks = layout.tasks.iter().map(|t| &t.cell);
        let folds = layout.folds.iter().map(|f| &f.cell);
        for (row, cols) in tasks.chain(folds) {
            assert!(*row < rows && cols.start < cols.end, "a stop off the page");
        }
    }

    #[test]
    fn fuzz_layout() {
        let text = Images::text();
        let mut drawn = no_images();
        for (name, w, h) in [
            ("a.png", 80, 40),
            ("wide.png", 9000, 20),
            ("tall.png", 3, 9000),
        ] {
            drawn.request(file_key(name), job(png(w, h)));
        }
        settle(&mut drawn);
        fuzz::run(40, fuzz::markdown, |rng, source| {
            let doc = parse(source);
            let images = if rng.one_in(2) { &text } else { &drawn };
            let panel = rng.one_in(2).then_some(Color::Black);
            let any = 1 + rng.below(200) as u16;
            for width in [1, 2, 7, 30, any] {
                let out = layout(&doc, width, images, panel, None);
                check(&doc, &out, width);
                if width == any {
                    let again = layout(&parse(source), width, images, panel, None);
                    assert_eq!(out.lines, again.lines, "not the same again");
                    assert_eq!(out.links, again.links, "not the same links again");
                }
            }
        });
    }

    #[test]
    fn fuzz_sized_headings() {
        let heading = |rng: &mut fuzz::Rng| {
            let text = fuzz::markdown(rng).replace(['\n', '\r'], " ");
            text.chars().take(200).collect::<String>()
        };
        fuzz::run(200, heading, |rng, text| {
            let doc = parse(&format!("# {text}\n"));
            let first = doc.blocks.first().map(|b| &b.kind);
            let Some(BlockKind::Heading { level, content }) = first else {
                return;
            };
            let scale = 2 + rng.below(2) as u8;
            let width = 1 + rng.below(100);
            let bar = [Span::raw("> ")];
            let mut out = Layout::default();
            sized_heading(content, *level, scale, width, &bar, &bar, &mut out);
            for line in &out.sized {
                let mut end = 0;
                for cell in &line.cells {
                    assert!(cell.col >= end, "{:?} is drawn over", cell.text);
                    end = cell.col + u16::from(scale) * u16::from(cell.width);
                }
            }
            for (row, cols) in out.links.iter().flat_map(|l| &l.cells) {
                assert!(cols.is_empty() || *row < out.lines.len());
            }
            let area = Rect::new(0, 0, width as u16, 5);
            for scroll in 0..out.lines.len().min(4) {
                heading::draw_sized(&mut Buffer::empty(area), area, scroll, &out.sized);
            }
        });
    }
}
