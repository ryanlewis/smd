//! Tables, drawn as text. A table wider than the view wraps its cells, and
//! one with too many columns to wrap well is drawn as cards: a block of
//! `Header: value` lines per row.

use pulldown_cmark::Alignment;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthChar;

use crate::doc::{Inline, InlineStyle, Link};
use crate::render::{LinkSpot, breaks_at, clusters, drawn_width, scripted};

/// The longest word a column is widened to hold whole. A longer one, such as
/// a URL, breaks.
const WORD_CAP: usize = 30;

/// The narrowest a column is made when the longest words do not all fit,
/// unless its text is shorter.
const FLOOR: usize = 12;

/// The most words wrapped cells may break mid-word before cards are used.
const MAX_HARD: usize = 2;

/// The style of a header.
const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);

/// The style of box rules and card rules.
const BORDER: Style = Style::new().fg(Color::DarkGray);

/// Characters a word too long for its column may break after. A break
/// there does not count against `MAX_HARD`.
const BREAK_AFTER: &str = "/-_.,:=";

/// The text of one cell, in runs of one style each. A line break is a run of
/// its own, `BREAK`.
type Cell = Vec<(String, InlineStyle)>;

/// The text of a run that breaks the line. No other run has one in it.
const BREAK: &str = "\n";

/// Characters, each with the index of the run it came from.
type Chars = Vec<(char, usize)>;

