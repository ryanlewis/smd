//! A small, tolerant scanner for the HTML people write in markdown: tags,
//! their attributes and comments. It does not build a tree.

use std::borrow::Cow;

use pulldown_cmark::{Event, Parser};

/// One piece of an HTML string.
#[derive(Debug, PartialEq)]
pub enum Piece<'a> {
    Text(&'a str),
    /// A `<!-- comment -->`, or one left open at the end, as written.
    Comment(&'a str),
    Tag(Tag<'a>),
}

impl<'a> Piece<'a> {
    /// The piece as written.
    pub fn source(&self) -> &'a str {
        match self {
            Piece::Text(s) | Piece::Comment(s) => s,
            Piece::Tag(t) => t.raw,
        }
    }
}

/// An opening or closing tag.
#[derive(Debug, PartialEq)]
pub struct Tag<'a> {
    /// The tag's name in lower case.
    pub name: String,
    pub close: bool,
    /// The tag as written.
    pub raw: &'a str,
    /// What follows the name, up to the `>`.
    attrs: &'a str,
}

impl Tag<'_> {
    /// The value of the attribute `name`, in any case, with its entities
    /// decoded. An attribute with no value has an empty one.
    pub fn attr(&self, name: &str) -> Option<Cow<'_, str>> {
        let mut rest = self.attrs;
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
            if rest.is_empty() {
                return None;
            }
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
                .unwrap_or(rest.len());
            let (key, after) = rest.split_at(end);
            let after = after.trim_start();
            let (value, after) = match after.strip_prefix('=') {
                Some(v) => value(v.trim_start()),
                None => ("", after),
            };
            if key.eq_ignore_ascii_case(name) {
                return Some(decode(value));
            }
            rest = after;
        }
    }
}

/// An attribute's value, quoted or not, and what follows it.
fn value(s: &str) -> (&str, &str) {
    if let Some(q) = s.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let inner = &s[1..];
        return match inner.find(q) {
            Some(end) => (&inner[..end], &inner[end + 1..]),
            None => (inner, ""),
        };
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    s.split_at(end)
}

/// The characters HTML reads `&#128;` to `&#159;` as: those Windows-1252 has
/// there, or the number's own where it has none.
const WINDOWS_1252: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";

/// `text` with its entities, such as `&amp;` and `&#38;`, as the characters
/// they stand for. Each ends in `;`, as in markdown, and an `&` that starts
/// none is kept.
pub fn decode(text: &str) -> Cow<'_, str> {
    let mut parts = text.split('&');
    let mut out = parts.next().unwrap_or("").to_string();
    if out.len() == text.len() {
        return Cow::Borrowed(text);
    }
    for part in parts {
        let end = part.find(|c: char| !c.is_ascii_alphanumeric() && c != '#');
        let end = end.filter(|&i| part[i..].starts_with(';'));
        let (name, rest) = part.split_at(end.map_or(0, |i| i + 1));
        // Only the parser has the list of names, so it reads each entity as
        // a paragraph of its own.
        for event in Parser::new(&format!("&{name}")) {
            if let Event::Text(t) = event {
                out.extend(t.chars().map(|c| match c {
                    '\u{80}'..='\u{9f}' => {
                        let nth = c as usize - 0x80;
                        WINDOWS_1252.chars().nth(nth).unwrap_or(c)
                    }
                    _ => c,
                }));
            }
        }
        out.push_str(rest);
    }
    Cow::Owned(out)
}

/// `html` split into text, comments and tags. A `<` that starts neither is
/// text.
pub fn pieces(html: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let mut text = 0;
    let mut at = 0;
    while let Some(i) = html[at..].find('<').map(|i| at + i) {
        let found = match html[i..].strip_prefix("<!--") {
            Some(body) => {
                let end = body.find("-->").map_or(html.len(), |e| i + 4 + e + 3);
                Some((Piece::Comment(&html[i..end]), end))
            }
            None => tag(&html[i..]).map(|t| {
                let end = i + t.raw.len();
                (Piece::Tag(t), end)
            }),
        };
        match found {
            Some((piece, end)) => {
                if text < i {
                    out.push(Piece::Text(&html[text..i]));
                }
                out.push(piece);
                text = end;
                at = end;
            }
            None => at = i + 1,
        }
    }
    if text < html.len() {
        out.push(Piece::Text(&html[text..]));
    }
    out
}

/// `pieces` with the comments taken out, except those inside `<pre>`,
/// `<script>`, `<style>` or `<textarea>`, where a comment is text. Inside
/// one, only its own end tag ends it: other tags there may be text.
pub fn without_comments(mut pieces: Vec<Piece<'_>>) -> Vec<Piece<'_>> {
    // The element the pieces are in, and how many of it are open.
    let mut inside: Option<(String, usize)> = None;
    pieces.retain(|piece| match piece {
        Piece::Tag(t) => {
            match &mut inside {
                Some((name, open)) if *name == t.name => {
                    if t.close {
                        *open -= 1;
                        if *open == 0 {
                            inside = None;
                        }
                    } else {
                        *open += 1;
                    }
                }
                Some(_) => {}
                None if !t.close
                    && matches!(t.name.as_str(), "pre" | "script" | "style" | "textarea") =>
                {
                    inside = Some((t.name.clone(), 1));
                }
                None => {}
            }
            true
        }
        Piece::Comment(_) => inside.is_some(),
        Piece::Text(_) => true,
    });
    pieces
}

/// The opening tags in `html`. What looks like one in a `<script>`, `<style>`
/// or `<textarea>` is text.
pub fn open_tags(html: &str) -> Vec<Tag<'_>> {
    let mut tags: Vec<Tag> = Vec::new();
    // Whether the last of the tags opened one of those, not yet closed.
    let mut text = false;
    for piece in pieces(html) {
        let Piece::Tag(t) = piece else { continue };
        if text {
            text = !(t.close && tags.last().is_some_and(|open| open.name == t.name));
        } else if !t.close {
            text = matches!(t.name.as_str(), "script" | "style" | "textarea");
            tags.push(t);
        }
    }
    tags
}

