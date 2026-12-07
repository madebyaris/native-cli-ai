//! Markdown for the human stream: styled ANSI text wrapped to the terminal.
//!
//! Renders the subset of CommonMark that assistant replies use: headings,
//! paragraphs, emphasis, inline code, links, lists (nested, ordered, task),
//! block quotes, fenced code (syntax highlighted), tables, and rules. Output
//! contains no raw markdown markers.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::{Style as SynStyle, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const BULLET: &str = "•";
const QUOTE_BAR: &str = "│ ";
const MIN_WIDTH: usize = 20;

/// Render markdown as ANSI-styled lines wrapped to `width` columns.
///
/// Lines are joined with `\n` and have no trailing newline.
pub fn render(markdown: &str, width: usize) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);

    let mut renderer = Renderer::new(width.max(MIN_WIDTH));
    for event in Parser::new_ext(markdown, options) {
        renderer.handle(event);
    }
    renderer.finish()
}

/// Remove ANSI escape sequences (CSI form only).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: bool,
    heading: bool,
    quote: bool,
    dim: bool,
}

impl InlineStyle {
    fn sgr(self) -> String {
        let mut codes: Vec<&str> = Vec::new();
        if self.heading {
            codes.push("1");
            codes.push("38;2;110;200;255");
        }
        if self.bold {
            codes.push("1");
        }
        if self.italic || self.quote {
            codes.push("3");
        }
        if self.strike {
            codes.push("9");
        }
        if self.link {
            codes.push("4");
            codes.push("38;2;120;170;255");
        }
        if self.code {
            codes.push("38;2;240;170;120");
        }
        if self.quote || self.dim {
            codes.push("2");
        }
        if codes.is_empty() {
            return String::new();
        }
        format!("\x1b[{}m", codes.join(";"))
    }
}

/// One whitespace-delimited word with its style.
#[derive(Clone)]
struct Token {
    text: String,
    style: InlineStyle,
    /// Whitespace separates this token from the previous one.
    space_before: bool,
}

struct ListCtx {
    next_number: Option<u64>,
    continuation: String,
}

struct TableState {
    alignments: Vec<Alignment>,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    row: Vec<String>,
    cell: String,
}

struct CodeState {
    lang: String,
    body: String,
}

struct Renderer {
    width: usize,
    lines: Vec<String>,
    tokens: Vec<Token>,
    pending_space: bool,
    style: InlineStyle,
    heading: Option<HeadingLevel>,
    quote_depth: usize,
    lists: Vec<ListCtx>,
    first_prefix: Option<String>,
    link_url: Option<String>,
    code: Option<CodeState>,
    table: Option<TableState>,
}

impl Renderer {
    fn new(width: usize) -> Self {
        Self {
            width,
            lines: Vec::new(),
            tokens: Vec::new(),
            pending_space: false,
            style: InlineStyle::default(),
            heading: None,
            quote_depth: 0,
            lists: Vec::new(),
            first_prefix: None,
            link_url: None,
            code: None,
            table: None,
        }
    }