/// A span, and the link its text is part of, by its index in the table's
/// links.
type Piece = (Span<'static>, Option<usize>);

/// Lines of styled text.
type Lines = Vec<Vec<Piece>>;

#[derive(Debug, PartialEq)]
pub struct Table {
    aligns: Vec<Alignment>,
    /// The header row first. Every row has one cell per column.
    rows: Vec<Vec<Cell>>,
    /// The links in the cells, in order. Runs next to each other in a cell
    /// with the same link are one link. A link with nothing to see is left
    /// out, so the links are the same however the table is drawn.
    links: Vec<Link>,
    run_links: RunLinks,
}

/// For each row, cell and run, its link in the table's links.
type RunLinks = Vec<Vec<Vec<Option<usize>>>>;

/// A table drawn as lines of text.
pub struct Drawn {
    pub lines: Vec<Vec<Span<'static>>>,
    /// Each link, and the line and columns of each piece of its text.
    pub links: Vec<LinkSpot>,
}

impl Table {
    pub fn new(aligns: &[Alignment], rows: &[Vec<Vec<Inline>>]) -> Table {
        let mut aligns = aligns.to_vec();
        let mut rows: Vec<Vec<Cell>> = rows
            .iter()
            .map(|row| row.iter().map(|content| cell(content)).collect())
            .collect();
        // An alignment and a cell in every row for each column.
        let columns = aligns
            .len()
            .max(rows.iter().map(Vec::len).max().unwrap_or(0))
            .max(1);
        aligns.resize(columns, Alignment::None);
        for row in &mut rows {
            row.resize_with(columns, Vec::new);
        }
        let (links, run_links) = cell_links(&rows);
        Table {
            aligns,
            rows,
            links,
            run_links,
        }
    }

    /// The table drawn in `avail` columns: as it is when it fits, with its
    /// cells wrapped when that breaks few words and takes no more lines than
    /// cards, and as cards otherwise. `styled` turns a cell's inline style into a
    /// terminal style on top of a base style.
    pub fn lines(
        &self,
        avail: usize,
        styled: impl Fn(Style, &InlineStyle) -> Style + Copy,
    ) -> Drawn {
        self.drawn(self.layout(avail, styled))
    }

    /// The lines `lines` draws, as pieces.
    fn layout(&self, avail: usize, styled: impl Fn(Style, &InlineStyle) -> Style + Copy) -> Lines {
        let avail = avail.max(1);
        let natural = self.natural();
        if frame(&natural) <= avail {
            return self.grid(&natural, styled).lines;
        }
        let cards = self.cards(avail, styled);
        if let Some(widths) = self.fit(avail) {
            let grid = self.grid(&widths, styled);
            // Compared without their rules, which would favour cards on a
            // short table: a grid has 3 or 4 and cards one per row.
            let body = self.rows.len() - 1;
            let card_rules = body.max(1) + 1;
            let grid_text = grid.lines.len() - grid.rules;
            if grid.hard <= MAX_HARD && grid_text <= cards.len().saturating_sub(card_rules) {
                return grid.lines;
            }
        }
        cards
    }

    /// The width of each column with nothing wrapped.
    fn natural(&self) -> Vec<usize> {
        self.per_column(longest_line)
    }

    /// The widest word in each column, at most `WORD_CAP`.
    fn words(&self) -> Vec<usize> {
        self.per_column(|cell| {
            let text: String = cell.iter().map(|(t, _)| t.as_str()).collect();
            let widest = text.split(breaks_at).map(drawn_width).max();
            widest.unwrap_or(0).min(WORD_CAP)
        })
    }

    /// The most `measure` gives for any cell in each column, at least 1.
    fn per_column(&self, measure: impl Fn(&Cell) -> usize) -> Vec<usize> {
        (0..self.aligns.len())
            .map(|c| {
                let widest = self.rows.iter().map(|row| measure(&row[c])).max();
                widest.unwrap_or(0).max(1)
            })
            .collect()
    }

    /// Column widths that fit the table in `avail` columns, or `None` when
    /// even narrow columns do not. Each column first gets room for its
    /// longest word, so words stay whole; when those do not all fit, it gets
    /// `FLOOR` or its natural width, whichever is less. The rest of the space
    /// goes to each column in proportion to how much more it wants.
    fn fit(&self, avail: usize) -> Option<Vec<usize>> {
        let natural = self.natural();
        let budget = avail.checked_sub(frame(&vec![0; natural.len()]))?;
        if natural.iter().sum::<usize>() <= budget {
            return Some(natural);
        }
        let words = self.words();
        let min = if words.iter().sum::<usize>() <= budget {
            words
        } else {
            natural.iter().map(|&w| w.min(FLOOR)).collect()
        };
        let spare = budget.checked_sub(min.iter().sum())?;
        let want: Vec<usize> = natural.iter().zip(&min).map(|(n, m)| n - m).collect();
        let total = want.iter().sum::<usize>().max(1);
        let mut widths: Vec<usize> = min
            .iter()
            .zip(&want)
            .map(|(m, w)| m + w * spare / total)
            .collect();
        // Rounding down leaves a few columns over: give them out one at a
        // time to whichever column is furthest short of its natural width.
        for _ in 0..budget - widths.iter().sum::<usize>() {
            let short = (0..widths.len()).max_by_key(|&c| natural[c] - widths[c]);
            match short {
                Some(c) if widths[c] < natural[c] => widths[c] += 1,
                _ => break,
            }
        }
        Some(widths)
    }

    /// The table inside box rules, each cell wrapped to its column's width,
    /// and how many words were broken mid-word.
    fn grid(&self, widths: &[usize], styled: impl Fn(Style, &InlineStyle) -> Style) -> Grid {
        let rule = |left: &str, fill: &str, mid: &str, right: &str| {
            let parts: Vec<String> = widths.iter().map(|w| fill.repeat(w + 2)).collect();
            vec![(
                Span::styled(format!("{left}{}{right}", parts.join(mid)), BORDER),
                None,
            )]
        };
        let rows: Vec<Vec<Wrapped>> = self
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .zip(widths)
                    .map(|(cell, &w)| wrap(cell, w))
                    .collect()
            })
            .collect();
        let height = |cells: &[Wrapped]| cells.iter().map(|w| w.lines.len()).max().unwrap_or(1);
        // Rows that take several lines run together, so a dashed rule marks
        // where each ends. A table whose rows are one line each stays compact.
        let separate = rows[1..].iter().any(|cells| height(cells) > 1);
        let mut hard = 0;
        let mut lines = vec![rule("┌", "─", "┬", "┐")];
        let mut rules = 2;
        for (r, cells) in rows.iter().enumerate() {
            let base = if r == 0 { BOLD } else { Style::default() };
            hard += cells.iter().map(|w| w.hard).sum::<usize>();
            let pieces: Vec<Lines> = cells
                .iter()
                .enumerate()
                .map(|(c, cell)| pieces(cell, &self.run_links[r][c], base, &styled))
                .collect();
            for k in 0..height(cells) {
                lines.push(self.grid_line(widths, cells, &pieces, k));
            }
            // The header's rule under it, and dashed rules between other
            // rows when they are set apart.
            let fill = if r + 1 == rows.len() {
                None
            } else if r == 0 {
                Some("─")
            } else {
                separate.then_some("╌")
            };
            if let Some(fill) = fill {
                lines.push(rule("├", fill, "┼", "┤"));
                rules += 1;
            }
        }
        lines.push(rule("└", "─", "┴", "┘"));
        Grid { lines, hard, rules }
    }

    /// Line `k` of a grid row: each cell's piece of it, padded to its
    /// column's width and alignment, between box rules.
    fn grid_line(
        &self,
        widths: &[usize],
        cells: &[Wrapped],
        pieces: &[Lines],
        k: usize,
    ) -> Vec<Piece> {
        let mut line = Vec::new();
        for (c, cell) in cells.iter().enumerate() {
            let edge = if c == 0 { "│ " } else { " │ " };
            line.push((Span::styled(edge, BORDER), None));
            let part = cell.lines.get(k).map_or(&[][..], Vec::as_slice);
            let extra = widths[c].saturating_sub(text_width(part));
            let (before, after) = padding(self.aligns[c], extra);
            line.push((Span::raw(" ".repeat(before)), None));
            line.extend(pieces[c].get(k).cloned().unwrap_or_default());
            line.push((Span::raw(" ".repeat(after)), None));
        }
        line.push((Span::styled(" │", BORDER), None));
        line
    }

    /// Each body row as a card between rules: a `Header: value` line for
    /// each cell that has text, the value wrapped under itself. A table with
    /// no body shows its header as one card.
    fn cards(&self, width: usize, styled: impl Fn(Style, &InlineStyle) -> Style + Copy) -> Lines {
        let rule = vec![(Span::styled("─".repeat(width), BORDER), None)];
        let heads = &self.rows[0];
        if self.rows.len() == 1 {
            let mut lines = vec![rule.clone()];
            for (head, ids) in heads.iter().zip(&self.run_links[0]) {
                if !head.is_empty() {
                    lines.extend(pieces(&wrap(head, width), ids, BOLD, styled));
                }
            }
            lines.push(rule);
            return lines;
        }
        // Values line up after the headers, unless a header is so long that
        // lining up would leave the values too little room.
        let label = heads
            .iter()
            .map(longest_line)
            .max()
            .unwrap_or(0)
            .min(width / 3);
        let mut lines = Vec::new();
        for (r, row) in self.rows.iter().enumerate().skip(1) {
            lines.push(rule.clone());
            for (c, cell) in row.iter().enumerate() {
                if !cell.is_empty() {
                    lines.extend(self.card_field(r, c, width, label, styled));
                }
            }
        }
        lines.push(rule);
        lines
    }

    /// The `Header: value` lines of row `r`'s cell in column `c`, its value
    /// wrapped under itself after `label` columns of header.
    fn card_field(
        &self,
        r: usize,
        c: usize,
        width: usize,
        label: usize,
        styled: impl Fn(Style, &InlineStyle) -> Style,
    ) -> Lines {
        let head = &self.rows[0][c];
        let head_ids = &self.run_links[0][c];
        let indent = label + 2;
        let value = wrap(&self.rows[r][c], width.saturating_sub(indent));
        let mut values =
            pieces(&value, &self.run_links[r][c], Style::default(), &styled).into_iter();
        let mut lines = Vec::new();
        let head_width = longest_line(head) + 1;
        let broken = head.iter().any(|(text, _)| text == BREAK);
        if head_width <= label + 1 && !broken {
            let whole = Wrapped::whole(head);
            let mut line = pieces(&whole, head_ids, BOLD, &styled).remove(0);
            let pad = " ".repeat(indent - head_width);
            line.push((Span::styled(format!(":{pad}"), BOLD), None));
            line.extend(values.next().unwrap_or_default());
            lines.push(line);
        } else {
            // The header on lines of its own, the value under it.
            let head = wrap(head, width.saturating_sub(1));
            let mut heading = pieces(&head, head_ids, BOLD, &styled);
            if let Some(last) = heading.last_mut() {
                last.push((Span::styled(":", BOLD), None));
            }
            lines.extend(heading);
        }
        for value in values {
            let mut line = vec![(Span::raw(" ".repeat(indent)), None)];
            line.extend(value);
            lines.push(line);
        }
        lines
    }
}

