//! WhatsApp message formatting: `*bold*`, `_italic_`, `~strike~`, `` `code` ``, ```` ```mono``` ````,
//! `> quote`, bullet / numbered lists and links, turned into one egui `LayoutJob`.
//!
//! Parsing is pure (`parse`) and unit tested; `layout` maps the blocks onto a `LayoutJob`
//! with hanging indents for lists and reports link and quote spans in char offsets of
//! `job.text` (the unit of `Galley::cursor_from_pos`).

use std::ops::Range;

use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{Color32, FontId, Stroke};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub mono: bool,
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Paragraph,
    Bullet,
    /// Numbered item with its label, e.g. `"2."`.
    Number(String),
    Quote,
    /// Fenced multi-line monospace block (its single run holds the raw text).
    Code,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub kind: Kind,
    pub runs: Vec<Run>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Char range in `LayoutJob::text`.
    pub chars: Range<usize>,
    pub url: String,
}

pub struct Styled {
    pub job: LayoutJob,
    pub links: Vec<Link>,
    /// Char ranges (in `job.text`) of quoted paragraphs, for painting the quote bar.
    pub quotes: Vec<Range<usize>>,
}

pub struct Style {
    pub font: FontId,
    pub bold: FontId,
    pub mono: FontId,
    pub color: Color32,
    pub link: Color32,
    pub mono_bg: Color32,
}

/// Indent of list items (text start) and of quotes, in points.
const LIST_INDENT: f32 = 22.0;
const LIST_MARKER_PAD: f32 = 6.0;
const QUOTE_INDENT: f32 = 10.0;

// ---------------------------------------------------------------------------------------------
// Parsing

fn is_marker(c: char) -> bool {
    matches!(c, '*' | '_' | '~' | '`')
}

/// A formatting marker opens when it sits at a word boundary and hugs non-space text.
fn opens(chars: &[char], i: usize) -> bool {
    let c = chars[i];
    let prev_ok = i == 0 || !chars[i - 1].is_alphanumeric();
    let next_ok = chars.get(i + 1).is_some_and(|n| !n.is_whitespace() && *n != c);
    prev_ok && next_ok
}

/// First marker after `i` that closes the span: hugs non-space text, ends at a word boundary.
fn closer(chars: &[char], i: usize) -> Option<usize> {
    let c = chars[i];
    (i + 2..chars.len()).find(|&j| {
        chars[j] == c && !chars[j - 1].is_whitespace() && chars.get(j + 1).is_none_or(|n| !n.is_alphanumeric())
    })
}

fn find_fence(chars: &[char], from: usize) -> Option<usize> {
    (from..chars.len().saturating_sub(2)).find(|&j| chars[j] == '`' && chars[j + 1] == '`' && chars[j + 2] == '`')
}

/// Length (in chars) of the URL starting at `i`, or 0.
fn url_len(chars: &[char], i: usize) -> usize {
    if i > 0 && chars[i - 1].is_alphanumeric() {
        return 0;
    }
    let starts = |p: &str| p.chars().enumerate().all(|(k, c)| chars.get(i + k).is_some_and(|x| x.eq_ignore_ascii_case(&c)));
    let prefix = if starts("https://") {
        8
    } else if starts("http://") {
        7
    } else if starts("www.") {
        4
    } else {
        return 0;
    };
    let mut end = chars[i..].iter().position(|c| c.is_whitespace()).map_or(chars.len(), |p| i + p);
    while end > i + prefix && matches!(chars[end - 1], '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '>' | '\'' | '"') {
        end -= 1;
    }
    if end > i + prefix { end - i } else { 0 }
}

#[derive(Clone, Copy, Default)]
struct Flags {
    bold: bool,
    italic: bool,
    strike: bool,
}

fn push_run(out: &mut Vec<Run>, text: String, f: Flags, mono: bool, link: Option<String>) {
    if text.is_empty() {
        return;
    }
    let run = Run { text, bold: f.bold, italic: f.italic, strike: f.strike, mono, link };
    if let Some(last) = out.last_mut()
        && last.link.is_none()
        && run.link.is_none()
        && (last.bold, last.italic, last.strike, last.mono) == (run.bold, run.italic, run.strike, run.mono)
    {
        last.text.push_str(&run.text);
    } else {
        out.push(run);
    }
}