/// The tag at the start of `s`, if one is there.
fn tag(s: &str) -> Option<Tag<'_>> {
    let body = s.strip_prefix('<')?;
    let (close, body) = match body.strip_prefix('/') {
        Some(b) => (true, b),
        None => (false, body),
    };
    let name_len = body
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(body.len());
    if name_len == 0 || !body.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let (name, rest) = body.split_at(name_len);
    if !rest.starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/') {
        return None;
    }
    // Find the `>`, skipping any inside quoted values.
    let mut quote = None;
    for (i, c) in rest.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => {
                let len = s.len() - rest.len() + i + 1;
                return Some(Tag {
                    name: name.to_ascii_lowercase(),
                    close,
                    raw: &s[..len],
                    attrs: &rest[..i],
                });
            }
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz;

    fn tags(html: &str) -> Vec<String> {
        pieces(html)
            .iter()
            .map(|p| match p {
                Piece::Text(t) => format!("text {t:?}"),
                Piece::Comment(_) => "comment".to_string(),
                Piece::Tag(t) => format!("{}{}", if t.close { "/" } else { "" }, t.name),
            })
            .collect()
    }

    #[test]
    fn splits_text_tags_and_comments() {
        assert_eq!(
            tags("a <B>b</b><br/> <!-- c\n d --> 1 < 2 <3 e"),
            [
                "text \"a \"",
                "b",
                "text \"b\"",
                "/b",
                "br",
                "text \" \"",
                "comment",
                "text \" 1 < 2 <3 e\"",
            ]
        );
        assert_eq!(tags("x <!-- open"), ["text \"x \"", "comment"]);
        assert_eq!(tags("<a href=\"x>y\">"), ["a"]);
        assert_eq!(tags("<a <b>"), ["text \"<a \"", "b"]);
    }

    #[test]
    fn reads_attributes_quoted_or_not() {
        let html = "<img SRC=\"a b.png\" alt='it''s' width=200 hidden/>";
        let pieces = pieces(html);
        let [Piece::Tag(img)] = pieces.as_slice() else {
            panic!("{pieces:?}");
        };
        assert_eq!(img.raw, html);
        assert_eq!(img.attr("src"), Some("a b.png".into()));
        assert_eq!(img.attr("alt"), Some("it".into()));
        assert_eq!(img.attr("width"), Some("200".into()));
        assert_eq!(img.attr("hidden"), Some("".into()));
        assert_eq!(img.attr("title"), None);
    }

    #[test]
    fn an_attribute_can_follow_a_quoted_value_with_no_space() {
        let pieces = pieces("<a x=\"1\"y='2'z=3>");
        let [Piece::Tag(a)] = pieces.as_slice() else {
            panic!("{pieces:?}");
        };
        assert_eq!(a.attr("x"), Some("1".into()));
        assert_eq!(a.attr("y"), Some("2".into()));
        assert_eq!(a.attr("z"), Some("3".into()));
    }

    #[test]
    fn a_name_must_start_with_a_letter() {
        assert_eq!(tags("<3a> <-b>"), ["text \"<3a> <-b>\""]);
    }

    #[test]
    fn a_tag_in_a_script_or_style_is_not_an_open_tag() {
        for text in ["script", "style", "textarea"] {
            let html = format!("<a><{text}><b></b><u></{text}><i></i>");
            let names: Vec<_> = open_tags(&html).into_iter().map(|t| t.name).collect();
            assert_eq!(names, ["a", text, "i"]);
        }
    }

    #[test]
    fn a_comment_stays_inside_a_pre_nested_in_a_pre() {
        let kept = without_comments(pieces("<pre>a<pre>b</pre><!-- c --></pre><!-- d -->"));
        let comments: Vec<&str> = kept
            .iter()
            .filter_map(|p| match p {
                Piece::Comment(c) => Some(*c),
                _ => None,
            })
            .collect();
        assert_eq!(comments, ["<!-- c -->"]);
    }

    #[test]
    fn fuzz_html() {
        fuzz::run(2000, fuzz::html, |_, html| {
            let found = pieces(html);
            let written: String = found.iter().map(Piece::source).collect();
            assert_eq!(written, *html, "the pieces are not the whole text");
            for piece in &found {
                if let Piece::Tag(tag) = piece {
                    assert!(tag.raw.starts_with('<') && tag.raw.ends_with('>'));
                    for name in ["src", "HREF", "open", "srcset", "nope"] {
                        tag.attr(name);
                    }
                }
            }
            without_comments(found);
        });
    }
}