impl Table {
    /// The spans of `lines`, and the columns each link's pieces take.
    fn drawn(&self, lines: Lines) -> Drawn {
        let mut links: Vec<LinkSpot> = self
            .links
            .iter()
            .map(|link| LinkSpot {
                link: link.clone(),
                cells: Vec::new(),
            })
            .collect();
        let lines = lines
            .into_iter()
            .enumerate()
            .map(|(row, line)| {
                let mut col = 0;
                let mut spans = Vec::with_capacity(line.len());
                for (span, link) in line {
                    let start = col;
                    col += drawn_width(&span.content) as u16;
                    if let Some(i) = link {
                        let cells = &mut links[i].cells;
                        match cells.last_mut() {
                            Some((r, cols)) if *r == row && cols.end == start => cols.end = col,
                            _ => cells.push((row, start..col)),
                        }
                    }
                    spans.push(span);
                }
                spans
            })
            .collect();
        Drawn { lines, links }
    }
}

/// A wrapped cell's lines as pieces on top of `base`, given each of the
/// cell's runs' links.
fn pieces(
    cell: &Wrapped,
    run_links: &[Option<usize>],
    base: Style,
    styled: impl Fn(Style, &InlineStyle) -> Style,
) -> Lines {
    let line = |(runs, sources): (&Cell, &Vec<usize>)| {
        runs.iter()
            .zip(sources)
            .map(|((text, style), &i)| {
                let span = Span::styled(text.clone(), styled(base, style));
                (span, run_links.get(i).copied().flatten())
            })
            .collect()
    };
    cell.lines.iter().zip(&cell.sources).map(line).collect()
}

/// Columns taken by box rules and padding around columns of these widths.
fn frame(widths: &[usize]) -> usize {
    widths.iter().sum::<usize>() + 3 * widths.len() + 1
}

/// A table drawn inside box rules.
struct Grid {
    lines: Lines,
    /// Words broken mid-word.
    hard: usize,
    /// How many of the lines are rules.
    rules: usize,
}

/// A cell broken into lines.
struct Wrapped {
    lines: Vec<Cell>,
    /// For each run in `lines`, the run in the cell it came from.
    sources: Vec<Vec<usize>>,
    /// Words broken mid-word: not at a space or after `BREAK_AFTER`.
    hard: usize,
}

/// Break a cell into lines no wider than `width`, at spaces where it can.
/// A word wider than that breaks after punctuation from `BREAK_AFTER` when
/// that keeps at least half the line, and at the width otherwise. Spaces
/// at a break are dropped; spaces between words on a line are kept.
fn wrap(cell: &Cell, width: usize) -> Wrapped {
    let mut hard = 0;
    let mut lines = Vec::new();
    for words in cell_words(cell) {
        let (filled, broken) = fill(words, width.max(1));
        lines.extend(filled);
        hard += broken;
    }
    let mut sources = Vec::with_capacity(lines.len());
    let lines = lines
        .into_iter()
        .map(|line| {
            let (runs, from) = line_runs(cell, line);
            sources.push(from);
            runs
        })
        .collect();
    Wrapped {
        lines,
        sources,
        hard,
    }
}

/// The words of each line of `cell`, each with the spaces before it, as
/// characters with the index of the run each came from.
fn cell_words(cell: &Cell) -> Vec<Vec<(Chars, Chars)>> {
    let mut lines = Vec::new();
    let mut words: Vec<(Chars, Chars)> = Vec::new();
    let mut gap = Vec::new();
    let mut word = Vec::new();
    for (i, (text, _)) in cell.iter().enumerate() {
        if text == BREAK {
            if !word.is_empty() {
                words.push((std::mem::take(&mut gap), std::mem::take(&mut word)));
            }
            lines.push(std::mem::take(&mut words));
            continue;
        }
        for c in text.chars() {
            if breaks_at(c) {
                if !word.is_empty() {
                    words.push((std::mem::take(&mut gap), std::mem::take(&mut word)));
                }
                // As in `plain_spaces`, for a cell not read by `parse`.
                gap.push((' ', i));
            } else {
                word.push((c, i));
            }
        }
    }
    if !word.is_empty() {
        words.push((gap, word));
    }
    lines.push(words);
    lines
}

/// `words` filled into lines no wider than `width`, and how many were
/// broken mid-word.
fn fill(words: Vec<(Chars, Chars)>, width: usize) -> (Vec<Chars>, usize) {
    let mut lines: Vec<Chars> = vec![Vec::new()];
    let mut used = 0;
    let mut hard = 0;
    for (gap, word) in words {
        let w = chars_width(&word);
        let space = chars_width(&gap);
        if used > 0 && used + space + w <= width {
            let line = lines.last_mut().unwrap();
            line.extend(gap.iter().chain(&word));
            used += space + w;
            continue;
        }
        if used > 0 {
            lines.push(Vec::new());
        }
        let mut rest = &word[..];
        while wider_than(rest, width) {
            let (cut, soft) = break_point(rest, width);
            hard += usize::from(!soft);
            lines.last_mut().unwrap().extend_from_slice(&rest[..cut]);
            lines.push(Vec::new());
            rest = &rest[cut..];
        }
        lines.last_mut().unwrap().extend_from_slice(rest);
        used = chars_width(rest);
    }
    (lines, hard)
}

/// A line of `cell`'s characters as runs in their styles, and the run in
/// the cell each came from.
fn line_runs(cell: &Cell, line: Chars) -> (Cell, Vec<usize>) {
    let mut runs: Cell = Vec::new();
    let mut from = Vec::new();
    for (c, i) in line {
        match runs.last_mut() {
            Some((s, _)) if from.last() == Some(&i) => s.push(c),
            _ => {
                runs.push((c.to_string(), cell[i].1.clone()));
                from.push(i);
            }
        }
    }
    (runs, from)
}

impl Wrapped {
    /// `cell` on one line as it is.
    fn whole(cell: &Cell) -> Wrapped {
        Wrapped {
            lines: vec![cell.clone()],
            sources: vec![(0..cell.len()).collect()],
            hard: 0,
        }
    }
}