fn inline(chars: &[char], f: Flags, out: &mut Vec<Run>) {
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let url = url_len(chars, i);
        if url > 0 {
            push_run(out, std::mem::take(&mut buf), f, false, None);
            let text: String = chars[i..i + url].iter().collect();
            let href = if text.to_ascii_lowercase().starts_with("www.") { format!("https://{text}") } else { text.clone() };
            push_run(out, text, f, false, Some(href));
            i += url;
            continue;
        }
        if c == '`' && chars.get(i + 1) == Some(&'`') && chars.get(i + 2) == Some(&'`') {
            let close = find_fence(chars, i + 3).filter(|&j| j > i + 3);
            if let Some(j) = close {
                push_run(out, std::mem::take(&mut buf), f, false, None);
                push_run(out, chars[i + 3..j].iter().collect(), f, true, None);
                i = j + 3;
                continue;
            }
        }
        if is_marker(c)
            && opens(chars, i)
            && let Some(j) = closer(chars, i)
        {
            push_run(out, std::mem::take(&mut buf), f, false, None);
            let inner = &chars[i + 1..j];
            match c {
                '`' => push_run(out, inner.iter().collect(), f, true, None),
                '*' => inline(inner, Flags { bold: true, ..f }, out),
                '_' => inline(inner, Flags { italic: true, ..f }, out),
                _ => inline(inner, Flags { strike: true, ..f }, out),
            }
            i = j + 1;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    push_run(out, buf, f, false, None);
}

fn classify(line: &str) -> (Kind, &str) {
    let t = line.trim_start();
    for m in ["- ", "* ", "• ", "・"] {
        if let Some(rest) = t.strip_prefix(m) {
            return (Kind::Bullet, rest.trim_start());
        }
    }
    if let Some(rest) = t.strip_prefix("> ") {
        return (Kind::Quote, rest);
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if (1..=3).contains(&digits)
        && let Some(rest) = t[digits..].strip_prefix(". ")
    {
        return (Kind::Number(format!("{}.", &t[..digits])), rest.trim_start());
    }
    (Kind::Paragraph, line)
}

fn line_block(line: &str) -> Block {
    let (kind, rest) = classify(line);
    let chars: Vec<char> = rest.chars().collect();
    let mut runs = Vec::new();
    inline(&chars, Flags::default(), &mut runs);
    Block { kind, runs }
}

/// Split `text` into blocks: one per line, except fenced multi-line code blocks.
pub fn parse(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut rest = text;
    'outer: while !rest.is_empty() {
        // A fence at a line start whose closing fence follows on a later line is a code block.
        let mut offset = 0;
        for line in rest.split_inclusive('\n') {
            if line.trim_start().starts_with("```")
                && let Some(open) = rest[offset..].find("```")
            {
                let body_start = offset + open + 3;
                if let Some(len) = rest[body_start..].find("```") {
                    let body = &rest[body_start..body_start + len];
                    if body.contains('\n') && !body.trim().is_empty() {
                        push_lines(&mut blocks, &rest[..offset]);
                        let code = body.strip_prefix('\n').unwrap_or(body);
                        let code = code.strip_suffix('\n').unwrap_or(code);
                        blocks.push(Block {
                            kind: Kind::Code,
                            runs: vec![Run { text: code.to_owned(), mono: true, ..Run::default() }],
                        });
                        rest = rest[body_start + len + 3..].strip_prefix('\n').unwrap_or(&rest[body_start + len + 3..]);
                        continue 'outer;
                    }
                }
            }
            offset += line.len();
        }
        push_lines(&mut blocks, rest);
        break;
    }
    blocks
}

fn push_lines(blocks: &mut Vec<Block>, text: &str) {
    if text.is_empty() {
        return;
    }
    let text = text.strip_suffix('\n').unwrap_or(text);
    blocks.extend(text.split('\n').map(|l| line_block(l.strip_suffix('\r').unwrap_or(l))));
}

// ---------------------------------------------------------------------------------------------
// Layout

fn format_for(run: &Run, s: &Style) -> TextFormat {
    let font = if run.mono {
        s.mono.clone()
    } else if run.bold {
        s.bold.clone()
    } else {
        s.font.clone()
    };
    let color = if run.link.is_some() { s.link } else { s.color };
    let mut f = TextFormat::simple(font, color);
    f.italics = run.italic;
    if run.strike {
        f.strikethrough = Stroke::new(1.0, color);
    }
    if run.mono {
        f.background = s.mono_bg;
    }
    f
}

/// Build the job for `blocks`. `glyph_width` measures list markers for the hanging indent.
pub fn layout(blocks: &[Block], style: &Style, glyph_width: &mut dyn FnMut(&FontId, &str) -> f32) -> Styled {
    let mut job = LayoutJob::default();
    let mut links = Vec::new();
    let mut quotes: Vec<Range<usize>> = Vec::new();
    let mut pos = 0usize; // chars emitted so far
    let base = TextFormat::simple(style.font.clone(), style.color);

    let append = |job: &mut LayoutJob, text: &str, lead: f32, fmt: TextFormat, pos: &mut usize| {
        job.append(text, lead, fmt);
        *pos += text.chars().count();
    };

    for (n, block) in blocks.iter().enumerate() {
        if n > 0 {
            append(&mut job, "\n", 0.0, base.clone(), &mut pos);
        }
        let start = pos;
        let first_section = job.sections.len();
        let mut lead = 0.0;
        match &block.kind {
            Kind::Paragraph | Kind::Code => {}
            Kind::Quote => lead = QUOTE_INDENT,
            Kind::Bullet | Kind::Number(_) => {
                let marker = match &block.kind {
                    Kind::Number(label) => label.as_str(),
                    _ => "•",
                };
                let w = glyph_width(&style.font, marker);
                append(&mut job, marker, LIST_MARKER_PAD, base.clone(), &mut pos);
                lead = (LIST_INDENT - LIST_MARKER_PAD - w).max(3.0);
            }
        }
        let content_first = job.sections.len();
        for run in &block.runs {
            let from = pos;
            append(&mut job, &run.text, lead, format_for(run, style), &mut pos);
            lead = 0.0;
            if let Some(url) = &run.link {
                links.push(Link { chars: from..pos, url: url.clone() });
            }
        }
        match &block.kind {
            Kind::Bullet | Kind::Number(_) => {
                if let Some(s) = job.sections.get_mut(first_section) {
                    s.wrap_indent = LIST_INDENT;
                }
            }
            Kind::Quote => {
                if let Some(s) = job.sections.get_mut(content_first) {
                    s.wrap_indent = QUOTE_INDENT;
                }
                match quotes.last_mut() {
                    Some(prev) if prev.end + 1 == start => prev.end = pos,
                    _ => quotes.push(start..pos),
                }
            }
            _ => {}
        }
    }
    Styled { job, links, quotes }
}

// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(text: &str) -> Vec<Run> {
        parse(text).remove(0).runs
    }

    fn plain(text: &str) -> Run {
        Run { text: text.to_owned(), ..Run::default() }
    }

    fn style() -> Style {
        Style {
            font: FontId::proportional(14.0),
            bold: FontId::proportional(14.0),
            mono: FontId::monospace(13.0),
            color: Color32::WHITE,
            link: Color32::BLUE,
            mono_bg: Color32::BLACK,
        }
    }

    #[test]
    fn bold_italic_strike_mono() {
        let r = runs("a *b* _i_ ~s~ ```m``` `c` z");
        assert_eq!(r[0], plain("a "));
        assert_eq!(r[1], Run { text: "b".into(), bold: true, ..Run::default() });
        assert_eq!(r[3], Run { text: "i".into(), italic: true, ..Run::default() });
        assert_eq!(r[5], Run { text: "s".into(), strike: true, ..Run::default() });
        assert_eq!(r[7], Run { text: "m".into(), mono: true, ..Run::default() });
        assert_eq!(r[9], Run { text: "c".into(), mono: true, ..Run::default() });
        assert_eq!(r[10], plain(" z"));
    }

    #[test]
    fn nested_styles_combine() {
        let r = runs("*bold _both_ bold*");
        assert_eq!(r[0], Run { text: "bold ".into(), bold: true, ..Run::default() });
        assert_eq!(r[1], Run { text: "both".into(), bold: true, italic: true, ..Run::default() });
    }

    #[test]
    fn unbalanced_markers_stay_literal() {
        assert_eq!(runs("2*3*4"), vec![plain("2*3*4")]);
        assert_eq!(runs("snake_case_word"), vec![plain("snake_case_word")]);
        assert_eq!(runs("a * b * c"), vec![plain("a * b * c")]);
        assert_eq!(runs("*open only"), vec![plain("*open only")]);
        assert_eq!(runs("~ x ~"), vec![plain("~ x ~")]);
        assert_eq!(runs("_ no_"), vec![plain("_ no_")]);
    }

    #[test]
    fn closing_marker_needs_a_word_boundary() {
        assert_eq!(runs("*a*b"), vec![plain("*a*b")]);
        let r = runs("(*a*)");
        assert_eq!(r[1], Run { text: "a".into(), bold: true, ..Run::default() });
    }

    #[test]
    fn bullet_list_has_hanging_indent() {
        let blocks = parse("- one\n* two *x*\n• three");
        assert_eq!(blocks.iter().map(|b| b.kind.clone()).collect::<Vec<_>>(), vec![Kind::Bullet; 3]);
        let styled = layout(&blocks, &style(), &mut |_, _| 5.0);
        assert_eq!(styled.job.text, "•one\n•two x\n•three");
        // Each item's first section carries the wrap indent; content starts at the list indent.
        let marker = &styled.job.sections[0];
        assert_eq!(marker.wrap_indent, LIST_INDENT);
        assert_eq!(marker.leading_space + 5.0 + styled.job.sections[1].leading_space, LIST_INDENT);
    }

    #[test]
    fn numbered_list() {
        let blocks = parse("1. first\n2. second\n10. tenth\n3.x");
        assert_eq!(blocks[0].kind, Kind::Number("1.".into()));
        assert_eq!(blocks[2].kind, Kind::Number("10.".into()));
        assert_eq!(blocks[3].kind, Kind::Paragraph);
        let styled = layout(&blocks[..2], &style(), &mut |_, _| 8.0);
        assert_eq!(styled.job.text, "1.first\n2.second");
    }

    #[test]
    fn url_becomes_link_without_trailing_punctuation() {
        let blocks = parse("see https://example.com/a_b_c, ok www.x.org.");
        let styled = layout(&blocks, &style(), &mut |_, _| 5.0);
        assert_eq!(styled.links.len(), 2);
        assert_eq!(styled.links[0].url, "https://example.com/a_b_c");
        assert_eq!(styled.links[1].url, "https://www.x.org");
        let text: Vec<char> = styled.job.text.chars().collect();
        let first: String = text[styled.links[0].chars.clone()].iter().collect();
        assert_eq!(first, "https://example.com/a_b_c");
        assert!(styled.job.text.ends_with("www.x.org."));
    }

    #[test]
    fn markers_around_url_are_consumed() {
        let r = runs("*https://a.io*");
        assert_eq!(r.len(), 1);
        assert!(r[0].bold);
        assert_eq!(r[0].link.as_deref(), Some("https://a.io"));
    }

    #[test]
    fn quotes_and_fenced_code() {
        let blocks = parse("> quoted\n> more\nplain\n```\nlet a = 1;\nlet b = 2;\n```\nafter");
        assert_eq!(blocks[0].kind, Kind::Quote);
        assert_eq!(blocks[2].kind, Kind::Paragraph);
        assert_eq!(blocks[3].kind, Kind::Code);
        assert_eq!(blocks[3].runs[0].text, "let a = 1;\nlet b = 2;");
        assert_eq!(blocks[4].runs, vec![plain("after")]);
        let styled = layout(&blocks, &style(), &mut |_, _| 5.0);
        assert_eq!(styled.quotes, vec![0..11]);
    }

    #[test]
    fn crlf_and_blank_lines_keep_paragraphs() {
        let blocks = parse("a\r\n\r\nb");
        assert_eq!(blocks.len(), 3);
        assert!(blocks[1].runs.is_empty());
    }
}