    fn handle(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(text) => {
                let style = InlineStyle {
                    code: true,
                    ..self.style
                };
                self.push_words(&text, style);
            }
            Event::SoftBreak => self.pending_space = true,
            Event::HardBreak => self.flush_paragraph(),
            Event::Rule => {
                self.flush_paragraph();
                self.block_gap();
                let rule = "─".repeat(self.width.min(72));
                self.lines.push(format!("{DIM}{rule}{RESET}"));
            }
            Event::TaskListMarker(checked) => {
                let mark = if checked { "[x] " } else { "[ ] " };
                self.push_words(mark, self.style);
            }
            Event::Html(text) | Event::InlineHtml(text) => self.push_words(&text, self.style),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.lists.is_empty() {
                    self.block_gap();
                }
            }
            Tag::Heading { level, .. } => {
                self.block_gap();
                self.heading = Some(level);
                self.style.heading = true;
            }
            Tag::BlockQuote(_) => {
                self.flush_paragraph();
                self.block_gap();
                self.quote_depth += 1;
                self.style.quote = true;
            }
            Tag::CodeBlock(kind) => {
                self.flush_paragraph();
                self.block_gap();
                let lang = match kind {
                    CodeBlockKind::Fenced(lang) => {
                        lang.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(CodeState {
                    lang,
                    body: String::new(),
                });
            }
            Tag::List(start) => {
                self.flush_paragraph();
                if self.lists.is_empty() {
                    self.block_gap();
                }
                self.lists.push(ListCtx {
                    next_number: start,
                    continuation: String::new(),
                });
            }
            Tag::Item => {
                self.flush_paragraph();
                self.start_item();
            }
            Tag::Emphasis => self.style.italic = true,
            Tag::Strong => self.style.bold = true,
            Tag::Strikethrough => self.style.strike = true,
            Tag::Link { dest_url, .. } => {
                self.style.link = true;
                self.link_url = Some(dest_url.to_string());
            }
            Tag::Image { dest_url, .. } => {
                self.style.link = true;
                self.link_url = Some(dest_url.to_string());
            }
            Tag::Table(alignments) => {
                self.flush_paragraph();
                self.block_gap();
                self.table = Some(TableState {
                    alignments,
                    header: Vec::new(),
                    rows: Vec::new(),
                    row: Vec::new(),
                    cell: String::new(),
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.cell.clear();
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush_paragraph(),
            TagEnd::Heading(_) => {
                self.flush_paragraph();
                self.heading = None;
                self.style.heading = false;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_paragraph();
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.style.quote = self.quote_depth > 0;
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.render_code(&code.lang, &code.body);
                }
            }
            TagEnd::List(_) => {
                self.flush_paragraph();
                self.lists.pop();
            }
            TagEnd::Item => self.flush_paragraph(),
            TagEnd::Emphasis => self.style.italic = false,
            TagEnd::Strong => self.style.bold = false,
            TagEnd::Strikethrough => self.style.strike = false,
            TagEnd::Link | TagEnd::Image => {
                self.style.link = false;
                if let Some(url) = self.link_url.take()
                    && !url.is_empty()
                {
                    let style = InlineStyle {
                        dim: true,
                        ..self.style
                    };
                    self.push_words(&format!("({url})"), style);
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    let cell = std::mem::take(&mut table.cell);
                    table.row.push(cell.trim().to_string());
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    // The header cells sit directly under the head, with no row wrapper.
                    table.header = std::mem::take(&mut table.row);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.render_table(table);
                }
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        if let Some(code) = self.code.as_mut() {
            code.body.push_str(text);
            return;
        }
        if let Some(table) = self.table.as_mut() {
            table.cell.push_str(text);
            return;
        }
        let style = self.style;
        self.push_words(text, style);
    }

    /// Split `text` on whitespace into tokens that carry `style`.
    /// Inside a table cell, text is collected as plain cell content instead.
    fn push_words(&mut self, text: &str, style: InlineStyle) {
        if let Some(table) = self.table.as_mut() {
            table.cell.push_str(text);
            return;
        }
        let mut current = String::new();
        let mut current_space = self.pending_space;
        for ch in text.chars() {
            if ch.is_whitespace() {
                if !current.is_empty() {
                    self.tokens.push(Token {
                        text: std::mem::take(&mut current),
                        style,
                        space_before: current_space,
                    });
                }
                self.pending_space = true;
                current_space = true;
            } else {
                if current.is_empty() {
                    current_space = self.pending_space;
                    self.pending_space = false;
                }
                current.push(ch);
            }
        }
        if !current.is_empty() {
            self.tokens.push(Token {
                text: current,
                style,
                space_before: current_space,
            });
        }
    }

    fn start_item(&mut self) {
        let depth = self.lists.len().max(1);
        let indent = "  ".repeat(depth - 1);
        let marker = match self.lists.last_mut() {
            Some(list) => match list.next_number {
                Some(n) => {
                    list.next_number = Some(n + 1);
                    format!("{n}. ")
                }
                None => format!("{BULLET} "),
            },
            None => format!("{BULLET} "),
        };
        let continuation = " ".repeat(marker.width());
        if let Some(list) = self.lists.last_mut() {
            list.continuation = format!("{indent}{continuation}");
        }
        self.first_prefix = Some(format!("{indent}{DIM}{marker}{RESET}"));
    }

    fn prefix_for_lines(&self) -> (String, String) {
        let quote = if self.quote_depth > 0 {
            format!("{DIM}{}{RESET}", QUOTE_BAR.repeat(self.quote_depth))
        } else {
            String::new()
        };
        let continuation = self
            .lists
            .last()
            .map(|list| list.continuation.clone())
            .unwrap_or_default();
        (quote.clone(), format!("{quote}{continuation}"))
    }

    /// Wrap pending inline tokens into lines and clear them.
    fn flush_paragraph(&mut self) {
        if self.tokens.is_empty() {
            return;
        }
        let tokens = std::mem::take(&mut self.tokens);
        self.pending_space = false;
        let (quote_first, quote_rest) = self.prefix_for_lines();
        let first_prefix = self.first_prefix.take().unwrap_or_default();
        let first = format!("{quote_first}{first_prefix}");
        let wrapped = wrap_tokens(&tokens, self.width, &first, &quote_rest);
        self.lines.extend(wrapped);
    }

    fn block_gap(&mut self) {
        if let Some(last) = self.lines.last()
            && !last.is_empty()
        {
            self.lines.push(String::new());
        }
    }

    fn render_code(&mut self, lang: &str, body: &str) {
        let body = body.strip_suffix('\n').unwrap_or(body);
        let label = if lang.is_empty() {
            String::new()
        } else {
            format!(" {lang} ")
        };
        let box_width = self.width.min(80).max(label.width() + 4);
        let top_fill = box_width.saturating_sub(label.width() + 3);
        self.lines
            .push(format!("{DIM}╭─{label}{}{RESET}", "─".repeat(top_fill)));
        for line in highlight(lang, body) {
            self.lines.push(format!("{DIM}│{RESET} {line}"));
        }
        self.lines.push(format!(
            "{DIM}╰{}{RESET}",
            "─".repeat(box_width.saturating_sub(1))
        ));
    }

    fn render_table(&mut self, table: TableState) {
        let columns = table
            .header
            .len()
            .max(table.rows.iter().map(Vec::len).max().unwrap_or(0));
        if columns == 0 {
            return;
        }
        let mut widths: Vec<usize> = (0..columns)
            .map(|c| {
                std::iter::once(table.header.get(c))
                    .chain(table.rows.iter().map(|row| row.get(c)))
                    .map(|cell| cell.map(|t| t.width()).unwrap_or(0))
                    .max()
                    .unwrap_or(0)
                    .max(1)
            })
            .collect();
        let gap = 2;
        let budget = self.width.saturating_sub(gap * (columns - 1));
        while widths.iter().sum::<usize>() > budget {
            if let Some(widest) = widths.iter_mut().max_by_key(|w| **w) {
                if *widest <= 3 {
                    break;
                }
                *widest -= 1;
            }
        }

        let format_row = |cells: &[String], bold: bool| -> String {
            let mut out = String::new();
            for (c, width) in widths.iter().enumerate() {
                if c > 0 {
                    out.push_str(&" ".repeat(gap));
                }
                let text = cells.get(c).map(String::as_str).unwrap_or("");
                let text = fit(text, *width);
                let align = table.alignments.get(c).copied().unwrap_or(Alignment::None);
                let last = c + 1 == columns;
                let padded = if last && matches!(align, Alignment::None | Alignment::Left) {
                    text
                } else {
                    pad(&text, *width, align)
                };
                if bold {
                    out.push_str(&format!("\x1b[1m{padded}{RESET}"));
                } else {
                    out.push_str(&padded);
                }
            }
            out
        };

        if !table.header.is_empty() {
            self.lines.push(format_row(&table.header, true));
            let rule: usize = widths.iter().sum::<usize>() + gap * (columns - 1);
            self.lines.push(format!("{DIM}{}{RESET}", "─".repeat(rule)));
        }
        for row in &table.rows {
            self.lines.push(format_row(row, false));
        }
    }

    fn finish(mut self) -> String {
        self.flush_paragraph();
        while self.lines.last().is_some_and(String::is_empty) {
            self.lines.pop();
        }
        while self.lines.first().is_some_and(String::is_empty) {
            self.lines.remove(0);
        }
        self.lines.join("\n")
    }
}

/// Greedy word wrap. `first` and `rest` are the line prefixes (may contain SGR).
/// Style escapes are emitted only where the style changes.
fn wrap_tokens(tokens: &[Token], width: usize, first: &str, rest: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::from(first);
    let mut line_width = 0usize;
    let mut has_content = false;
    let mut active = InlineStyle::default();

    for token in tokens {
        let word_width = token.text.width();
        let gap = usize::from(has_content && token.space_before);
        if has_content && line_width + gap + word_width > width {
            if active != InlineStyle::default() {
                line.push_str(RESET);
            }
            lines.push(line);
            line = String::from(rest);
            line_width = 0;
            has_content = false;
            active = InlineStyle::default();
        }
        if has_content && token.space_before {
            line.push(' ');
            line_width += 1;
        }
        if token.style != active {
            if active != InlineStyle::default() {
                line.push_str(RESET);
            }
            if token.style != InlineStyle::default() {
                line.push_str(&token.style.sgr());
            }
            active = token.style;
        }
        line.push_str(&token.text);
        line_width += word_width;
        has_content = true;
    }
    if active != InlineStyle::default() {
        line.push_str(RESET);
    }
    if has_content {
        lines.push(line);
    }
    lines
}

/// Syntax-highlight a code block; falls back to plain text for unknown languages.
fn highlight(lang: &str, body: &str) -> Vec<String> {
    let syntaxes = syntax_set();
    let themes = theme_set();
    let syntax = syntaxes
        .find_syntax_by_token(lang)
        .unwrap_or_else(|| syntaxes.find_syntax_plain_text());
    let theme = &themes.themes["base16-ocean.dark"];
    let mut highlighter = HighlightLines::new(syntax, theme);
    LinesWithEndings::from(body)
        .map(|line| {
            let ranges = highlighter
                .highlight_line(line, syntaxes)
                .unwrap_or_default();
            let mut out = String::new();
            for (style, text) in ranges {
                let text = text.trim_end_matches(['\n', '\r']);
                if text.is_empty() {
                    continue;
                }
                out.push_str(&syn_sgr(style));
                out.push_str(text);
                out.push_str(RESET);
            }
            out
        })
        .collect()
}

fn syn_sgr(style: SynStyle) -> String {
    let c = style.foreground;
    format!("\x1b[38;2;{};{};{}m", c.r, c.g, c.b)
}

fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme_set() -> &'static ThemeSet {
    static SET: OnceLock<ThemeSet> = OnceLock::new();
    SET.get_or_init(ThemeSet::load_defaults)
}

/// Truncate plain text to `width` display columns, adding an ellipsis.
fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn pad(text: &str, width: usize, align: Alignment) -> String {
    let fill = width.saturating_sub(text.width());
    match align {
        Alignment::Right => format!("{}{text}", " ".repeat(fill)),
        Alignment::Center => {
            let left = fill / 2;
            format!("{}{text}{}", " ".repeat(left), " ".repeat(fill - left))
        }
        _ => format!("{text}{}", " ".repeat(fill)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(md: &str, width: usize) -> String {
        strip_ansi(&render(md, width))
    }

    #[test]
    fn headings_drop_hash_markers_and_keep_bold() {
        let out = render("## Reading a Result\n\nBody text.", 80);
        assert!(!strip_ansi(&out).contains("##"));
        assert!(
            out.contains("\x1b[1;38;2;110;200;255m"),
            "heading style missing: {out:?}"
        );
        assert!(strip_ansi(&out).contains("Reading a Result"));
    }

    #[test]
    fn bold_and_inline_code_lose_their_markers() {
        let out = render("Use **match** and `unwrap` carefully.", 80);
        let text = strip_ansi(&out);
        assert_eq!(text, "Use match and unwrap carefully.");
        assert!(out.contains("\x1b[1m"));
        assert!(out.contains("38;2;240;170;120"));
    }

    #[test]
    fn bullets_and_ordered_lists_are_marked() {
        let text = plain("- first\n- second\n\n1. one\n2. two\n", 80);
        assert!(text.contains("• first"), "{text}");
        assert!(text.contains("• second"), "{text}");
        assert!(text.contains("1. one"), "{text}");
        assert!(text.contains("2. two"), "{text}");
    }

    #[test]
    fn nested_lists_indent_under_their_parent() {
        let text = plain("- outer\n  - inner\n", 80);
        let inner = text.lines().find(|l| l.contains("inner")).unwrap();
        assert!(inner.starts_with("  "), "inner not indented: {inner:?}");
    }

    #[test]
    fn code_blocks_are_framed_and_highlighted() {
        let out = render("```rust\nfn main() {}\n```", 80);
        let text = strip_ansi(&out);
        assert!(text.contains("╭─ rust"), "{text}");
        assert!(text.contains("│ fn main() {}"), "{text}");
        assert!(text.contains("╰"), "{text}");
        assert!(!text.contains("```"));
        assert!(out.contains("\x1b[38;2;"), "no syntax colors: {out:?}");
    }

    #[test]
    fn tables_align_columns() {
        let md = "| Variant | Meaning |\n| --- | --- |\n| `Ok(value)` | succeeded |\n| `Err(e)` | failed |\n";
        let text = plain(md, 80);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() >= 4, "{text}");
        let meaning_col = lines[0].find("Meaning").unwrap();
        assert_eq!(lines[2].find("succeeded"), Some(meaning_col), "{text}");
        assert_eq!(lines[3].find("failed"), Some(meaning_col), "{text}");
        assert!(!text.contains("|"), "raw pipes left: {text}");
    }

    #[test]
    fn paragraphs_wrap_within_width() {
        let long = "word ".repeat(60);
        let text = plain(&long, 40);
        assert!(text.lines().count() > 1);
        for line in text.lines() {
            assert!(
                line.width() <= 40,
                "line too wide ({}): {line:?}",
                line.width()
            );
        }
    }

    #[test]
    fn links_show_text_and_url() {
        let text = plain("See [the docs](https://example.com/docs).", 80);
        assert!(text.contains("the docs"), "{text}");
        assert!(text.contains("(https://example.com/docs)"), "{text}");
        assert!(!text.contains("]("), "{text}");
    }

    #[test]
    fn wide_tables_fit_the_terminal() {
        let md = "| Name | Description |\n| --- | --- |\n| alpha | a very long description that will not fit in a narrow terminal window |\n";
        let text = plain(md, 40);
        for line in text.lines() {
            assert!(
                line.width() <= 40,
                "table line too wide ({}): {line:?}",
                line.width()
            );
        }
        assert!(text.contains('…'), "expected truncation: {text}");
    }

    #[test]
    fn block_quotes_get_a_bar_on_every_line() {
        let text = plain(
            "> first line of a quote that is long enough to wrap onto another line when narrow\n",
            30,
        );
        let quoted: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        assert!(quoted.len() > 1, "{text}");
        for line in quoted {
            assert!(line.starts_with("│ "), "missing bar: {line:?}");
        }
    }

    #[test]
    fn long_words_are_not_split_or_dropped() {
        let word = "x".repeat(50);
        let text = plain(&format!("start {word} end"), 20);
        assert!(text.contains(&word), "{text}");
        assert!(text.contains("end"), "{text}");
    }

    #[test]
    fn unicode_text_wraps_by_display_width() {
        let text = plain(
            "Ringkasan singkat: ini contoh teks berbahasa Indonesia yang cukup panjang untuk dibungkus.",
            30,
        );
        for line in text.lines() {
            assert!(line.width() <= 30, "too wide: {line:?}");
        }
        assert!(text.contains("berbahasa Indonesia"), "{text}");
    }

    #[test]
    fn empty_input_renders_nothing() {
        assert_eq!(render("", 80), "");
        assert_eq!(render("   \n\n", 80), "");
    }

    #[test]
    fn plain_text_without_markdown_is_unchanged() {
        assert_eq!(plain("just a sentence.", 80), "just a sentence.");
    }
}