/// Where to break a word too wide for `width`: how many characters stay on
/// this line, and whether the break is after punctuation.
fn break_point(word: &[(char, usize)], width: usize) -> (usize, bool) {
    // Only as much of a long word as the line takes is measured: the start
    // of it, longer each time that is not enough.
    let mut take = width + 4;
    let fit = loop {
        let end = take.min(word.len());
        let text: String = word[..end].iter().map(|(c, _)| *c).collect();
        let mut pieces = clusters(&text).map(|piece| (piece.chars().count(), drawn_width(piece)));
        // At least one character and those drawn with it, so a character
        // wider than the line still moves on.
        let (mut fit, mut used) = pieces.next().unwrap_or((0, 0));
        let mut over = false;
        for (chars, w) in pieces.by_ref() {
            used += w;
            if used > width {
                over = true;
                break;
            }
            fit += chars;
        }
        // The last piece may carry on past the start measured; those
        // before it are whole.
        if end == word.len() || (over && pieces.next().is_some()) {
            break fit;
        }
        take *= 2;
    };
    let after = word[..fit]
        .iter()
        .rposition(|(c, _)| BREAK_AFTER.contains(*c))
        .map(|p| p + 1);
    match after {
        Some(p) if p * 2 >= fit && p < word.len() => (p, true),
        _ => (fit, false),
    }
}

/// Whether `chars` measured as a whole are wider than `width`, measuring
/// only as much of a long word as it takes. A character changes the width
/// of those before it by one column at most, as U+FE0E after ⌚ does, so
/// a start more than one column wider is wider whatever follows.
fn wider_than(chars: &[(char, usize)], width: usize) -> bool {
    let mut take = width + 4;
    while take < chars.len() {
        if chars_width(&chars[..take]) > width + 1 {
            return true;
        }
        take *= 2;
    }
    chars_width(chars) > width
}

/// The columns `chars` take, measured as a whole so an emoji with U+FE0F
/// after it counts two.
fn chars_width(chars: &[(char, usize)]) -> usize {
    drawn_width(&chars.iter().map(|(c, _)| *c).collect::<String>())
}

/// A cell's inline content as runs, joined where their styles match, with
/// no spaces at the ends of its lines and no break at its end.
fn cell(content: &[Inline]) -> Cell {
    let mut cell = Cell::new();
    for inline in content {
        let Inline::Text { text, style } = inline else {
            trim_end(&mut cell);
            cell.push((BREAK.to_string(), InlineStyle::default()));
            continue;
        };
        let (text, style) = scripted(&plain_spaces(text), style);
        let line_start = cell.last().is_none_or(|(text, _)| text == BREAK);
        let text = if line_start {
            text.trim_start_matches(' ')
        } else {
            &text
        };
        match cell.last_mut() {
            _ if text.is_empty() => {}
            Some((last, s)) if !line_start && *s == style => last.push_str(text),
            _ => cell.push((text.to_string(), style)),
        }
    }
    trim_end(&mut cell);
    cell.pop_if(|(text, _)| text == BREAK);
    cell
}

/// Drop the spaces at the end of `cell`.
fn trim_end(cell: &mut Cell) {
    while let Some((text, _)) = cell.last_mut() {
        text.truncate(text.trim_end_matches(' ').len());
        if !text.is_empty() {
            return;
        }
        cell.pop();
    }
}

/// The links in `rows`, and each run's link among them. Runs next to each
/// other in a cell with the same link are one link. A link with nothing
/// drawn whether the table is a grid or cards is left out: one whose text is
/// only spaces, where a cell's lines break, or one in the header of a column
/// with nothing in it, which no card shows.
fn cell_links(rows: &[Vec<Cell>]) -> (Vec<Link>, RunLinks) {
    // Each link found, and whether any of its text shows.
    let mut found: Vec<(Link, bool)> = Vec::new();
    let mut run_links: RunLinks = Vec::new();
    let unseen = |c: usize| rows.len() > 1 && rows[1..].iter().all(|row| row[c].is_empty());
    for (r, row) in rows.iter().enumerate() {
        let mut row_links = Vec::new();
        for (c, cell) in row.iter().enumerate() {
            let hidden = r == 0 && unseen(c);
            row_links.push(run_ids(cell, hidden, &mut found));
        }
        run_links.push(row_links);
    }
    // Each link's new index, if it is kept.
    let mut index = Vec::with_capacity(found.len());
    let mut links = Vec::new();
    for (link, shows) in found {
        index.push(shows.then_some(links.len()));
        if shows {
            links.push(link);
        }
    }
    for id in run_links.iter_mut().flatten().flatten() {
        *id = id.and_then(|i| index[i]);
    }
    (links, run_links)
}

/// Each run's link in `found`, adding the links `cell` opens. A run with
/// the same link as the run before it carries that link on. A link is
/// marked as showing when a run of it that is not `hidden` draws something.
fn run_ids(cell: &Cell, hidden: bool, found: &mut Vec<(Link, bool)>) -> Vec<Option<usize>> {
    let drawn = |c: char| !breaks_at(c) && c.width().unwrap_or(0) > 0;
    let mut ids: Vec<Option<usize>> = Vec::with_capacity(cell.len());
    for (text, style) in cell {
        let open = ids.last().copied().flatten();
        let id = style.link.as_ref().map(|link| match open {
            Some(i) if found[i].0 == *link => i,
            _ => {
                found.push((link.clone(), false));
                found.len() - 1
            }
        });
        if let Some(i) = id {
            found[i].1 |= !hidden && text.chars().any(drawn);
        }
        ids.push(id);
    }
    ids
}

/// The width of the longest line of `cell`.
fn longest_line(cell: &Cell) -> usize {
    let lines = cell.split(|(text, _)| text == BREAK);
    lines.map(text_width).max().unwrap_or(0)
}

fn text_width(cell: &[(String, InlineStyle)]) -> usize {
    cell.iter().map(|(text, _)| drawn_width(text)).sum()
}

/// `text` with each space a line may break at made an ordinary space, so a
/// tab is not drawn as nothing and a wide space not wider. Runs of spaces
/// are kept.
fn plain_spaces(text: &str) -> String {
    text.chars()
        .map(|c| if breaks_at(c) { ' ' } else { c })
        .collect()
}

/// Space before and after a cell's text to fill `extra` columns.
fn padding(align: Alignment, extra: usize) -> (usize, usize) {
    match align {
        Alignment::Right => (extra, 0),
        Alignment::Center => (extra / 2, extra - extra / 2),
        Alignment::Left | Alignment::None => (0, extra),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{self, BlockKind};
    use crate::fuzz;

    impl Table {
        /// The table that `source` is.
        fn parse(source: &str) -> Table {
            match &doc::parse(source).blocks[0].kind {
                BlockKind::Table { aligns, rows } => Table::new(aligns, rows),
                other => panic!("not a table: {other:?}"),
            }
        }
    }

    fn plain(table: &Table, avail: usize) -> Vec<String> {
        let lines = table.lines(avail, |base, _| base).lines;
        let text = |line: &Vec<Span>| line.iter().map(|s| s.content.as_ref()).collect();
        lines.iter().map(text).collect()
    }

    fn cell(text: &str) -> Cell {
        vec![(text.to_string(), InlineStyle::default())]
    }

    fn wrapped(text: &str, width: usize) -> (Vec<String>, usize) {
        let w = wrap(&cell(text), width);
        let text = |line: &Cell| line.iter().map(|(t, _)| t.as_str()).collect();
        (w.lines.iter().map(text).collect(), w.hard)
    }

    #[test]
    fn cells_keep_their_inline_styles() {
        let table = Table::parse("| a | `b c` |\n|---|:-:|\n| **x** y | [l](u) |");
        assert_eq!(table.aligns, vec![Alignment::None, Alignment::Center]);
        let code = InlineStyle {
            code: true,
            ..InlineStyle::default()
        };
        let strong = InlineStyle {
            strong: true,
            ..InlineStyle::default()
        };
        let link = InlineStyle {
            link: Some("u".into()),
            ..InlineStyle::default()
        };
        let plain = InlineStyle::default();
        assert_eq!(
            table.rows,
            vec![
                vec![
                    vec![("a".into(), plain.clone())],
                    vec![("b c".into(), code)]
                ],
                vec![
                    vec![("x".into(), strong), (" y".into(), plain)],
                    vec![("l".into(), link)],
                ],
            ]
        );
    }

    #[test]
    fn cells_get_smart_punctuation_but_code_does_not() {
        let table = Table::parse("| \"a\" -- b | `\"c\"` |\n|---|---|");
        assert_eq!(
            plain(&table, 80),
            vec![
                "┌─────────┬─────┐",
                "│ “a” – b │ \"c\" │",
                "└─────────┴─────┘"
            ]
        );
    }

    #[test]
    fn dashes_before_a_word_stay_as_typed_in_cells() {
        let table = Table::parse("| --force -- x |\n|---|");
        assert_eq!(table.rows[0][0][0].0, "--force \u{2013} x");
    }

    #[test]
    fn emoji_with_a_variation_selector_count_two_columns_in_cells() {
        let hearts = "\u{2764}\u{fe0f}".repeat(4);
        assert_eq!(
            wrapped(&format!("{hearts} xx"), 8),
            (vec![hearts.clone(), "xx".into()], 0)
        );
        let two = "\u{2764}\u{fe0f}".repeat(2);
        assert_eq!(wrapped(&hearts, 4), (vec![two.clone(), two], 1));
    }

    #[test]
    fn cells_show_emoji_for_shortcodes_outside_code() {
        let table = Table::parse("| :white_check_mark: | `:x:` |\n|---|---|");
        assert_eq!(
            plain(&table, 80),
            vec!["┌────┬─────┐", "│ ✅ │ :x: │", "└────┴─────┘"]
        );
    }

    #[test]
    fn short_rows_are_filled_and_escaped_pipes_kept() {
        let table = Table::parse("| a | b |\n|---|---|\n| 1 |\n| x \\| y | 2 |");
        assert_eq!(
            plain(&table, 80),
            vec![
                "┌───────┬───┐",
                "│ a     │ b │",
                "├───────┼───┤",
                "│ 1     │   │",
                "│ x | y │ 2 │",
                "└───────┴───┘",
            ]
        );
    }

    #[test]
    fn columns_follow_their_alignment() {
        let table =
            Table::parse("| left | mid | right |\n|:--|:-:|--:|\n| a | b | c |\n| é | 日本 | dd |");
        assert_eq!(
            plain(&table, 80),
            vec![
                "┌──────┬──────┬───────┐",
                "│ left │ mid  │ right │",
                "├──────┼──────┼───────┤",
                "│ a    │  b   │     c │",
                "│ é    │ 日本 │    dd │",
                "└──────┴──────┴───────┘",
            ]
        );
    }

    #[test]
    fn nested_spans_keep_the_outer_style() {
        let table = Table::parse("| *a _b_ c* |\n|---|");
        let emphasis = InlineStyle {
            emphasis: true,
            ..InlineStyle::default()
        };
        assert_eq!(table.rows[0][0], vec![("a b c".to_string(), emphasis)]);
    }

    #[test]
    fn a_wiki_link_in_a_cell_drops_the_escape_before_its_alias() {
        let table = Table::parse("| [[Note\\|alias]] |\n|-|");
        let note = InlineStyle {
            link: Some(Link {
                dest: "Note".into(),
                wiki: true,
            }),
            ..InlineStyle::default()
        };
        assert_eq!(table.rows, vec![vec![vec![("alias".into(), note)]]]);
    }

    #[test]
    fn cells_keep_their_dollar_signs() {
        let table = Table::parse("| $5-$10 | $100/$200 | $HOME/$USER | $$y$$ | $5 |\n|-|-|-|-|-|");
        assert_eq!(
            plain(&table, 80)[1],
            "│ $5-$10 │ $100/$200 │ $HOME/$USER │ $$y$$ │ $5 │"
        );
    }

    #[test]
    fn cells_keep_strikethrough_math_and_wiki_links() {
        let table = Table::parse("| ~~a ~b~ c~~ d | $x$ and [[n]] |\n|---|---|");
        let plain = InlineStyle::default();
        let struck = InlineStyle {
            strikethrough: true,
            ..InlineStyle::default()
        };
        let math = InlineStyle {
            math: true,
            ..InlineStyle::default()
        };
        let wiki = InlineStyle {
            link: Some(Link {
                dest: "n".into(),
                wiki: true,
            }),
            ..InlineStyle::default()
        };
        assert_eq!(
            table.rows,
            vec![vec![
                vec![("a b c".into(), struck), (" d".into(), plain.clone())],
                vec![
                    ("$x$".into(), math),
                    (" and ".into(), plain),
                    ("n".into(), wiki),
                ],
            ]]
        );
    }

    #[test]
    fn the_header_is_bold() {
        let table = Table::parse("| h |\n|---|\n| b |");
        let lines = table.lines(80, |base, _| base).lines;
        assert!(lines[1][2].style.add_modifier.contains(Modifier::BOLD));
        assert!(!lines[3][2].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_wide_table_wraps_its_cells() {
        let table = Table::parse("| name | note |\n|---|---|\n| a | one two three four |");
        assert_eq!(
            plain(&table, 22),
            vec![
                "┌──────┬─────────────┐",
                "│ name │ note        │",
                "├──────┼─────────────┤",
                "│ a    │ one two     │",
                "│      │ three four  │",
                "└──────┴─────────────┘",
            ]
        );
    }

    #[test]
    fn a_dashed_rule_separates_rows_only_when_one_wraps() {
        let md =
            "| name | note |\n|---|---|\n| a | one two three four |\n| b | five |\n| c | six |";
        assert_eq!(
            plain(&Table::parse(md), 22),
            vec![
                "┌──────┬─────────────┐",
                "│ name │ note        │",
                "├──────┼─────────────┤",
                "│ a    │ one two     │",
                "│      │ three four  │",
                "├╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌┤",
                "│ b    │ five        │",
                "├╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌┤",
                "│ c    │ six         │",
                "└──────┴─────────────┘",
            ]
        );
        // Wide enough for one line a row: no rules between rows.
        let lines = plain(&Table::parse(md), 40);
        assert_eq!(lines.len(), 7);
        assert!(lines.iter().all(|l| !l.contains('╌')), "{lines:?}");
    }

    #[test]
    fn cells_wrap_at_spaces_and_keep_spaces_inside_a_line() {
        assert_eq!(
            wrapped("one two three", 7),
            (vec!["one two".into(), "three".into()], 0)
        );
        assert_eq!(wrapped("a  b c", 4), (vec!["a  b".into(), "c".into()], 0));
        assert_eq!(wrapped("", 4), (vec!["".into()], 0));
    }

    #[test]
    fn cells_wrap_at_any_space_but_a_no_break_one() {
        assert_eq!(wrapped("a\u{3000}b", 1), (vec!["a".into(), "b".into()], 0));
        assert_eq!(wrapped("a\tb", 1), (vec!["a".into(), "b".into()], 0));
        // Any breakable space is drawn as one ordinary space.
        assert_eq!(wrapped("a\u{3000}b", 3), (vec!["a b".into()], 0));
        assert_eq!(wrapped("a\tb", 3), (vec!["a b".into()], 0));
        assert_eq!(
            wrapped("10\u{a0}km x", 5),
            (vec!["10\u{a0}km".into(), "x".into()], 0)
        );
        let table = Table::parse("| aaaa\u{3000}bbbb | 10\u{a0}km |\n|-|-|");
        assert_eq!(table.words(), vec![4, 5]);
        let table = Table::parse("| a\tb | 10\u{a0}km |\n|-|-|");
        assert_eq!(
            plain(&table, 80),
            vec!["┌─────┬───────┐", "│ a b │ 10\u{a0}km │", "└─────┴───────┘",]
        );
    }

    #[test]
    fn a_card_header_with_a_tab_or_wide_space_lines_up() {
        for header in ["h\tx", "h\u{3000}x"] {
            let table = Table::parse(&format!("| {header} | bb | cc |\n|-|-|-|\n| 1 | 2 | 3 |"));
            let lines = plain(&table, 12);
            assert_eq!(lines[1..4], ["h x: 1", "bb:  2", "cc:  3"], "{header:?}");
        }
    }

    #[test]
    fn a_long_word_breaks_after_punctuation_or_else_mid_word() {
        assert_eq!(
            wrapped("~/.gradle/caches/modules", 12),
            (
                vec!["~/.gradle/".into(), "caches/".into(), "modules".into()],
                0
            )
        );
        assert_eq!(
            wrapped("abcdefghij", 4),
            (vec!["abcd".into(), "efgh".into(), "ij".into()], 2)
        );
        // A break so early it wastes most of the line is not worth it.
        assert_eq!(
            wrapped("a/bcdefghij", 8),
            (vec!["a/bcdefg".into(), "hij".into()], 1)
        );
    }

    #[test]
    fn a_wrapped_line_keeps_its_runs_and_styles() {
        let code = InlineStyle {
            code: true,
            ..InlineStyle::default()
        };
        let cell = vec![
            ("see ".to_string(), InlineStyle::default()),
            ("a b".to_string(), code.clone()),
        ];
        let w = wrap(&cell, 5);
        assert_eq!(
            w.lines,
            vec![
                vec![
                    ("see ".to_string(), InlineStyle::default()),
                    ("a".to_string(), code.clone())
                ],
                vec![("b".to_string(), code)],
            ]
        );
    }

    #[test]
    fn every_column_gets_room_for_its_longest_word_first() {
        // Sharing by length alone would squeeze the MAC address column.
        let table = Table::parse(
            "| mac | vendor |\n|---|---|\n| 62:c3:61:e4:9c:de | a vendor with a long name here |",
        );
        let widths = table.fit(40).unwrap();
        assert_eq!(widths[0], 17);
        assert_eq!(frame(&widths), 40);
        // Natural widths when they fit.
        assert_eq!(table.fit(200).unwrap(), table.natural());
        // Not even the floors fit.
        assert_eq!(
            Table::parse("| aaaaaaaaaaaaaaaa | bbbbbbbbbbbbbbbbb |\n|---|---|").fit(20),
            None
        );
    }

    #[test]
    fn a_br_breaks_the_line_in_a_cell() {
        let table = Table::parse(
            "| a | b |\n|--:|---|\n| one <br> two three<br/>four | x |\n| y<br> | <br> |",
        );
        // As wide as the longest line, with no spaces at a break, and a
        // break at the end adds no line.
        assert_eq!(
            plain(&table, 40),
            vec![
                "┌───────────┬───┐",
                "│         a │ b │",
                "├───────────┼───┤",
                "│       one │ x │",
                "│ two three │   │",
                "│      four │   │",
                "├╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌┤",
                "│         y │   │",
                "└───────────┴───┘",
            ]
        );
        assert_eq!(
            plain(&Table::parse("| a<br><br>b c |\n|---|"), 5),
            ["─────", "a", "", "b c", "─────"]
        );
    }

    #[test]
    fn a_br_breaks_the_line_in_a_card() {
        let table = Table::parse(
            "| tool | isolation<br>kind | c |\n|---|---|---|\n\
             | srt | on macOS<br>and Linux<br><br>only | |\n| lima<br>vm | full | d |",
        );
        assert_eq!(
            plain(&table, 23),
            vec![
                "───────────────────────",
                "tool:    srt",
                "isolation",
                "kind:",
                "         on macOS",
                "         and Linux",
                "         ",
                "         only",
                "───────────────────────",
                "tool:    lima",
                "         vm",
                "isolation",
                "kind:",
                "         full",
                "c:       d",
                "───────────────────────",
            ]
        );
    }

    #[test]
    fn too_many_columns_become_cards() {
        let table = Table::parse(
            "| tool | isolation mechanism | credentials |\n|---|---|---|\n\
             | srt | seatbelt on macOS | runs as you |\n| lima | full VM | |",
        );
        assert_eq!(
            plain(&table, 30),
            vec![
                "──────────────────────────────",
                "tool:       srt",
                "isolation mechanism:",
                "            seatbelt on macOS",
                "credentials:",
                "            runs as you",
                "──────────────────────────────",
                "tool:       lima",
                "isolation mechanism:",
                "            full VM",
                "──────────────────────────────",
            ]
        );
    }

    #[test]
    fn images_and_note_embeds_in_a_cell_read_as_in_a_paragraph() {
        let table = Table::parse(
            "| ![a *b*](a.png) | ![[d.png]] | ![[Note]] | [![a](a.png)](u) |\n|-|-|-|-|",
        );
        let plain = InlineStyle::default();
        let emphasis = InlineStyle {
            emphasis: true,
            ..InlineStyle::default()
        };
        let note = InlineStyle {
            link: Some(Link {
                dest: "Note".into(),
                wiki: true,
            }),
            ..InlineStyle::default()
        };
        let outer = InlineStyle {
            link: Some("u".into()),
            ..InlineStyle::default()
        };
        assert_eq!(
            table.rows,
            vec![vec![
                vec![
                    ("[image: a ".into(), plain.clone()),
                    ("b".into(), emphasis),
                    ("]".into(), plain.clone()),
                ],
                vec![("[image: d.png]".into(), plain)],
                vec![("Note".into(), note)],
                vec![("[image: a]".into(), outer)],
            ]]
        );
    }

    #[test]
    fn an_embed_in_a_cell_drops_the_escape_before_its_alias() {
        let table = Table::parse("| ![[pic.png\\|200]] | ![[Note\\|alias]] |\n|-|-|");
        let note = InlineStyle {
            link: Some(Link {
                dest: "Note".into(),
                wiki: true,
            }),
            ..InlineStyle::default()
        };
        assert_eq!(
            table.rows,
            vec![vec![
                vec![("[image: 200]".into(), InlineStyle::default())],
                vec![("alias".into(), note)],
            ]]
        );
    }

    #[test]
    fn an_image_embed_with_a_fragment_in_a_cell_is_still_an_image() {
        let table = Table::parse("| ![[pic.png#frag]] |\n|-|");
        let image = vec![("[image: pic.png#frag]".into(), InlineStyle::default())];
        assert_eq!(table.rows, vec![vec![image]]);
    }

    #[test]
    fn an_embed_in_a_cell_drops_spaces_around_its_name() {
        let table = Table::parse("| ![[pic.png \\|300]] |\n|-|");
        let image = vec![("[image: 300]".into(), InlineStyle::default())];
        assert_eq!(table.rows, vec![vec![image]]);
    }

    #[test]
    fn a_table_with_only_a_header_shows_it_as_one_card() {
        let table = Table::parse("| aaaaaaaa | bbbbbbbb | cccccccc |\n|---|---|---|");
        assert_eq!(
            plain(&table, 10),
            vec![
                "──────────",
                "aaaaaaaa",
                "bbbbbbbb",
                "cccccccc",
                "──────────"
            ]
        );
    }

    #[test]
    fn no_line_is_wider_than_the_view() {
        let md = "| a | b | c | d |\n|---|---|---|---|\n\
                  | https://example.org/a/very/long/path | x y z | `code span` | 1 |";
        let table = Table::parse(md);
        for avail in [8, 20, 30, 45, 60, 100] {
            for line in plain(&table, avail) {
                assert!(drawn_width(&line) <= avail, "{avail}: {line:?}");
            }
        }
    }

    #[test]
    fn a_grid_counts_words_broken_mid_word_in_every_cell() {
        let table = Table::parse("| abcdefgh | ijklmnop |\n|---|---|\n| q | r |");
        assert_eq!(table.grid(&[4, 4], |base, _| base).hard, 2);
    }

    #[test]
    fn a_header_only_table_is_cards_when_its_grid_would_wrap() {
        let table = Table::parse("| aaaa bbbb |\n|-|");
        assert_eq!(
            plain(&table, 12),
            vec!["────────────", "aaaa bbbb", "────────────"]
        );
    }

    #[test]
    fn dashed_rules_do_not_count_against_a_grid() {
        let md = "| k | v |\n|---|---|\n| a | one two three four |\n\
                  | b | five six seven ten |\n| c | nine ten eleven |\n| d | x |";
        // The grid's text takes as many lines as the cards' text would.
        assert_eq!(
            plain(&Table::parse(md), 22),
            vec![
                "┌───┬────────────────┐",
                "│ k │ v              │",
                "├───┼────────────────┤",
                "│ a │ one two three  │",
                "│   │ four           │",
                "├╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤",
                "│ b │ five six seven │",
                "│   │ ten            │",
                "├╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤",
                "│ c │ nine ten       │",
                "│   │ eleven         │",
                "├╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤",
                "│ d │ x              │",
                "└───┴────────────────┘",
            ]
        );
    }

    #[test]
    fn spaces_before_a_cells_first_word_are_dropped() {
        assert_eq!(wrapped("  ab", 5), (vec!["ab".into()], 0));
    }

    #[test]
    fn spaces_at_the_ends_of_a_cells_lines_are_dropped() {
        let text = |md: &str| -> Vec<String> {
            let table = Table::parse(&format!("| a |\n|---|\n| {md} |"));
            table.rows[1][0].iter().map(|(t, _)| t.clone()).collect()
        };
        assert_eq!(
            text("one <br> **two** <br> three"),
            ["one", BREAK, "two", BREAK, "three"]
        );
        // Whatever style they are in.
        assert_eq!(text("<u> </u><kbd> a</kbd>"), ["a"]);
    }

    #[test]
    fn links_next_to_each_other_stay_apart_and_one_link_spans_its_styles() {
        let table = Table::parse("| [a](x)[b](y) | [c **d**](z) |\n|---|---|\n| 1 | 2 |");
        let dests: Vec<&str> = table.links.iter().map(|l| l.dest.as_str()).collect();
        assert_eq!(dests, ["x", "y", "z"]);
        assert_eq!(
            table.run_links[0],
            vec![vec![Some(0), Some(1)], vec![Some(2), Some(2)]]
        );
    }

    #[test]
    fn a_link_of_only_zero_width_characters_is_left_out() {
        let table = Table::parse("| [\u{200b}](x) | [a](y) |\n|---|---|\n| 1 | 2 |");
        let dests: Vec<&str> = table.links.iter().map(|l| l.dest.as_str()).collect();
        assert_eq!(dests, ["y"]);
    }

    #[test]
    fn long_words_break_the_same_whatever_their_characters() {
        let cases: &[(&str, usize, &[&str], usize)] = &[
            (
                "abcdefghijklmnopqrstuvwxyz0123456789",
                10,
                &["abcdefghij", "klmnopqrst", "uvwxyz0123", "456789"],
                3,
            ),
            (
                "日本語のテキストがとても長い単語です",
                7,
                &["日本語", "のテキ", "ストが", "とても", "長い単", "語です"],
                5,
            ),
            (
                "❤\u{fe0f}❤\u{fe0f}❤\u{fe0f}❤\u{fe0f}❤\u{fe0f}",
                3,
                &["❤\u{fe0f}"; 5],
                4,
            ),
            (
                "👨\u{200d}👩\u{200d}👧👨\u{200d}👩\u{200d}👧👨\u{200d}👩\u{200d}👧",
                3,
                &["👨\u{200d}👩\u{200d}👧"; 3],
                2,
            ),
            (
                "e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}",
                3,
                &[
                    "e\u{301}e\u{301}e\u{301}",
                    "e\u{301}e\u{301}e\u{301}",
                    "e\u{301}",
                ],
                2,
            ),
            (
                "path/to/some/very/long/file_name.txt",
                9,
                &["path/to/", "some/", "very/", "long/", "file_", "name.txt"],
                0,
            ),
            // Lam and alef, a column each.
            ("لالالالالالا", 3, &["لال", "الا", "لال", "الا"], 3),
            ("a日b本c語d", 2, &["a", "日", "b", "本", "c", "語", "d"], 6),
        ];
        for &(word, width, lines, hard) in cases {
            let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
            assert_eq!(wrapped(word, width), (lines, hard), "{word:?}");
        }
        let table = Table::parse(
            "| k | v |\n|-|-|\n| a | abcdefghijklmnopqrstuvwxyz日本語のテキスト0123456789 |\n",
        );
        assert_eq!(
            plain(&table, 20),
            [
                "────────────────────",
                "k: a",
                "v: abcdefghijklmnopq",
                "   rstuvwxyz日本語の",
                "   テキスト012345678",
                "   9",
                "────────────────────"
            ]
        );
    }

    #[test]
    fn a_long_word_is_measured_whole_where_its_end_changes_its_width() {
        // U+FE0E makes ⌚ one column, not two, so this fits in three.
        let narrowed = "ab\u{301}\u{301}\u{301}\u{301}⌚\u{fe0e}";
        assert_eq!(wrapped(narrowed, 3), (vec![narrowed.to_string()], 0));
        // Marks that draw nothing add nothing.
        for start in ["a", "abc"] {
            let marks = format!("{start}{}", "\u{301}".repeat(10));
            assert_eq!(wrapped(&marks, 3), (vec![marks.clone()], 0));
        }
        // A break measures ⌚ with the U+FE0E after it.
        let cut = "a\u{301}\u{301}\u{301}\u{301}⌚\u{fe0e}bcd";
        let lines = ["a\u{301}\u{301}\u{301}\u{301}⌚\u{fe0e}", "bc", "d"];
        let lines = lines.map(String::from).to_vec();
        assert_eq!(wrapped(cut, 2), (lines, 2));
    }

    #[test]
    fn fuzz_tables() {
        let table = |rng: &mut fuzz::Rng| {
            let mut source = fuzz::table(rng);
            if rng.one_in(3) {
                fuzz::damage(rng, &mut source);
            }
            source
        };
        fuzz::run(80, table, |rng, source| {
            let doc = doc::parse(source);
            let table = doc.blocks.iter().find_map(|b| match &b.kind {
                BlockKind::Table { aligns, rows } => Some(Table::new(aligns, rows)),
                _ => None,
            });
            let Some(table) = table else {
                return;
            };
            let widest = clusters(source).map(drawn_width).max();
            for avail in [1, 2, 9, 1 + rng.below(100)] {
                let drawn = table.lines(avail, |style, _| style);
                let widths: Vec<usize> = drawn
                    .lines
                    .iter()
                    .map(|l| {
                        let whole: String = l.iter().map(|s| s.content.as_ref()).collect();
                        let width = l.iter().map(|s| drawn_width(&s.content)).sum();
                        // Not where an emoji carries on in another style.
                        if drawn_width(&whole) == width {
                            width
                        } else {
                            0
                        }
                    })
                    .collect();
                // Cards need a few columns for a header beside its value.
                if avail >= 6 + 3 * widest.unwrap_or(0) {
                    let most = widths.iter().max().copied().unwrap_or(0);
                    assert!(most <= avail, "{most} columns wide in {avail}");
                }
                for (row, cols) in drawn.links.iter().flat_map(|l| &l.cells) {
                    assert!(cols.start <= cols.end, "a link ends before it starts");
                    assert!(
                        widths[*row] == 0 || usize::from(cols.end) <= widths[*row],
                        "a link off its line"
                    );
                }
            }
        });
    }
}
