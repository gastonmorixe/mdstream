use crate::cli::WrapMode;
use crate::highlight::{make_highlighter, syntect_assets};
use crate::theme::{
    CodeTheme, DEFAULT_CODE_THEME, DEFAULT_INLINE_CODE_COLOR, DEFAULT_SHOW_CODE_BACKGROUND,
    PaletteColor,
};
use anyhow::Result;
use crossterm::terminal;
use regex::Regex;
use std::io::{IsTerminal, Read, Write};
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::util::as_24_bit_terminal_escaped;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const ITALIC: &str = "\x1b[3m";
const UNDERLINE: &str = "\x1b[4m";
const STRIKETHROUGH: &str = "\x1b[9m";
// Attribute-specific "off" codes. Closing an inline span with these instead
// of a blanket RESET (`\x1b[0m`) means an inner style turning off does not
// strip the outer style from the text that follows on the same line.
const BOLD_OFF: &str = "\x1b[22m"; // also clears DIM (they share the intensity slot)
const ITALIC_OFF: &str = "\x1b[23m";
const UNDERLINE_OFF: &str = "\x1b[24m";
const STRIKETHROUGH_OFF: &str = "\x1b[29m";
const FG_DEFAULT: &str = "\x1b[39m";
/// Fixed width of the framing rule that brackets a fenced code block (open
/// label line and closing border). Kept constant so the top and bottom of a
/// code block always line up regardless of terminal width.
const CODE_FRAME_WIDTH: usize = 40;

/// Smallest content budget (cells) on which `--wrap` breaks a line. A line
/// whose budget after its prefix is smaller renders unwrapped.
const WRAP_MIN_BUDGET: usize = 10;
const BRIGHT_BLUE: &str = "\x1b[94m";
const BRIGHT_GREEN: &str = "\x1b[92m";
const BRIGHT_MAGENTA: &str = "\x1b[95m";

const LIST_BULLETS: &[&str] = &["•", "◦", "▪", "‣"];

/// Single-cell marker drawn at the left of the live partial row when
/// the buffer has outgrown the visible budget. Reserves exactly one
/// column so the rest of the budget is paid out to a tail-window of
/// the partial. U+2026 HORIZONTAL ELLIPSIS is one cell in every common
/// terminal font and universally read as "there is more here".
const TAIL_WINDOW_MARKER: char = '…';

const LANG_COLOR_DEFAULT: &str = DIM;

const LANG_COLORS: &[(&str, &str)] = &[
    ("rust", "\x1b[38;2;255;140;60m"),
    ("c", "\x1b[38;2;100;160;255m"),
    ("cpp", "\x1b[38;2;100;160;255m"),
    ("python", "\x1b[38;2;80;180;255m"),
    ("py", "\x1b[38;2;80;180;255m"),
    ("javascript", "\x1b[38;2;255;220;60m"),
    ("js", "\x1b[38;2;255;220;60m"),
    ("typescript", "\x1b[38;2;50;150;255m"),
    ("ts", "\x1b[38;2;50;150;255m"),
    ("go", "\x1b[38;2;0;173;216m"),
    ("swift", "\x1b[38;2;255;100;50m"),
    ("html", "\x1b[38;2;255;100;50m"),
    ("css", "\x1b[38;2;50;130;255m"),
    ("bash", "\x1b[38;2;190;150;80m"),
    ("sh", "\x1b[38;2;190;150;80m"),
    ("zsh", "\x1b[38;2;100;200;100m"),
    ("ruby", "\x1b[38;2;220;60;60m"),
    ("java", "\x1b[38;2;240;130;50m"),
    ("kotlin", "\x1b[38;2;180;100;255m"),
    ("sql", "\x1b[38;2;200;200;100m"),
    ("shell", "\x1b[38;2;190;150;80m"),
    ("fish", "\x1b[38;2;190;150;80m"),
    ("json", "\x1b[38;2;180;180;180m"),
    ("yaml", "\x1b[38;2;180;180;180m"),
    ("toml", "\x1b[38;2;180;180;180m"),
    ("markdown", "\x1b[38;2;180;180;180m"),
    ("md", "\x1b[38;2;180;180;180m"),
    ("lua", "\x1b[38;2;50;50;200m"),
    ("php", "\x1b[38;2;120;120;200m"),
    ("r", "\x1b[38;2;40;100;200m"),
    ("elixir", "\x1b[38;2;120;80;160m"),
    ("haskell", "\x1b[38;2;120;100;160m"),
    ("zig", "\x1b[38;2;255;180;50m"),
    ("nim", "\x1b[38;2;255;220;80m"),
    ("dart", "\x1b[38;2;0;180;220m"),
    ("scala", "\x1b[38;2;200;50;50m"),
];

fn heading_re() -> &'static Regex {
    // CommonMark 4.2: up to 3 leading spaces, 1-6 `#`, then a required space
    // (or end of line for an empty heading), then the content.
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^( {0,3})(#{1,6})(?:[ \t]+(.*?))?[ \t]*$").unwrap())
}

/// Strip an ATX closing `#` sequence: a run of `#` at the end of the heading
/// content that is preceded by a space (or is the whole content). A trailing
/// `#` NOT preceded by a space is literal text (CommonMark ex75).
fn strip_atx_closing(content: &str) -> &str {
    let trimmed = content.trim_end();
    let without = trimmed.trim_end_matches('#');
    if without.len() == trimmed.len() {
        return content.trim_end(); // no trailing '#'
    }
    if without.is_empty() {
        return ""; // content was all '#'
    }
    if without.ends_with([' ', '\t']) {
        without.trim_end()
    } else {
        content.trim_end() // '#' glued to text => literal
    }
}

fn fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\s*)(```+|~~~+)(.*)$").unwrap())
}

/// Parse a fence line into `(indent_cols, fence_char, fence_len, info_trimmed)`.
/// Returns `None` when the line is not a fence at all.
fn parse_fence(stripped: &str) -> Option<(usize, char, usize, String)> {
    let caps = fence_re().captures(stripped)?;
    let indent = caps.get(1).map(|m| m.as_str().chars().count()).unwrap_or(0);
    let run = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
    let ch = run.chars().next()?;
    let len = run.chars().count();
    let info = caps
        .get(3)
        .map(|m| m.as_str().trim().to_owned())
        .unwrap_or_default();
    Some((indent, ch, len, info))
}

/// A fence line is a valid OPENER when its indent is <= 3 and, for backtick
/// fences, the info string contains no backtick (CommonMark §4.5: a ``` info
/// string may not contain a backtick, otherwise the line is a paragraph).
fn is_fence_opener(indent: usize, ch: char, info: &str) -> bool {
    indent <= 3 && (ch == '~' || !info.contains('`'))
}

fn task_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\s*)([-*+])\s+\[([ xX])\]\s+(.*)$").unwrap())
}

fn list_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\s*)([-*+])\s+(.*)$").unwrap())
}

fn ordered_re() -> &'static Regex {
    // Accepts both single-integer markers (`1.`) and explicit hierarchical
    // markers typed in source (`1.2.3.`), matching Python mdstream.py:153.
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\s*)((?:\d+\.)*\d+)\.?\s+(.*)$").unwrap())
}

fn rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\s*[-*_]\s*){3,}$").unwrap())
}

fn strike_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"~~(.+?)~~").unwrap())
}

fn code_span_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`([^`]+)`").unwrap())
}

fn image_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\(([^)]+)\)").unwrap())
}

fn link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").unwrap())
}

fn autolink_re() -> &'static Regex {
    // Any scheme:rest in angle brackets is a CommonMark autolink, plus bare
    // email autolinks `<addr@host>`. We render the inner text styled either
    // way. (Scheme must be a letter followed by letters/digits/+/-/.)
    // Keep `<ns::tag>` literal: agent transcripts use it as an XML-like tag.
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"<([a-zA-Z][a-zA-Z0-9+.-]*:[^:>\s][^>\s]*|[^\s<>@]+@[^\s<>@]+\.[^\s<>@]+)>")
            .unwrap()
    })
}

fn bare_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://[^\s<>()]+").unwrap())
}

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap())
}

fn table_candidate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Accept either:
        //   - 1-column form: `| ... |` (both leading and trailing
        //     pipes mandatory, otherwise we'd false-positive on prose
        //     containing a single `|`),
        //   - 2+ column GFM form: any line with at least one inner
        //     pipe, leading/trailing pipes optional.
        Regex::new(r"^\s*(?:\|.+\||\|?.+\|.+\|?)\s*$").unwrap()
    })
}

fn table_separator_cell_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // GFM requires only ONE hyphen per delimiter cell, optionally wrapped
    // in alignment colons: `-`, `:-`, `-:`, `:-:`, `--:`, `:--`, etc. The
    // old `{3,}` quantifier rejected every alignment delimiter with fewer
    // than 3 dashes (`--:`, `:-:`, ...), so valid GFM tables leaked as raw
    // `| ... |` markdown. `-+` matches one-or-more, while still rejecting
    // colon-only cells (`:`, `::`) which carry no hyphen.
    RE.get_or_init(|| Regex::new(r"^:?-+:?$").unwrap())
}

fn lang_color(lang: &str) -> &'static str {
    LANG_COLORS
        .iter()
        .find_map(|(candidate, color)| (*candidate == lang).then_some(*color))
        .unwrap_or(LANG_COLOR_DEFAULT)
}

fn split_blockquote(line: &str) -> (usize, &str) {
    split_blockquote_up_to(line, usize::MAX)
}

fn split_blockquote_up_to(line: &str, limit: usize) -> (usize, &str) {
    // Strip any leading whitespace (tabs, spaces, NBSP, ...) before the first
    // `>` to match Python `_split_blockquote` (mdstream.py:236, `\s*` prefix).
    let mut rest = line.trim_start_matches(char::is_whitespace);
    let mut depth = 0;

    while depth < limit
        && let Some(after) = rest.strip_prefix('>')
    {
        depth += 1;
        rest = after.strip_prefix(' ').unwrap_or(after);
    }

    if depth == 0 { (0, line) } else { (depth, rest) }
}

fn ignored_html_wrapper_tag(line: &str) -> bool {
    let stripped = line.trim();
    if !(stripped.starts_with('<') && stripped.ends_with('>')) {
        return false;
    }
    if stripped.contains("://") {
        return false;
    }

    let inner = stripped
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim_start_matches('/')
        .trim_end_matches('/')
        .trim();
    let tag = inner
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .collect::<String>()
        .to_ascii_lowercase();

    matches!(tag.as_str(), "div" | "span" | "p" | "center")
}

fn split_table_row(line: &str) -> Option<Vec<String>> {
    let stripped_full = line.trim();
    if !stripped_full.contains('|') {
        return None;
    }
    let had_leading = stripped_full.starts_with('|');
    let had_trailing = stripped_full.ends_with('|');
    let mut stripped = stripped_full;
    if let Some(rest) = stripped.strip_prefix('|') {
        stripped = rest;
    }
    if let Some(rest) = stripped.strip_suffix('|') {
        stripped = rest;
    }
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = stripped.chars().peekable();
    let mut code_span_ticks: Option<usize> = None;

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            current.push(ch);
            if let Some(next) = chars.next() {
                current.push(next);
            }
            continue;
        }

        if ch == '`' {
            let mut tick_count = 1usize;
            while matches!(chars.peek(), Some('`')) {
                chars.next();
                tick_count += 1;
            }
            current.push_str(&"`".repeat(tick_count));
            match code_span_ticks {
                Some(active) if active == tick_count => code_span_ticks = None,
                None => code_span_ticks = Some(tick_count),
                _ => {}
            }
            continue;
        }

        if ch == '|' && code_span_ticks.is_none() {
            cells.push(current.trim().to_owned());
            current.clear();
            continue;
        }

        current.push(ch);
    }
    cells.push(current.trim().to_owned());
    // Allow 1-cell rows ONLY when both leading and trailing pipes
    // were present and the cell carries content — that's the
    // canonical 1-column-table shape (`| huge |`, `|------|`).
    // Otherwise require >= 2 cells, matching GFM's permissive form
    // `A | B` where the outer pipes are optional.
    let min_cells = if had_leading && had_trailing { 1 } else { 2 };
    if cells.len() < min_cells {
        return None;
    }
    if cells.len() == 1 && cells[0].is_empty() {
        return None;
    }
    Some(cells)
}

fn parse_table_separator(line: &str) -> Option<Vec<Alignment>> {
    let cells = split_table_row(line)?;
    let mut alignments = Vec::with_capacity(cells.len());
    for cell in cells {
        if !table_separator_cell_re().is_match(&cell) {
            return None;
        }
        let alignment = if cell.starts_with(':') && cell.ends_with(':') {
            Alignment::Center
        } else if cell.ends_with(':') {
            Alignment::Right
        } else {
            Alignment::Left
        };
        alignments.push(alignment);
    }
    Some(alignments)
}

fn looks_like_table_row(line: &str) -> bool {
    let stripped = line.trim();
    !stripped.is_empty()
        && table_candidate_re().is_match(stripped)
        && split_table_row(stripped).is_some()
}

fn block_prefix(base_pad: &str, quote_depth: usize) -> String {
    if quote_depth == 0 {
        return base_pad.to_owned();
    }

    let mut prefix = String::from(base_pad);
    prefix.push_str("  ");
    for _ in 0..quote_depth {
        prefix.push_str(DIM);
        prefix.push('│');
        prefix.push_str(RESET);
        prefix.push(' ');
    }
    prefix
}

fn visible_width(text: &str) -> usize {
    let plain = ansi_re().replace_all(text, "");
    UnicodeWidthStr::width(plain.as_ref())
}

/// Return a suffix of `text` whose visible width is `<= budget`, never
/// cutting inside a grapheme cluster (base + variation selector + any
/// following combining marks). When a cluster straddles the budget edge
/// the cluster is dropped too, so the returned suffix is at most one
/// cluster shorter than `budget`, guaranteeing the caller can paint it
/// on a single row without overflow and without an orphaned combining
/// mark at the left edge.
///
/// `text` is assumed to be raw input (no ANSI escapes); the streaming
/// partial buffer satisfies that invariant. If you ever feed pre-styled
/// text in here, you'll need to step over CSI sequences first.
fn tail_by_width(text: &str, budget: usize) -> &str {
    if budget == 0 || text.is_empty() {
        return "";
    }
    let total = visible_width(text);
    if total <= budget {
        return text;
    }
    // Drop grapheme clusters from the left until enough cells are gone.
    // A cluster = one base codepoint + a run of width-0 codepoints
    // (combining marks, VS-15/VS-16, ZWJ). VS can mutate the base's
    // display width (e.g. ⚠ + VS16 = 2 cells), so we measure the cluster
    // slice with `UnicodeWidthStr::width`, same model as
    // `wrap_styled_cell`'s glyph atomizer.
    let target_drop = total - budget;
    let mut dropped = 0usize;
    let mut cursor = 0usize;
    while cursor < text.len() {
        let base_len = match text[cursor..].chars().next() {
            Some(c) => c.len_utf8(),
            None => break,
        };
        let mut cluster_end = cursor + base_len;
        while cluster_end < text.len() {
            let next = match text[cluster_end..].chars().next() {
                Some(c) => c,
                None => break,
            };
            if UnicodeWidthChar::width(next).unwrap_or(0) == 0 {
                cluster_end += next.len_utf8();
            } else {
                break;
            }
        }
        let cw = UnicodeWidthStr::width(&text[cursor..cluster_end]);
        if dropped + cw > target_drop {
            // Cluster straddles the boundary: drop it whole rather than
            // return a suffix wider than `budget`.
            cursor = cluster_end;
            break;
        }
        dropped += cw;
        cursor = cluster_end;
        if dropped >= target_drop {
            break;
        }
    }
    &text[cursor..]
}

fn indent_columns(indent: &str) -> usize {
    let mut total = 0;
    for ch in indent.chars() {
        if ch == '\t' {
            total = ((total / 4) + 1) * 4;
        } else {
            total += 1;
        }
    }
    total
}

fn format_ordered_marker(path: &[String]) -> (String, usize) {
    if path.len() == 1 {
        let marker = format!("{}.", path[0]);
        let styled = format!("{BOLD}{}{RESET}.", path[0]);
        return (styled, marker.len());
    }

    let faded = path[..path.len() - 1].join(".");
    let bright = format!(".{}", path[path.len() - 1]);
    let styled = format!("{DIM}{faded}{RESET}{BOLD}{bright}{RESET}");
    (styled, faded.len() + bright.len())
}

fn align_cell(text: &str, width: usize, alignment: Alignment) -> String {
    let pad = width.saturating_sub(visible_width(text));
    match alignment {
        Alignment::Left => format!("{text}{}", " ".repeat(pad)),
        Alignment::Right => format!("{}{text}", " ".repeat(pad)),
        Alignment::Center => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{}{}", " ".repeat(left), text, " ".repeat(right))
        }
    }
}

/// Return the visible width of the longest whitespace-delimited token
/// inside `text`, ignoring ANSI escapes. Used to derive a column's
/// minimum width for the table-fit allocator: a column wider than
/// this can always wrap without breaking a word in half.
fn longest_token_width(text: &str) -> usize {
    let plain = ansi_re().replace_all(text, "");
    plain
        .split_whitespace()
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0)
}

/// Indices into `widths` sorted descending by width — ties broken by
/// natural index order. Used to pick the columns that should absorb
/// rounding remainder when distributing slack.
fn natural_indices_by_width(widths: &[usize]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..widths.len()).collect();
    idx.sort_by(|a, b| widths[*b].cmp(&widths[*a]).then(a.cmp(b)));
    idx
}

fn headroom_indices_by_size(headroom: &[usize]) -> Vec<usize> {
    natural_indices_by_width(headroom)
}

/// Add `remainder` cells of width to `widths`, one cell per index in
/// `order`, looping if `remainder` exceeds `order.len()`. Always
/// terminates because `order` is non-empty when called.
fn redistribute_remainder(widths: &mut [usize], order: &[usize], mut remainder: usize) {
    if remainder == 0 || order.is_empty() {
        return;
    }
    let mut i = 0;
    while remainder > 0 {
        widths[order[i % order.len()]] += 1;
        remainder -= 1;
        i += 1;
    }
}

/// ANSI-aware soft word wrap. Returns a `Vec` of wrapped lines whose
/// visible width is `<= width`, preserving the original ANSI escape
/// sequences inline. Active SGR styling carries across wrap
/// boundaries: each non-final line ends with `RESET` and the next
/// line is prefixed with the concatenation of every ANSI escape seen
/// since the last `RESET`, so a bold/colored cell that wraps stays
/// bold/colored on every visual line. Words that exceed `width` are
/// hard-broken at character boundaries (zero-width chars stay
/// attached to the preceding cell). Whitespace runs at wrap points
/// are dropped.
///
/// Behavior on edge inputs:
/// - `width == 0` → returns `[""]` (the caller should not allocate
///   zero-width columns, but we don't panic if it does).
/// - empty `text` → returns `[""]`.
/// - `text` already fits on one line → returns `[text]` verbatim.
fn wrap_styled_cell(text: &str, width: usize) -> Vec<String> {
    wrap_styled(text, width, width)
}

/// [`wrap_styled_cell`] with a separate budget for the first row
/// (`first_width`) and for every continuation row (`next_width`). Used by
/// `--wrap`, where the first row of a list item carries the marker and
/// later rows carry an indent of a possibly different width.
fn wrap_styled(text: &str, first_width: usize, next_width: usize) -> Vec<String> {
    if first_width == 0 || next_width == 0 {
        return vec![String::new()];
    }
    if text.is_empty() {
        return vec![String::new()];
    }
    if visible_width(text) <= first_width {
        return vec![text.to_owned()];
    }
    // Budget of the row that is currently being filled. Row 1 uses
    // `first_width`; every later row uses `next_width`.
    let row_width = |rows: usize| if rows <= 1 { first_width } else { next_width };

    // Tokenize: ANSI escapes are zero-width passthroughs; non-ANSI
    // chunks are split into whitespace runs vs non-whitespace
    // ("word") runs. Each Word atom is broken further into
    // (ansi-prefix, visible-glyph) pairs so we can hard-break inside
    // the word while still threading any embedded SGR escapes
    // through.
    enum Atom<'a> {
        Ansi(&'a str),
        Space,
        Word(Vec<WordPiece<'a>>, usize),
    }
    // (ansi escapes that immediately precede this glyph, the glyph
    // itself, glyph visible width).
    struct WordPiece<'a> {
        prefix: String,
        glyph: &'a str,
        width: usize,
    }

    let ansi = ansi_re();

    fn read_word_pieces<'a>(
        text: &'a str,
        start: usize,
        end: usize,
    ) -> (Vec<WordPiece<'a>>, usize) {
        let mut pieces = Vec::new();
        let mut total = 0usize;
        let bytes = text.as_bytes();
        let mut i = start;
        let mut pending_prefix = String::new();
        while i < end {
            if bytes[i] == 0x1b
                && let Some(m) = ansi_re().find_at(text, i)
                && m.start() == i
                && m.end() <= end
            {
                pending_prefix.push_str(&text[m.start()..m.end()]);
                i = m.end();
                continue;
            }
            let ch = text[i..].chars().next().unwrap();
            let mut glyph_end = i + ch.len_utf8();
            // Bundle a following Variation Selector (VS15 U+FE0E forces
            // text presentation, VS16 U+FE0F forces emoji presentation)
            // into the same glyph atom. The selector is zero-width on
            // its own but can change the preceding char's presentation
            // — and therefore its cell width — from 1 to 2 (or vice
            // versa). Without this lookahead, the per-char width here
            // disagrees with the string-level `visible_width` used by
            // `align_cell`, and wrapping packs one extra cell onto a
            // line. Bundling also keeps the base+VS pair from being
            // split across a wrap boundary.
            if glyph_end < end
                && let Some(next) = text[glyph_end..].chars().next()
                && (next == '\u{FE0E}' || next == '\u{FE0F}')
            {
                glyph_end += next.len_utf8();
            }
            // Use string-level width on the bundled slice so the VS's
            // effect on the base codepoint is honored (this is what
            // `UnicodeWidthStr::width` does, and what `visible_width`
            // uses elsewhere).
            let cw = UnicodeWidthStr::width(&text[i..glyph_end]);
            pieces.push(WordPiece {
                prefix: std::mem::take(&mut pending_prefix),
                glyph: &text[i..glyph_end],
                width: cw,
            });
            total += cw;
            i = glyph_end;
        }
        // Trailing ANSI (e.g. a closing `\x1b[0m` right after the last
        // glyph) becomes a zero-width "ghost" piece appended after the
        // last visible glyph, so the closing escape is emitted *after*
        // the glyph it logically closes — not before, which would flip
        // the styling for that glyph.
        if !pending_prefix.is_empty() {
            pieces.push(WordPiece {
                prefix: std::mem::take(&mut pending_prefix),
                glyph: "",
                width: 0,
            });
        }
        (pieces, total)
    }

    let mut atoms: Vec<Atom<'_>> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < text.len() {
        if bytes[i] == 0x1b
            && let Some(m) = ansi.find_at(text, i)
            && m.start() == i
        {
            atoms.push(Atom::Ansi(&text[m.start()..m.end()]));
            i = m.end();
            continue;
        }
        let ch = text[i..].chars().next().expect("non-empty remainder");
        let ch_len = ch.len_utf8();
        if ch.is_whitespace() {
            let mut j = i + ch_len;
            while j < text.len() && bytes[j] != 0x1b {
                let nc = text[j..].chars().next().unwrap();
                if !nc.is_whitespace() {
                    break;
                }
                j += nc.len_utf8();
            }
            atoms.push(Atom::Space);
            i = j;
            continue;
        }
        // Word: read until next whitespace boundary, allowing ANSI
        // escapes inside.
        let start = i;
        let mut j = i + ch_len;
        while j < text.len() {
            if bytes[j] == 0x1b
                && let Some(m) = ansi.find_at(text, j)
                && m.start() == j
            {
                j = m.end();
                continue;
            }
            let nc = text[j..].chars().next().unwrap();
            if nc.is_whitespace() {
                break;
            }
            j += nc.len_utf8();
        }
        let (pieces, w) = read_word_pieces(text, start, j);
        atoms.push(Atom::Word(pieces, w));
        i = j;
    }

    // Track the "currently open" SGR escapes — the concatenation of
    // every ANSI sequence seen since the last full reset
    // (`\x1b[0m` / `\x1b[m`). Re-emitted at the start of every wrap
    // continuation line so styles persist across visual rows.
    let mut active_style = String::new();
    let mut lines: Vec<String> = vec![String::new()];
    let mut cur_w: usize = 0;
    let mut needs_space = false;

    let record_ansi = |active: &mut String, s: &str| {
        if is_full_reset(s) {
            active.clear();
        } else {
            active.push_str(s);
        }
    };

    // Place a single visible glyph onto the current line, wrapping
    // first if it doesn't fit. `piece.prefix` carries any ANSI
    // escapes that came immediately before the glyph and must
    // travel with it.
    fn place_glyph(
        lines: &mut Vec<String>,
        active: &mut String,
        cur_w: &mut usize,
        needs_space: &mut bool,
        piece: &WordPiece<'_>,
        first_width: usize,
        next_width: usize,
    ) {
        let width = if lines.len() <= 1 {
            first_width
        } else {
            next_width
        };
        let prefix = piece.prefix.as_str();
        let glyph = piece.glyph;
        let gw = piece.width;
        let sep = if *cur_w > 0 && *needs_space { 1 } else { 0 };
        if *cur_w + sep + gw > width && *cur_w > 0 {
            // Wrap.
            lines.last_mut().unwrap().push_str(RESET);
            lines.push(active.clone());
            *cur_w = 0;
            *needs_space = false;
        }
        if *cur_w > 0 && *needs_space {
            lines.last_mut().unwrap().push(' ');
            *cur_w += 1;
            *needs_space = false;
        }
        // Track any SGR escapes inside the glyph's prefix.
        if !prefix.is_empty() {
            for m in ansi_re().find_iter(prefix) {
                let esc = &prefix[m.start()..m.end()];
                if is_full_reset(esc) {
                    active.clear();
                } else {
                    active.push_str(esc);
                }
            }
            lines.last_mut().unwrap().push_str(prefix);
        }
        lines.last_mut().unwrap().push_str(glyph);
        *cur_w += gw;
    }

    for atom in &atoms {
        match atom {
            Atom::Ansi(s) => {
                record_ansi(&mut active_style, s);
                lines.last_mut().unwrap().push_str(s);
            }
            Atom::Space => {
                if cur_w > 0 {
                    needs_space = true;
                }
            }
            Atom::Word(pieces, w) => {
                let sep = if cur_w > 0 && needs_space { 1 } else { 0 };
                if cur_w > 0 && cur_w + sep + w > row_width(lines.len()) && *w <= next_width {
                    // Whole word fits on a fresh line — wrap before
                    // placing it (cleaner than mid-word break).
                    lines.last_mut().unwrap().push_str(RESET);
                    lines.push(active_style.clone());
                    cur_w = 0;
                    needs_space = false;
                }
                for piece in pieces {
                    place_glyph(
                        &mut lines,
                        &mut active_style,
                        &mut cur_w,
                        &mut needs_space,
                        piece,
                        first_width,
                        next_width,
                    );
                }
                needs_space = true;
            }
        }
    }
    lines
}

/// True when `s` is an SGR sequence that resets all attributes —
/// i.e. `\x1b[0m`, `\x1b[m`, or `\x1b[00m` and friends. These clear
/// the active-style buffer in [`wrap_styled_cell`].
fn is_full_reset(s: &str) -> bool {
    if let Some(rest) = s.strip_prefix("\x1b[")
        && let Some(body) = rest.strip_suffix('m')
    {
        return body.is_empty()
            || body
                .split(';')
                .all(|p| p.trim_start_matches('0').is_empty());
    }
    false
}

fn stash_placeholder(value: String, placeholders: &mut Vec<String>) -> String {
    let key = format!("\u{0}MDSTREAM{}\u{0}", placeholders.len());
    placeholders.push(value);
    key
}

fn restore_placeholders(mut text: String, placeholders: &[String]) -> String {
    // Iterate highest-index first. Outer stashes (code span, link, image,
    // ...) always carry larger indices than the inner stashes they enclose,
    // because `stash_placeholder` uses `placeholders.len()` at the moment of
    // stashing. Reversing the loop guarantees we expand the outer
    // placeholder first, which injects inner keys back into `text`, and the
    // subsequent inner substitutions then resolve them in the same pass. A
    // forward loop would expand the outer placeholder only after the loop
    // had moved past the inner indices, leaving literal `\u{0}MDSTREAMn\u{0}`
    // markers in the output (visible as `MDSTREAMn` on terminals that drop
    // NUL bytes).
    for (index, value) in placeholders.iter().enumerate().rev() {
        let key = format!("\u{0}MDSTREAM{}\u{0}", index);
        text = text.replace(&key, value);
    }
    text
}

fn render_link(label: &str, dest: &str) -> String {
    // The destination may carry an optional CommonMark title:
    //   /url "title"  |  /url 'title'  |  /url (title)
    // Strip it so only the URL is shown.
    let url = strip_link_title(dest);
    format!(
        "{UNDERLINE}{BRIGHT_BLUE}{label}{FG_DEFAULT}{UNDERLINE_OFF}{DIM} ({url}){FG_DEFAULT}{BOLD_OFF}"
    )
}

/// Drop a trailing link title from a CommonMark link destination, returning
/// just the URL (trimmed). Handles `"..."`, `'...'`, and `(...)` titles.
fn strip_link_title(dest: &str) -> &str {
    let d = dest.trim();
    // Find the first whitespace that separates URL from title.
    if let Some(ws) = d.find(char::is_whitespace) {
        let (url, rest) = d.split_at(ws);
        let rest = rest.trim_start();
        if (rest.starts_with('"') && rest.ends_with('"'))
            || (rest.starts_with('\'') && rest.ends_with('\''))
            || (rest.starts_with('(') && rest.ends_with(')'))
        {
            return url;
        }
    }
    d
}

fn render_image(alt: &str, url: &str) -> String {
    let label = if alt.is_empty() { url } else { alt };
    format!(
        "{DIM}Image:{BOLD_OFF} {BRIGHT_MAGENTA}{label}{FG_DEFAULT}{DIM} ({url}){FG_DEFAULT}{BOLD_OFF}"
    )
}

/// CommonMark-style emphasis parser for `*` and `_` delimiter runs.
///
/// Replaces the old four-regex pipeline (`***`/`**`/`*`) which could not
/// express flanking and ignored `_` entirely. Implements the practical subset
/// of the spec's "process emphasis" algorithm via a node list:
///   - left-flanking: not followed by whitespace, and (not followed by
///     punctuation, or preceded by whitespace/punctuation);
///   - right-flanking is the mirror;
///   - `_` may only open when left-flanking and (not right-flanking or
///     preceded by punctuation) and close under the mirror rule, which keeps
///     `foo_bar_baz` literal;
///   - `**`/`__` => strong, `*`/`_` => emphasis, `***` => both.
///
/// Input has already had code spans, links, images, autolinks and backslash
/// escapes stashed as opaque placeholders, so only emphasis remains.
fn parse_emphasis(text: &str) -> String {
    #[derive(Clone)]
    enum Node {
        // A literal text chunk.
        Text(String),
        // An open ANSI code already committed (from a matched delimiter).
        Ansi(&'static str),
        // A run of delimiter characters not yet matched. `count` may shrink
        // as units are consumed from either end.
        Delim {
            ch: char,
            count: usize,
            can_open: bool,
            can_close: bool,
        },
    }

    fn is_ws(c: Option<char>) -> bool {
        c.is_none_or(|c| c.is_whitespace())
    }
    fn is_punct(c: Option<char>) -> bool {
        c.is_some_and(|c| c.is_ascii_punctuation())
    }

    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut nodes: Vec<Node> = Vec::new();
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if c == '*' || c == '_' {
            let mut j = i;
            while j < n && chars[j] == c {
                j += 1;
            }
            let before = if i == 0 { None } else { Some(chars[i - 1]) };
            let after = if j >= n { None } else { Some(chars[j]) };
            let left = !is_ws(after) && (!is_punct(after) || is_ws(before) || is_punct(before));
            let right = !is_ws(before) && (!is_punct(before) || is_ws(after) || is_punct(after));
            let (can_open, can_close) = if c == '_' {
                (
                    left && (!right || is_punct(before)),
                    right && (!left || is_punct(after)),
                )
            } else {
                (left, right)
            };
            nodes.push(Node::Delim {
                ch: c,
                count: j - i,
                can_open,
                can_close,
            });
            i = j;
        } else {
            if let Some(Node::Text(s)) = nodes.last_mut() {
                s.push(c);
            } else {
                nodes.push(Node::Text(c.to_string()));
            }
            i += 1;
        }
    }

    // Process: scan left to right for a closer; match to the nearest opener of
    // the same char to its left. Wrap the nodes between them with ANSI codes.
    let mut close_idx = 0;
    while close_idx < nodes.len() {
        let (cch, cclose, ccount) = match &nodes[close_idx] {
            Node::Delim {
                ch,
                can_close,
                count,
                ..
            } if *can_close && *count > 0 => (*ch, true, *count),
            _ => {
                close_idx += 1;
                continue;
            }
        };
        let _ = cclose;
        let _ = ccount;
        // find nearest opener to the left
        let mut open_idx = None;
        let mut k = close_idx;
        while k > 0 {
            k -= 1;
            if let Node::Delim {
                ch,
                can_open,
                count,
                ..
            } = &nodes[k]
                && *ch == cch
                && *can_open
                && *count > 0
            {
                open_idx = Some(k);
                break;
            }
        }
        let Some(oi) = open_idx else {
            close_idx += 1;
            continue;
        };
        // Determine how many to consume: strong (2) if both have >=2, else 1.
        let ocount = if let Node::Delim { count, .. } = &nodes[oi] {
            *count
        } else {
            0
        };
        let cnt2 = if let Node::Delim { count, .. } = &nodes[close_idx] {
            *count
        } else {
            0
        };
        let take = if ocount >= 2 && cnt2 >= 2 { 2 } else { 1 };
        let (on, off): (&'static str, &'static str) = if take == 2 {
            (BOLD, BOLD_OFF)
        } else {
            (ITALIC, ITALIC_OFF)
        };

        // Decrement counts (consume from inner edges).
        if let Node::Delim { count, .. } = &mut nodes[oi] {
            *count -= take;
        }
        if let Node::Delim { count, .. } = &mut nodes[close_idx] {
            *count -= take;
        }
        // Insert ANSI off just before the closer, ANSI on just after the opener.
        nodes.insert(close_idx, Node::Ansi(off));
        nodes.insert(oi + 1, Node::Ansi(on));
        // After two inserts, indices shifted; restart scan from the opener so
        // nested pairs inside are processed. Keep close scanning position
        // roughly where it was.
        close_idx = oi + 1;
    }

    // Render: leftover Delim nodes become their literal characters.
    let mut out = String::new();
    for node in nodes {
        match node {
            Node::Text(s) => out.push_str(&s),
            Node::Ansi(a) => out.push_str(a),
            Node::Delim { ch, count, .. } => {
                for _ in 0..count {
                    out.push(ch);
                }
            }
        }
    }
    out
}

/// A small but useful slice of the HTML5 named-entity table. Not exhaustive
/// (the full table is ~2000 entries); covers the entities that actually show
/// up in prose and LLM output.
fn named_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00A0}",
        "copy" => "\u{00A9}",
        "reg" => "\u{00AE}",
        "trade" => "\u{2122}",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "hellip" => "\u{2026}",
        "deg" => "\u{00B0}",
        "plusmn" => "\u{00B1}",
        "times" => "\u{00D7}",
        "divide" => "\u{00F7}",
        "frac12" => "\u{00BD}",
        "frac14" => "\u{00BC}",
        "frac34" => "\u{00BE}",
        "laquo" => "\u{00AB}",
        "raquo" => "\u{00BB}",
        "ldquo" => "\u{201C}",
        "rdquo" => "\u{201D}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "bull" => "\u{2022}",
        "middot" => "\u{00B7}",
        "euro" => "\u{20AC}",
        "pound" => "\u{00A3}",
        "cent" => "\u{00A2}",
        "yen" => "\u{00A5}",
        "sect" => "\u{00A7}",
        "para" => "\u{00B6}",
        "dagger" => "\u{2020}",
        "Dagger" => "\u{2021}",
        "larr" => "\u{2190}",
        "rarr" => "\u{2192}",
        "uarr" => "\u{2191}",
        "darr" => "\u{2193}",
        "harr" => "\u{2194}",
        "infin" => "\u{221E}",
        "ne" => "\u{2260}",
        "le" => "\u{2264}",
        "ge" => "\u{2265}",
        "alpha" => "\u{03B1}",
        "beta" => "\u{03B2}",
        "gamma" => "\u{03B3}",
        "delta" => "\u{03B4}",
        "pi" => "\u{03C0}",
        "sigma" => "\u{03C3}",
        "mu" => "\u{03BC}",
        "auml" => "\u{00E4}",
        "ouml" => "\u{00F6}",
        "uuml" => "\u{00FC}",
        "szlig" => "\u{00DF}",
        "eacute" => "\u{00E9}",
        "egrave" => "\u{00E8}",
        "ccedil" => "\u{00E7}",
        "ntilde" => "\u{00F1}",
        _ => return None,
    })
}

/// Decode HTML entities: numeric decimal (`&#NN;`), numeric hex (`&#xNN;`),
/// and the named entities in [`named_entity`]. Unknown entities are left
/// verbatim (CommonMark §6.2 keeps unrecognized `&...;` literal).
fn decode_basic_html_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let bytes: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '&'
            && let Some(semi_rel) = bytes[i + 1..].iter().position(|&c| c == ';')
        {
            let semi = i + 1 + semi_rel;
            let body: String = bytes[i + 1..semi].iter().collect();
            let decoded = if let Some(rest) = body.strip_prefix('#') {
                let cp = if let Some(hex) = rest.strip_prefix(['x', 'X']) {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    rest.parse::<u32>().ok()
                };
                cp.filter(|&c| c != 0)
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
            } else {
                named_entity(&body).map(|s| s.to_owned())
            };
            if let Some(s) = decoded {
                out.push_str(&s);
                i = semi + 1;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn apply_escapes(text: &str, placeholders: &mut Vec<String>) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.peek().copied()
            && next.is_ascii_punctuation()
        {
            chars.next();
            out.push_str(&stash_placeholder(next.to_string(), placeholders));
            continue;
        }
        out.push(ch);
    }
    out
}

fn format_inline(text: &str, inline_code_color: PaletteColor) -> String {
    let mut placeholders = Vec::<String>::new();
    let decoded = decode_basic_html_entities(text);
    let mut current = apply_escapes(&decoded, &mut placeholders);

    current = code_span_re()
        .replace_all(&current, |captures: &regex::Captures| {
            stash_placeholder(
                format!(
                    "{BOLD}{}{}{FG_DEFAULT}{BOLD_OFF}",
                    inline_code_color.ansi_escape(),
                    captures.get(1).map(|m| m.as_str()).unwrap_or_default()
                ),
                &mut placeholders,
            )
        })
        .into_owned();
    current = image_re()
        .replace_all(&current, |captures: &regex::Captures| {
            stash_placeholder(
                render_image(
                    captures.get(1).map(|m| m.as_str()).unwrap_or_default(),
                    captures.get(2).map(|m| m.as_str()).unwrap_or_default(),
                ),
                &mut placeholders,
            )
        })
        .into_owned();
    current = link_re()
        .replace_all(&current, |captures: &regex::Captures| {
            stash_placeholder(
                render_link(
                    captures.get(1).map(|m| m.as_str()).unwrap_or_default(),
                    captures.get(2).map(|m| m.as_str()).unwrap_or_default(),
                ),
                &mut placeholders,
            )
        })
        .into_owned();
    current = autolink_re()
        .replace_all(&current, |captures: &regex::Captures| {
            stash_placeholder(
                format!(
                    "{UNDERLINE}{BRIGHT_BLUE}{}{FG_DEFAULT}{UNDERLINE_OFF}",
                    captures.get(1).map(|m| m.as_str()).unwrap_or_default()
                ),
                &mut placeholders,
            )
        })
        .into_owned();
    // Manual walk so we can mirror Python's `(?<![\w/])` lookbehind on
    // `_BARE_URL_RE` (mdstream.py:149). The `regex` crate cannot express
    // lookbehind, so we inspect the preceding ASCII byte and skip the match
    // when it would glue the URL onto a word character or path segment.
    current = {
        let mut result = String::new();
        let mut last = 0;
        for mat in bare_url_re().find_iter(&current) {
            let start = mat.start();
            if start > 0 {
                let prev = current.as_bytes()[start - 1];
                if prev == b'/' || prev == b'_' || prev.is_ascii_alphanumeric() {
                    continue;
                }
            }
            result.push_str(&current[last..start]);
            result.push_str(&stash_placeholder(
                format!(
                    "{UNDERLINE}{BRIGHT_BLUE}{}{FG_DEFAULT}{UNDERLINE_OFF}",
                    mat.as_str()
                ),
                &mut placeholders,
            ));
            last = mat.end();
        }
        result.push_str(&current[last..]);
        result
    };
    current = strike_re()
        .replace_all(&current, format!("{STRIKETHROUGH}$1{STRIKETHROUGH_OFF}"))
        .into_owned();
    // Emphasis (`*`/`_`) via a flanking-aware delimiter parser. Runs AFTER
    // code spans/links/images/escapes have been stashed as placeholders and
    // after strikethrough, so only `*`/`_` runs remain to interpret.
    current = parse_emphasis(&current);

    restore_placeholders(current, &placeholders)
}

pub struct StreamingMarkdownRenderer {
    pub partial: String,
    pad: String,
    previous_was_blank: bool,
    in_code_block: bool,
    code_lang: String,
    /// The fence character (`` ` `` or `~`) that opened the active code
    /// block, and how many of them. A closer must use the SAME character
    /// and be at least this long (CommonMark 0.31.2 §4.5).
    code_fence_char: char,
    code_fence_len: usize,
    code_quote_depth: usize,
    code_prefix: String,
    code_line_num: usize,
    show_lineno: bool,
    code_theme: CodeTheme,
    inline_code_color: PaletteColor,
    show_code_background: bool,
    code_highlighter: Option<HighlightLines<'static>>,
    pending_table_header: Option<String>,
    table_lines: Vec<String>,
    table_alignments: Vec<Alignment>,
    list_indent_stack: Vec<usize>,
    list_level_meta: Vec<ListLevelMeta>,
    active_list_context: Option<ListContext>,
    show_list_guides: bool,
    /// When `true`, [`render_table`] sizes each table to the live
    /// terminal width (via [`detect_table_fit_width`]) instead of the
    /// content-only widths used by default. Soft word-wrapping inside
    /// cells keeps the grid aligned. When the live width can't be
    /// determined (no TTY, no `COLUMNS`, terminal query failed,
    /// reported width <= 0) the renderer silently falls back to the
    /// content-only path so piped output still produces a clean table.
    table_fit: bool,
    /// Signed offset added to the detected terminal width when
    /// computing the table's target width. Negative values shrink the
    /// table (typical use: leave a right-side gutter); positive values
    /// expand it past 100% (rarely useful, but symmetric). Has no
    /// effect when `table_fit` is `false`.
    table_width_offset: i32,
    /// `--wrap` mode. `None` means no wrapping (the default).
    wrap: Option<WrapMode>,
    /// Signed offset added to the detected terminal width in
    /// [`WrapMode::Auto`]. Ignored in [`WrapMode::Fixed`].
    wrap_width_offset: i32,
    term_width_override: Option<usize>,
    /// Number of fully-wrapped rows the current partial occupies ABOVE the
    /// cursor's current row. Total visual rows for the partial =
    /// `partial_rows + 1`. Reset to 0 whenever `partial` is cleared, when a
    /// `render_line` flush returns the cursor to col 0 of a fresh row, or
    /// after `erase_partial` rewinds to the start of the partial.
    partial_rows: usize,
    /// Visual column the terminal cursor currently sits at within the
    /// bottom row of the partial. Tracked using the terminal width that
    /// was live at the moment each character of `partial` (and its
    /// preceding `pad`) was emitted, so the count is robust against
    /// mid-stream resizes — `term_width()` may report a different value
    /// at erase time than it did at emit time, but we already accounted
    /// for the wraps that actually happened on the user's terminal.
    partial_col: usize,
    /// `true` once the current partial has been drawn as a tail-window
    /// (dim leading `…` + rightmost `budget - 1` cells) because the
    /// full buffer no longer fit on a single row. While set, every
    /// subsequent byte of this partial triggers a full erase + repaint
    /// so the window slides left in lock-step with the producer. Reset
    /// to `false` on each newline flush and on `finish`, i.e. once the
    /// partial is committed, the next partial starts fresh in the
    /// zero-overhead append-only path.
    partial_overflowed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Alignment {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug)]
enum ListKind {
    Unordered,
    Ordered,
    Task,
}

#[derive(Clone, Debug)]
struct ListLevelMeta {
    kind: ListKind,
    path: Vec<String>,
}

#[derive(Clone, Debug)]
struct ListContext {
    source_indent_width: usize,
    continuation_prefix: String,
}

impl StreamingMarkdownRenderer {
    pub fn new(padding: usize, show_lineno: bool, show_list_guides: bool) -> Self {
        Self::with_code_theme(
            padding,
            show_lineno,
            show_list_guides,
            DEFAULT_CODE_THEME,
            DEFAULT_SHOW_CODE_BACKGROUND,
        )
    }

    pub fn with_code_theme(
        padding: usize,
        show_lineno: bool,
        show_list_guides: bool,
        code_theme: CodeTheme,
        show_code_background: bool,
    ) -> Self {
        Self::with_code_theme_and_inline_code_color(
            padding,
            show_lineno,
            show_list_guides,
            code_theme,
            show_code_background,
            DEFAULT_INLINE_CODE_COLOR,
        )
    }

    pub fn with_code_theme_and_inline_code_color(
        padding: usize,
        show_lineno: bool,
        show_list_guides: bool,
        code_theme: CodeTheme,
        show_code_background: bool,
        inline_code_color: PaletteColor,
    ) -> Self {
        Self {
            partial: String::new(),
            pad: " ".repeat(padding),
            previous_was_blank: true,
            in_code_block: false,
            code_lang: String::new(),
            code_fence_char: '`',
            code_fence_len: 0,
            code_quote_depth: 0,
            code_prefix: String::new(),
            code_line_num: 0,
            show_lineno,
            code_theme,
            inline_code_color,
            show_code_background,
            code_highlighter: None,
            pending_table_header: None,
            table_lines: Vec::new(),
            table_alignments: Vec::new(),
            list_indent_stack: Vec::new(),
            list_level_meta: Vec::new(),
            active_list_context: None,
            show_list_guides,
            table_fit: false,
            table_width_offset: 0,
            wrap: None,
            wrap_width_offset: 0,
            term_width_override: None,
            partial_rows: 0,
            partial_col: 0,
            partial_overflowed: false,
        }
    }

    pub fn from_env() -> Self {
        let padding = std::env::var("MDSTREAM_PADDING")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let show_lineno = std::env::var("MDSTREAM_NO_LINENO").is_err();
        let show_list_guides = std::env::var("MDSTREAM_NO_LIST_GUIDES").is_err();
        let code_theme = std::env::var("MDSTREAM_THEME")
            .ok()
            .and_then(|value| CodeTheme::parse(&value).ok())
            .unwrap_or(DEFAULT_CODE_THEME);
        let inline_code_color = std::env::var("MDSTREAM_INLINE_CODE_COLOR")
            .ok()
            .and_then(|value| PaletteColor::parse(&value).ok())
            .unwrap_or(DEFAULT_INLINE_CODE_COLOR);
        let show_code_background = std::env::var("MDSTREAM_CODE_BACKGROUND")
            .ok()
            .map(|_| true)
            .unwrap_or_else(|| {
                std::env::var("MDSTREAM_NO_CODE_BACKGROUND")
                    .ok()
                    .map(|_| false)
                    .unwrap_or(DEFAULT_SHOW_CODE_BACKGROUND)
            });
        let mut renderer = Self::with_code_theme_and_inline_code_color(
            padding,
            show_lineno,
            show_list_guides,
            code_theme,
            show_code_background,
            inline_code_color,
        );
        if std::env::var("MDSTREAM_TABLE_FIT").is_ok() {
            renderer.table_fit = true;
        }
        if let Some(offset) = std::env::var("MDSTREAM_TABLE_WIDTH_OFFSET")
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
        {
            renderer.table_width_offset = offset;
        }
        if let Some(mode) = std::env::var("MDSTREAM_WRAP")
            .ok()
            .and_then(|s| s.parse::<WrapMode>().ok())
        {
            renderer.wrap = Some(mode);
        }
        if let Some(offset) = std::env::var("MDSTREAM_WRAP_WIDTH_OFFSET")
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
        {
            renderer.wrap_width_offset = offset;
        }
        renderer
    }

    /// Enable or disable terminal-width-aware table rendering. When
    /// enabled, [`render_table`] expands every table to fill the live
    /// terminal width (modulo `table_width_offset`) and soft-wraps cell
    /// content so column dividers stay aligned. Auto-disables on a
    /// per-table basis when no live width can be detected.
    pub fn set_table_fit(&mut self, enabled: bool) {
        self.table_fit = enabled;
    }

    /// Adjust the target table width by a signed cell count. `-N`
    /// leaves an `N`-cell gutter on the right of the table; `+N`
    /// over-expands the table past the detected width (useful only in
    /// edge cases). Has no effect unless `table_fit` is enabled.
    pub fn set_table_width_offset(&mut self, offset: i32) {
        self.table_width_offset = offset;
    }

    /// Set the `--wrap` mode. `None` turns wrapping off (the default).
    /// [`WrapMode::Auto`] wraps at the live terminal width plus the wrap
    /// offset. [`WrapMode::Fixed`] wraps at exactly that width and does
    /// not read the terminal.
    pub fn set_wrap(&mut self, mode: Option<WrapMode>) {
        self.wrap = mode;
    }

    /// Cells to add (+) or remove (-) from the terminal width in
    /// [`WrapMode::Auto`]. Has no effect in [`WrapMode::Fixed`].
    pub fn set_wrap_width_offset(&mut self, offset: i32) {
        self.wrap_width_offset = offset;
    }

    /// The maximum row width for wrapped text, prefix included. `None`
    /// means "do not wrap": wrapping is off, or auto mode found no live
    /// width, or the offset leaves no width.
    fn wrap_width(&self) -> Option<usize> {
        match self.wrap? {
            WrapMode::Fixed(cols) => Some(cols),
            WrapMode::Auto => {
                let cols = self.detect_live_columns()? as i64;
                let target = cols + i64::from(self.wrap_width_offset);
                (target > 0).then_some(target as usize)
            }
        }
    }

    /// Render `first_prefix + body` as one or more rows. When wrapping is
    /// on and the body does not fit, break it at spaces with
    /// [`wrap_styled`] and start each continuation row with
    /// `next_prefix`. Otherwise return the unwrapped row, byte-identical
    /// to the output without `--wrap`.
    fn wrap_with_prefix(&self, first_prefix: &str, next_prefix: &str, body: &str) -> String {
        let unwrapped = || format!("{first_prefix}{body}\n");
        let Some(width) = self.wrap_width() else {
            return unwrapped();
        };
        let (Some(first_budget), Some(next_budget)) = (
            width.checked_sub(visible_width(first_prefix)),
            width.checked_sub(visible_width(next_prefix)),
        ) else {
            return unwrapped();
        };
        if first_budget < WRAP_MIN_BUDGET || next_budget < WRAP_MIN_BUDGET {
            return unwrapped();
        }
        if visible_width(body) <= first_budget {
            return unwrapped();
        }
        let mut out = String::new();
        for (idx, row) in wrap_styled(body, first_budget, next_budget)
            .iter()
            .enumerate()
        {
            out.push_str(if idx == 0 { first_prefix } else { next_prefix });
            out.push_str(row);
            out.push('\n');
        }
        out
    }

    pub fn render_line(&mut self, line: &str) -> String {
        let mut raw = line.trim_end_matches('\n');
        if self.code_quote_depth > 0 {
            // Extra markers belong to the code, not to a deeper quote.
            let (depth, inner) = split_blockquote_up_to(raw, self.code_quote_depth);
            if depth == self.code_quote_depth {
                raw = inner;
            } else {
                self.end_code_block();
            }
        }
        // Outside code blocks, trailing whitespace is insignificant and a
        // trailing hard-break backslash (CommonMark 6.7) is dropped: mdstream
        // already emits each source line on its own terminal row, so the break
        // is implicit. Inside code blocks trailing whitespace is content and
        // must be preserved, so only strip on the non-code path.
        let stripped: &str = if self.in_code_block {
            raw
        } else {
            let t = raw.trim_end();
            // A single trailing '\' on an otherwise-stripped line is a hard
            // line break marker; drop it. (Two backslashes => the last is a
            // literal escaped backslash, leave to inline escaping.)
            if t.ends_with('\\') && !t.ends_with("\\\\") {
                &t[..t.len() - 1]
            } else {
                t
            }
        };
        let ignored_html = !self.in_code_block && ignored_html_wrapper_tag(stripped);
        let rendered = if ignored_html {
            self.clear_list_state();
            self.flush_buffered_table()
        } else if self.in_code_block {
            self.render_code_line(stripped)
        } else {
            self.render_noncode_line(stripped)
        };
        self.previous_was_blank = stripped.is_empty() || ignored_html;
        rendered
    }

    /// Commit the current partial as a finished line, terminating the row.
    ///
    /// `source_line` is the full logical line to render: the partial buffer
    /// plus any bytes that arrived on the same chunk ahead of the newline.
    /// `drawn_matches_source` is true when what is currently on screen (the
    /// raw partial) is the *entire* content being committed, i.e. no extra
    /// bytes arrived with the newline. It is the caller's promise that the
    /// on-screen tail row is exactly `pad + self.partial`.
    ///
    /// # The duplicate-line fix
    ///
    /// While streaming, `append_partial_bytes` draws the partial row as raw,
    /// unstyled bytes (`pad + partial`). At commit the renderer normally
    /// erases that row with `\r\x1b[K` and re-emits the *styled* render. For
    /// plain prose the styled render is byte-identical to what is already on
    /// screen, so the erase+reprint is pure churn: a bare terminal hides it
    /// via the in-place erase, but a host that tracks the cursor itself (an
    /// inline-redraw compositor pinning a live area below the stream) has no
    /// way to know the `\r\x1b[K` cancelled the first copy, and renders the
    /// line twice. That is the "response duplicated in scrollback" bug seen
    /// with reasoning models whose final content block carries no trailing
    /// newline (so `finish()` — not a `\n` — triggers the commit).
    ///
    /// When the styled render (minus its trailing newline) equals the raw
    /// bytes already on screen, the row is already final: emit a bare `\n`
    /// and skip the erase + reprint entirely. Nothing on screen changes
    /// except the cursor moving to the next row, so no downstream host can
    /// mis-handle a redraw that never happened. Any line that actually
    /// changes under styling (bold, code spans, links, headings, trailing
    /// whitespace, leading-space stripping, tables, …) fails the equality
    /// check and takes the unchanged erase + reprint path.
    fn commit_partial_line<W: Write>(
        &mut self,
        source_line: &str,
        drawn_matches_source: bool,
        out: &mut W,
    ) -> Result<()> {
        // Render once; `render_line` mutates block state (previous_was_blank,
        // list/table context) so it must run exactly once per committed line.
        let styled = self.render_line(&format!("{source_line}\n"));

        // Fast path is only sound when the on-screen tail row is a faithful,
        // append-only copy of the whole committed line: not projected through
        // the overflow tail-window, still a single row, and carrying no extra
        // same-chunk bytes the screen hasn't seen.
        if drawn_matches_source && !self.partial_overflowed && self.partial_rows == 0 {
            let on_screen = format!("{}{}", self.pad, self.partial);
            if styled.strip_suffix('\n') == Some(on_screen.as_str()) {
                self.partial.clear();
                self.partial_rows = 0;
                self.partial_col = 0;
                self.partial_overflowed = false;
                writeln!(out)?;
                return Ok(());
            }
        }

        self.erase_partial(out)?;
        self.partial.clear();
        self.partial_rows = 0;
        self.partial_col = 0;
        self.partial_overflowed = false;
        write!(out, "{styled}")?;
        Ok(())
    }

    pub fn write_chunk<W: Write>(&mut self, chunk: &str, out: &mut W) -> Result<()> {
        let parts: Vec<&str> = chunk.split('\n').collect();
        if parts.len() == 1 {
            let new_bytes = parts[0];
            let already_drawn = !self.partial.is_empty();
            let budget = self.live_budget();
            let prospective = visible_width(&self.partial) + visible_width(new_bytes);
            // Fast path: while the partial still fits the live row, just
            // append new bytes, same byte sequence as pre-tail-window
            // behavior, no flicker. Slow path: switch to the dim-`…` +
            // tail-window once we'd otherwise wrap, and stay there until
            // the next newline flush resets us.
            if !self.partial_overflowed && prospective <= budget {
                self.partial.push_str(new_bytes);
                return self.append_partial_bytes(new_bytes, already_drawn, out);
            }
            self.partial.push_str(new_bytes);
            return self.redraw_partial_overflow(out);
        }

        let first_complete = format!("{}{}", self.partial, parts[0]);
        // The on-screen tail row is `pad + partial`; the committed line adds
        // `parts[0]`. Only when `parts[0]` is empty do the two coincide and
        // the skip-the-reprint fast path become eligible.
        self.commit_partial_line(&first_complete, parts[0].is_empty(), out)?;

        for part in &parts[1..parts.len() - 1] {
            write!(out, "{}", self.render_line(&((*part).to_owned() + "\n")))?;
        }

        self.partial = parts[parts.len() - 1].to_owned();
        if !self.partial.is_empty() {
            // Route the new partial through the same fast/slow decision
            // used for incoming chunks. If the leftover tail of a multi-
            // line chunk is already too wide, render it as a tail-window
            // straight away instead of wrapping it and then having to
            // fix up on the next token.
            let budget = self.live_budget();
            if visible_width(&self.partial) <= budget {
                let bytes = self.partial.clone();
                self.append_partial_bytes(&bytes, false, out)?;
            } else {
                self.redraw_partial_overflow(out)?;
            }
        }
        Ok(())
    }

    pub fn finish<W: Write>(&mut self, out: &mut W) -> Result<()> {
        if !self.partial.is_empty() {
            // EOF commit of the trailing partial. The on-screen tail row is
            // exactly `pad + partial` (no extra same-chunk bytes here), so the
            // duplicate-skip fast path in commit_partial_line is eligible when
            // the styled render is byte-identical (plain prose with no
            // trailing newline). This is the exact path the "duplicated
            // greeting" bug came in on.
            let source = self.partial.clone();
            self.commit_partial_line(&source, true, out)?;
        }
        let buffered = self.flush_buffered_table();
        if !buffered.is_empty() {
            write!(out, "{buffered}")?;
        }
        Ok(())
    }

    pub fn run_reader<R: Read, W: Write>(&mut self, input: &mut R, out: &mut W) -> Result<()> {
        let mut pending = Vec::<u8>::new();
        let mut chunk = [0_u8; 4096];

        writeln!(out)?;
        out.flush()?;

        loop {
            let read = input.read(&mut chunk)?;
            if read == 0 {
                break;
            }

            pending.extend_from_slice(&chunk[..read]);

            loop {
                match std::str::from_utf8(&pending) {
                    Ok(text) => {
                        self.write_chunk(text, out)?;
                        pending.clear();
                        break;
                    }
                    Err(error) if error.valid_up_to() > 0 => {
                        let valid = error.valid_up_to();
                        let text = std::str::from_utf8(&pending[..valid])?;
                        self.write_chunk(text, out)?;
                        pending.drain(..valid);
                        if error.error_len().is_none() {
                            break;
                        }
                    }
                    Err(error) if error.error_len().is_none() => break,
                    Err(error) => return Err(error.into()),
                }
            }

            out.flush()?;
        }

        self.finish(out)?;
        out.flush()?;
        Ok(())
    }

    fn clear_list_state(&mut self) {
        self.list_indent_stack.clear();
        self.list_level_meta.clear();
        self.active_list_context = None;
    }

    fn list_depth(&mut self, indent: &str) -> (usize, usize) {
        let width = indent_columns(indent);
        if self.list_indent_stack.is_empty() {
            self.list_indent_stack.push(width);
            return (0, width);
        }

        while self.list_indent_stack.len() > 1 && width < *self.list_indent_stack.last().unwrap() {
            self.list_indent_stack.pop();
        }

        if width < self.list_indent_stack[0] {
            self.list_indent_stack = vec![width];
            return (0, width);
        }

        if width > *self.list_indent_stack.last().unwrap() {
            self.list_indent_stack.push(width);
        }

        (self.list_indent_stack.len().saturating_sub(1).max(0), width)
    }

    fn list_level_prefix(&self, depth: usize) -> String {
        if depth == 0 || !self.show_list_guides {
            return "  ".repeat(depth + 1);
        }
        let guides: String = (0..depth).map(|_| format!("{DIM}│{RESET} ")).collect();
        format!("  {guides}")
    }

    fn set_list_context(
        &mut self,
        rendered_prefix: &str,
        source_indent_width: usize,
        marker_width: usize,
    ) {
        self.active_list_context = Some(ListContext {
            source_indent_width,
            continuation_prefix: format!("{}{}", rendered_prefix, " ".repeat(marker_width + 1)),
        });
    }

    fn remember_list_level(&mut self, depth: usize, kind: ListKind, path: Vec<String>) {
        self.list_level_meta.truncate(depth);
        self.list_level_meta.push(ListLevelMeta { kind, path });
    }

    fn ordered_path(&self, depth: usize, marker: &str) -> Vec<String> {
        let parts: Vec<String> = marker
            .split('.')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned())
            .collect();
        if parts.len() > 1 {
            return parts;
        }

        if depth > 0
            && depth <= self.list_level_meta.len()
            && matches!(self.list_level_meta[depth - 1].kind, ListKind::Ordered)
        {
            let mut parent_path = self.list_level_meta[depth - 1].path.clone();
            parent_path.push(parts[0].clone());
            return parent_path;
        }

        parts
    }

    fn render_list_item(
        &mut self,
        prefix: &str,
        indent: &str,
        marker: &str,
        body: &str,
        kind: ListKind,
    ) -> String {
        let (depth, source_indent_width) = self.list_depth(indent);
        let rendered_prefix = format!("{prefix}{}", self.list_level_prefix(depth));

        let (marker_text, marker_width) = match &kind {
            ListKind::Unordered => {
                let bullet = LIST_BULLETS[depth % LIST_BULLETS.len()];
                self.remember_list_level(depth, ListKind::Unordered, Vec::new());
                (bullet.to_owned(), bullet.width())
            }
            ListKind::Ordered => {
                let path = self.ordered_path(depth, marker);
                let (text, width) = format_ordered_marker(&path);
                self.remember_list_level(depth, ListKind::Ordered, path);
                (text, width)
            }
            ListKind::Task => {
                self.remember_list_level(depth, ListKind::Task, Vec::new());
                (marker.to_owned(), visible_width(marker))
            }
        };

        self.set_list_context(&rendered_prefix, source_indent_width, marker_width);
        let rendered_body = format_inline(body, self.inline_code_color);
        let first_prefix = format!("{rendered_prefix}{marker_text} ");
        let next_prefix = format!("{rendered_prefix}{}", " ".repeat(marker_width + 1));
        self.wrap_with_prefix(&first_prefix, &next_prefix, &rendered_body)
    }

    fn render_list_continuation(&self, prefix: &str, text: &str) -> Option<String> {
        let ctx = self.active_list_context.as_ref()?;
        if text.trim().is_empty() {
            return None;
        }

        let trimmed = text.trim_start();
        if trimmed.len() == text.len() {
            return None;
        }
        let leading: &str = &text[..text.len() - trimmed.len()];
        let indent_width = indent_columns(leading);
        if indent_width <= ctx.source_indent_width {
            return None;
        }

        let _ = prefix; // continuation_prefix already includes the full prefix
        let body = format_inline(trimmed, self.inline_code_color);
        Some(self.wrap_with_prefix(&ctx.continuation_prefix, &ctx.continuation_prefix, &body))
    }

    fn render_noncode_line(&mut self, stripped: &str) -> String {
        if !self.table_lines.is_empty() {
            return self.render_after_active_table(stripped);
        }

        if self.pending_table_header.is_some() {
            return self.render_after_table_candidate(stripped);
        }

        self.render_noncode_line_without_table(stripped)
    }

    fn render_noncode_line_without_table(&mut self, stripped: &str) -> String {
        let (depth, inner) = split_blockquote(stripped);
        if let Some((indent, ch, len, info)) = parse_fence(inner)
            && is_fence_opener(indent, ch, &info)
        {
            self.clear_list_state();
            self.code_quote_depth = depth;
            self.code_prefix = block_prefix(&self.pad, depth);
            return self.open_code_fence(ch, len, &info);
        }

        if looks_like_table_row(stripped) {
            self.clear_list_state();
            self.pending_table_header = Some(stripped.to_owned());
            return String::new();
        }

        self.render_structured_line(stripped)
    }

    fn render_after_table_candidate(&mut self, stripped: &str) -> String {
        let alignments = parse_table_separator(stripped);
        let header_cells = self
            .pending_table_header
            .as_deref()
            .and_then(split_table_row);

        if let (Some(alignments), Some(header_cells)) = (alignments, header_cells)
            && alignments.len() == header_cells.len()
        {
            self.table_lines = vec![
                self.pending_table_header.take().unwrap(),
                stripped.to_owned(),
            ];
            self.table_alignments = alignments;
            return String::new();
        }

        let pending = self.flush_buffered_table();
        let current = self.render_noncode_line(stripped);
        format!("{pending}{current}")
    }

    fn render_after_active_table(&mut self, stripped: &str) -> String {
        // GFM: rows whose cell count differs from the header are still
        // valid — missing cells are filled blank, extras are dropped.
        // The strict `row.len() == header.len()` guard we used to apply
        // here would bail out of the table on the first mismatched row,
        // and because no fresh `|---|` separator follows, every later
        // row would render as raw markdown via `render_structured_line`.
        // See `tables.rs::ragged_rows_keep_table_open` for the
        // regression test.
        let row_cells = split_table_row(stripped);
        let header_cells = self
            .table_lines
            .first()
            .and_then(|line| split_table_row(line));

        if let (Some(_), Some(_)) = (row_cells, header_cells)
            && parse_table_separator(stripped).is_none()
        {
            self.table_lines.push(stripped.to_owned());
            return String::new();
        }

        let table = self.flush_buffered_table();
        let current = self.render_noncode_line(stripped);
        format!("{table}{current}")
    }

    fn open_code_fence(&mut self, ch: char, len: usize, info: &str) -> String {
        self.code_lang = info
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned();
        self.in_code_block = true;
        self.code_fence_char = ch;
        self.code_fence_len = len;
        self.code_line_num = 0;
        self.code_highlighter = Some(Self::make_code_highlighter(
            &self.code_lang,
            self.code_theme,
        ));

        if self.code_lang.is_empty() {
            return format!(
                "{}{}{}{}\n",
                self.code_prefix,
                DIM,
                "─".repeat(CODE_FRAME_WIDTH),
                RESET
            );
        }

        let color = lang_color(&self.code_lang.to_lowercase());
        let label = format!("{RESET} {color}{BOLD}{}{RESET} ", self.code_lang);
        let tail = 38usize
            .saturating_sub(self.code_lang.chars().count() + 2)
            .max(1);
        format!(
            "{}{}──{}{}{}{}\n",
            self.code_prefix,
            DIM,
            label,
            DIM,
            "─".repeat(tail),
            RESET
        )
    }

    fn end_code_block(&mut self) {
        self.in_code_block = false;
        self.code_quote_depth = 0;
        self.code_lang.clear();
        self.code_fence_len = 0;
        self.code_line_num = 0;
        self.code_highlighter = None;
    }

    fn close_code_fence(&mut self) -> String {
        self.end_code_block();
        format!(
            "{}{}{}{}\n",
            self.code_prefix,
            DIM,
            "─".repeat(CODE_FRAME_WIDTH),
            RESET
        )
    }

    /// Is `stripped` a valid CLOSER for the currently-open fence? Must be the
    /// same fence char, at least as long, indented <=3, and carry no trailing
    /// non-whitespace text (CommonMark §4.5).
    fn is_fence_closer(&self, stripped: &str) -> bool {
        match parse_fence(stripped) {
            Some((indent, ch, len, info)) => {
                indent <= 3
                    && ch == self.code_fence_char
                    && len >= self.code_fence_len
                    && info.is_empty()
            }
            None => false,
        }
    }

    fn make_code_highlighter(lang: &str, code_theme: CodeTheme) -> HighlightLines<'static> {
        make_highlighter(lang, code_theme)
    }

    fn render_code_line(&mut self, stripped: &str) -> String {
        if self.is_fence_closer(stripped) {
            return self.close_code_fence();
        }

        self.code_line_num += 1;
        let line = stripped.to_owned() + "\n";
        let highlighted = self
            .code_highlighter
            .as_mut()
            .expect("code highlighter should exist inside fenced blocks")
            .highlight_line(&line, &syntect_assets().syntax_set)
            .expect("syntect highlighting should not fail");

        let escaped = as_24_bit_terminal_escaped(&highlighted, self.show_code_background);
        if self.show_lineno {
            return format!(
                "{}{}{:>3}  {}{}{}\n",
                self.code_prefix,
                DIM,
                self.code_line_num,
                RESET,
                escaped.trim_end_matches('\n'),
                RESET
            );
        }

        format!(
            "{}  {}{}\n",
            self.code_prefix,
            escaped.trim_end_matches('\n'),
            RESET
        )
    }

    fn render_structured_line(&mut self, stripped: &str) -> String {
        let (quote_depth, inner) = split_blockquote(stripped);
        let prefix = block_prefix(&self.pad, quote_depth);

        if quote_depth > 0 && inner.is_empty() {
            return format!("{}\n", prefix.trim_end());
        }

        if quote_depth > 0 {
            return self.render_content_line(inner, &prefix, false);
        }

        self.render_content_line(stripped, &prefix, true)
    }

    fn render_content_line(&mut self, text: &str, prefix: &str, allow_headings: bool) -> String {
        if allow_headings && let Some(captures) = heading_re().captures(text) {
            self.clear_list_state();
            let level = captures.get(2).map(|m| m.as_str().len()).unwrap_or(1);
            let raw_content = captures.get(3).map(|m| m.as_str()).unwrap_or_default();
            let value = strip_atx_closing(raw_content);
            let color = PaletteColor::for_heading_level(level).ansi_escape();
            let leading_gap = if self.previous_was_blank { "" } else { "\n" };
            // Format inline markup in the heading content, and size the rule to
            // the VISIBLE width of the rendered text (ANSI-stripped, display
            // cells) so wide glyphs and markup don't skew it.
            let formatted = format_inline(value, self.inline_code_color);
            let rule_width = visible_width(&formatted);
            let heading = format!("{leading_gap}{}{BOLD}{color}{formatted}{RESET}\n", self.pad);
            return match level {
                1 => format!(
                    "{heading}{}{color}{}{RESET}\n",
                    self.pad,
                    "━".repeat(rule_width)
                ),
                2 => format!(
                    "{heading}{}{DIM}{color}{}{RESET}\n",
                    self.pad,
                    "─".repeat(rule_width)
                ),
                _ => heading,
            };
        }

        if rule_re().is_match(text) {
            self.clear_list_state();
            return format!("{prefix}{DIM}{}{RESET}\n", "─".repeat(self.rule_width()));
        }

        if let Some(captures) = task_re().captures(text) {
            let indent = captures.get(1).map(|m| m.as_str()).unwrap_or_default();
            let checked = captures
                .get(3)
                .map(|m| m.as_str())
                .unwrap_or_default()
                .eq_ignore_ascii_case("x");
            let body = captures.get(4).map(|m| m.as_str()).unwrap_or_default();
            let checkbox = if checked {
                format!("{BRIGHT_GREEN}{BOLD}✔{RESET}")
            } else {
                format!("{DIM}☐{RESET}")
            };
            return self.render_list_item(prefix, indent, &checkbox, body, ListKind::Task);
        }

        if let Some(captures) = list_re().captures(text) {
            let indent = captures.get(1).map(|m| m.as_str()).unwrap_or_default();
            let body = captures.get(3).map(|m| m.as_str()).unwrap_or_default();
            return self.render_list_item(prefix, indent, "•", body, ListKind::Unordered);
        }

        if let Some(captures) = ordered_re().captures(text) {
            let indent = captures.get(1).map(|m| m.as_str()).unwrap_or_default();
            let number = captures.get(2).map(|m| m.as_str()).unwrap_or_default();
            let body = captures.get(3).map(|m| m.as_str()).unwrap_or_default();
            return self.render_list_item(prefix, indent, number, body, ListKind::Ordered);
        }

        if let Some(cont) = self.render_list_continuation(prefix, text) {
            return cont;
        }

        if text.is_empty() {
            self.clear_list_state();
            // Collapse consecutive blank lines: a run of blanks is one
            // paragraph break (CommonMark). If the previous emitted line was
            // already blank, swallow this one.
            return if self.previous_was_blank {
                String::new()
            } else {
                "\n".to_owned()
            };
        }

        self.clear_list_state();
        // A plain paragraph's leading whitespace is not significant; strip 1-3
        // leading spaces. A run of 4+ leading spaces is left intact (that's an
        // indented-code-block indent in CommonMark).
        let lead = text.len() - text.trim_start_matches(' ').len();
        let body = if (1..=3).contains(&lead) {
            &text[lead..]
        } else {
            text
        };
        let body = format_inline(body, self.inline_code_color);
        self.wrap_with_prefix(prefix, prefix, &body)
    }

    fn flush_buffered_table(&mut self) -> String {
        if !self.table_lines.is_empty() {
            let rendered = self.render_table();
            self.table_lines.clear();
            self.table_alignments.clear();
            return rendered;
        }

        if let Some(header) = self.pending_table_header.take() {
            return self.render_structured_line(&header);
        }

        String::new()
    }

    fn render_table(&self) -> String {
        let header = split_table_row(self.table_lines.first().expect("table header should exist"))
            .expect("table header should parse");
        let num_cols = header.len();
        // GFM-style: ragged rows are normalized to the header's column
        // count — missing cells are filled with empty strings, extras
        // are dropped. `render_table_row` indexes `widths[idx]` and
        // `alignments[col_idx]`, so every row MUST be exactly `num_cols`
        // wide before it reaches the styling/width pipeline.
        let body_rows: Vec<Vec<String>> = self
            .table_lines
            .iter()
            .skip(2)
            .filter_map(|line| split_table_row(line))
            .map(|mut row| {
                if row.len() < num_cols {
                    row.resize(num_cols, String::new());
                } else if row.len() > num_cols {
                    row.truncate(num_cols);
                }
                row
            })
            .collect();

        let styled_header: Vec<String> = header
            .iter()
            .map(|cell| {
                format!(
                    "{BOLD}{}{RESET}",
                    format_inline(cell, self.inline_code_color)
                )
            })
            .collect();
        let styled_rows: Vec<Vec<String>> = body_rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| format_inline(cell, self.inline_code_color))
                    .collect()
            })
            .collect();

        // Natural (max-content) widths per column — what the table
        // wants if nothing constrained it.
        let mut natural = vec![0usize; num_cols];
        for (idx, cell) in styled_header.iter().enumerate() {
            natural[idx] = natural[idx].max(visible_width(cell));
        }
        for row in &styled_rows {
            for (idx, cell) in row.iter().enumerate() {
                if idx < num_cols {
                    natural[idx] = natural[idx].max(visible_width(cell));
                }
            }
        }

        // `--table-fit` is a *max-width* constraint, not a fill. If
        // we can measure the live terminal AND the natural table
        // would overflow it, re-allocate column widths against that
        // target. Otherwise (no live width, or natural already fits)
        // use the content-only widths so small tables render at
        // their natural size — same as if fit-mode were off.
        let widths = if let Some(target_total) = self.detect_table_fit_width() {
            let overhead = if num_cols == 0 {
                0
            } else {
                2 * num_cols + (num_cols - 1)
            };
            let natural_total = natural.iter().sum::<usize>() + overhead;
            if natural_total <= target_total {
                natural
            } else {
                self.fitted_column_widths(&styled_header, &styled_rows, &natural, target_total)
            }
        } else {
            natural
        };

        let mut lines = Vec::new();
        let header_alignments = vec![Alignment::Center; styled_header.len()];
        lines.push(self.render_table_row(&styled_header, &header_alignments, &widths));
        lines.push(self.render_table_separator('━', '┿', false, &widths));
        for (idx, row) in styled_rows.iter().enumerate() {
            lines.push(self.render_table_row(row, &self.table_alignments, &widths));
            if idx < styled_rows.len() - 1 {
                lines.push(self.render_table_separator('─', '┼', false, &widths));
            }
        }
        lines.join("")
    }

    /// Render the live target width for the next table when
    /// `table_fit` is enabled. Returns `None` (auto-disable for this
    /// table) when:
    ///
    /// - `table_fit` is `false`
    /// - no test override is set, no `COLUMNS` env var is parseable,
    ///   stdout is not a TTY (so `terminal::size()` would be
    ///   meaningless), or the terminal query failed
    /// - the resulting width after applying `table_width_offset` and
    ///   the renderer's left padding is `<= 0`
    ///
    /// The detection happens fresh each call so consecutive tables in
    /// the same stream pick up terminal resizes between flushes.
    fn detect_table_fit_width(&self) -> Option<usize> {
        if !self.table_fit {
            return None;
        }
        let cols = self.detect_live_columns()?;
        let pad_w = visible_width(&self.pad) as i32;
        let target = (cols as i32) + self.table_width_offset - pad_w;
        if target <= 0 {
            None
        } else {
            Some(target as usize)
        }
    }

    /// Probe sources for the live terminal column count, in order:
    /// the test override, the `COLUMNS` env var, and finally
    /// `terminal::size()` *only* if stdout is a TTY. Returns `None`
    /// when every source either failed or reported a non-positive
    /// value.
    fn detect_live_columns(&self) -> Option<usize> {
        if let Some(width) = self.term_width_override {
            return if width > 0 { Some(width) } else { None };
        }
        if let Some(width) = std::env::var("COLUMNS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
        {
            return Some(width);
        }
        if !std::io::stdout().is_terminal() {
            return None;
        }
        terminal::size()
            .ok()
            .map(|(c, _)| usize::from(c))
            .filter(|n| *n > 0)
    }

    /// Width for full-line rules (thematic breaks, empty-fence borders): the
    /// live terminal width minus the left padding when known, else a 40-cell
    /// fallback (matches the historic default for piped/unknown output).
    fn rule_width(&self) -> usize {
        match self.detect_live_columns() {
            Some(cols) => cols.saturating_sub(self.pad.chars().count()).max(1),
            None => 40,
        }
    }

    /// Allocate column widths that sum (with separators + cell
    /// padding) to exactly `target_total` cells.
    ///
    /// The algorithm is a hybrid of CSS `table-layout: auto` and
    /// pandoc's expanded-table layout:
    ///
    /// 1. Compute per-column `min` (longest single token, so words
    ///    never need a hard mid-letter break unless the target is
    ///    cruelly narrow) and `max` (the natural / max-content width
    ///    already in `natural`).
    /// 2. Subtract the fixed grid overhead (one cell of horizontal
    ///    padding on each side of each column, plus one `│` between
    ///    columns) from `target_total` to get `available` content
    ///    cells.
    /// 3. **Slack**: if `sum(max) <= available`, every column gets at
    ///    least its `max` and the leftover is distributed
    ///    proportionally to `max` so wider columns absorb more of the
    ///    expansion (matches user expectation that the "big" column
    ///    grows).
    /// 4. **Fit**: if `sum(min) <= available < sum(max)`, start each
    ///    column at `min` and distribute the remaining `available -
    ///    sum(min)` proportionally to `(max - min)`. Columns with
    ///    headroom receive headroom; columns whose content already
    ///    fits stay tight.
    /// 5. **Squeeze**: if `sum(min) > available`, distribute
    ///    `available` proportionally to `min`. Cells will hard-wrap
    ///    inside long words. Each column is clamped to `>= 1` so the
    ///    grid never collapses to zero-width.
    ///
    /// In every branch the rounded sum is reconciled to exactly
    /// `available` by adding/removing the rounding remainder one cell
    /// at a time on the widest columns, so the table edges line up to
    /// the column.
    fn fitted_column_widths(
        &self,
        styled_header: &[String],
        styled_rows: &[Vec<String>],
        natural: &[usize],
        target_total: usize,
    ) -> Vec<usize> {
        let n = natural.len();
        if n == 0 {
            return Vec::new();
        }

        // Min widths: longest whitespace-delimited token per column.
        // Use the styled cells (which carry ANSI) so visible widths
        // are computed consistently with `natural`.
        let mut min_widths = vec![1usize; n];
        for (idx, cell) in styled_header.iter().enumerate() {
            min_widths[idx] = min_widths[idx].max(longest_token_width(cell));
        }
        for row in styled_rows {
            for (idx, cell) in row.iter().enumerate() {
                if idx < n {
                    min_widths[idx] = min_widths[idx].max(longest_token_width(cell));
                }
            }
        }
        // Clamp min to natural (a column whose content is empty has
        // natural=0 and min could be 1 — keep min <= natural so we
        // don't reserve more than the column ever needs).
        for i in 0..n {
            if natural[i] > 0 {
                min_widths[i] = min_widths[i].min(natural[i]).max(1);
            } else {
                min_widths[i] = 0;
            }
        }

        let overhead = 2 * n + (n - 1); // " X "..."│"..." X "
        let available = target_total.saturating_sub(overhead);
        if available == 0 {
            return vec![1usize; n];
        }

        let sum_max: usize = natural.iter().sum();
        let sum_min: usize = min_widths.iter().sum();

        let mut widths: Vec<usize> = if sum_max <= available {
            // Slack branch: distribute extra proportionally to max.
            let extra = available - sum_max;
            if sum_max == 0 {
                // All columns empty — split available evenly.
                vec![available / n; n]
            } else {
                let mut out = natural.to_vec();
                let mut distributed = 0usize;
                for i in 0..n {
                    let share = (extra * natural[i]) / sum_max;
                    out[i] += share;
                    distributed += share;
                }
                // Hand any rounding remainder to the widest columns.
                redistribute_remainder(
                    &mut out,
                    &natural_indices_by_width(natural),
                    extra - distributed,
                );
                out
            }
        } else if sum_min <= available {
            // Fit branch: each column gets `min`, share the
            // remainder proportionally to (max - min).
            let extra = available - sum_min;
            let headroom: Vec<usize> = natural
                .iter()
                .zip(min_widths.iter())
                .map(|(mx, mn)| mx.saturating_sub(*mn))
                .collect();
            let sum_head: usize = headroom.iter().sum();
            let mut out = min_widths.clone();
            if sum_head == 0 {
                // No headroom (every column already at max == min) —
                // sprinkle extra uniformly.
                let base = extra / n;
                for w in out.iter_mut() {
                    *w += base;
                }
                redistribute_remainder(
                    &mut out,
                    &natural_indices_by_width(natural),
                    extra - base * n,
                );
            } else {
                let mut distributed = 0usize;
                for i in 0..n {
                    let share = (extra * headroom[i]) / sum_head;
                    out[i] += share;
                    distributed += share;
                }
                redistribute_remainder(
                    &mut out,
                    &headroom_indices_by_size(&headroom),
                    extra - distributed,
                );
            }
            out
        } else {
            // Squeeze branch: not enough room even for min widths.
            // Distribute proportionally to min, clamp to >= 1.
            if sum_min == 0 {
                vec![available / n; n]
            } else {
                let mut out = vec![0usize; n];
                let mut distributed = 0usize;
                for i in 0..n {
                    let share = ((available * min_widths[i]) / sum_min).max(1);
                    out[i] = share;
                    distributed += share;
                }
                // After the .max(1) clamps we may already exceed
                // `available`. Reconcile by trimming widest columns.
                while distributed > available {
                    if let Some((idx, _)) = out
                        .iter()
                        .enumerate()
                        .filter(|&(_, &w)| w > 1)
                        .max_by_key(|&(_, &w)| w)
                    {
                        out[idx] -= 1;
                        distributed -= 1;
                    } else {
                        break;
                    }
                }
                if distributed < available {
                    redistribute_remainder(
                        &mut out,
                        &natural_indices_by_width(&min_widths),
                        available - distributed,
                    );
                }
                out
            }
        };

        // Final reconciliation guard: sum must be exactly `available`.
        let sum: usize = widths.iter().sum();
        if sum < available {
            redistribute_remainder(
                &mut widths,
                &natural_indices_by_width(natural),
                available - sum,
            );
        } else if sum > available {
            let mut over = sum - available;
            // Trim from the widest columns first, but never below 1.
            while over > 0 {
                if let Some((idx, _)) = widths
                    .iter()
                    .enumerate()
                    .filter(|&(_, &w)| w > 1)
                    .max_by_key(|&(_, &w)| w)
                {
                    widths[idx] -= 1;
                    over -= 1;
                } else {
                    break;
                }
            }
        }
        widths
    }

    fn render_table_separator(
        &self,
        ch: char,
        joiner: char,
        dim: bool,
        widths: &[usize],
    ) -> String {
        let style = if dim { DIM } else { "" };
        let parts: Vec<String> = widths
            .iter()
            .map(|width| ch.to_string().repeat(width + 2))
            .collect();
        format!(
            "{}{}{}{}\n",
            self.pad,
            style,
            parts.join(&joiner.to_string()),
            RESET
        )
    }

    /// Render one logical table row. When any cell's visible width
    /// exceeds its allotted column width, that cell is soft-wrapped
    /// (word-wrap with hard-break fallback for over-long tokens) and
    /// the row spans as many visual lines as the tallest wrapped
    /// cell, with the other cells padded with blanks below their
    /// content. This keeps the column dividers vertically aligned
    /// regardless of which columns wrapped.
    fn render_table_row(
        &self,
        cells: &[String],
        alignments: &[Alignment],
        widths: &[usize],
    ) -> String {
        let wrapped: Vec<Vec<String>> = cells
            .iter()
            .enumerate()
            .map(|(idx, cell)| wrap_styled_cell(cell, widths[idx]))
            .collect();
        let height = wrapped.iter().map(|w| w.len()).max().unwrap_or(1).max(1);

        let mut out = String::new();
        for line_idx in 0..height {
            let padded: Vec<String> = wrapped
                .iter()
                .enumerate()
                .map(|(col_idx, lines)| {
                    let blank = String::new();
                    let cell = lines.get(line_idx).unwrap_or(&blank);
                    format!(
                        " {} ",
                        align_cell(cell, widths[col_idx], alignments[col_idx])
                    )
                })
                .collect();
            out.push_str(&self.pad);
            out.push_str(&padded.join("│"));
            out.push('\n');
        }
        out
    }

    fn erase_partial<W: Write>(&self, out: &mut W) -> Result<()> {
        if self.partial.is_empty() {
            return Ok(());
        }

        // Use the row count we've been tracking incrementally as bytes were
        // emitted — this is robust against terminal resize because each
        // wrap was decided using the width that was live at the moment
        // each character actually hit the terminal. Querying width here
        // (the old approach) would mis-compute on any mid-stream resize
        // and on hosts where `/dev/tty` reports a width different from the
        // one in effect when the bytes were originally written.
        if self.partial_rows == 0 {
            write!(out, "\r\x1b[K")?;
        } else {
            write!(out, "\x1b[{}A\r\x1b[J", self.partial_rows)?;
        }
        Ok(())
    }

    /// Advance `partial_col` / `partial_rows` to reflect having written
    /// `text` to the terminal at the current `term_width()`. Combining
    /// marks (zero-width) are skipped. A character that doesn't fit in
    /// the remaining columns wraps to the next row before being placed —
    /// matching xterm-style auto-wrap with the cursor advancing past the
    /// glyph's cells. This is called immediately after each `write!` of
    /// raw partial bytes so the snapshot stays in lock-step with what
    /// the terminal actually drew.
    fn advance_partial_position(&mut self, text: &str) {
        let width = self.term_width();
        if width == 0 {
            return;
        }
        for c in text.chars() {
            let w = UnicodeWidthChar::width(c).unwrap_or(0);
            if w == 0 {
                continue;
            }
            if self.partial_col + w > width {
                self.partial_rows += 1;
                self.partial_col = 0;
            }
            self.partial_col += w;
        }
    }

    /// Cells available for the partial *after* the left pad, computed
    /// against the *current* `term_width()`. A new probe every call
    /// makes the live row resize-aware between tokens.
    fn live_budget(&self) -> usize {
        self.term_width().saturating_sub(visible_width(&self.pad))
    }

    /// Slow-path redraw of the live row. Erases the current row, emits
    /// pad, then either:
    ///
    /// - **Refit branch** (`visible_width(partial) <= budget`): the
    ///   full buffer fits again (post-resize or after a newline cut a
    ///   chunk down). Render the buffer verbatim and clear
    ///   `partial_overflowed` so the next token can take the
    ///   zero-overhead append-only path.
    /// - **Tail-window branch** (`visible_width(partial) > budget`):
    ///   render `pad` + dim `…` + rightmost `budget - 1` cells of the
    ///   buffer. Latch `partial_overflowed = true` so every subsequent
    ///   token on this partial takes the slow path and the window
    ///   slides left in lock-step with the producer.
    ///
    /// Edge cases:
    /// - `budget == 0` (pad >= term width): emit `\r\x1b[K` + pad only,
    ///   no marker, no content. The buffer is preserved for the eventual
    ///   newline flush. `partial_overflowed` stays cleared so a future
    ///   widen-resize repaints naturally.
    /// - `budget == 1`: only the dim marker is drawn, no tail content.
    /// - `budget >= 2`: dim marker + tail of up to `budget - 1` cells.
    ///   `tail_by_width` may return fewer cells if a grapheme cluster
    ///   straddles the boundary. The row never overruns.
    fn redraw_partial_overflow<W: Write>(&mut self, out: &mut W) -> Result<()> {
        // The first time we step in here for a given partial,
        // `partial_rows` may legitimately be 0 (we caught the would-be
        // overflow before drawing the offending byte). Subsequent calls
        // also see 0 because we never let the partial wrap. The single
        // exception is a narrowing resize between tokens, which we
        // accept as a known limitation, the row count we tracked at
        // emit time was correct, but the terminal may have reflowed the
        // existing content. The next newline flush corrects everything
        // by re-rendering the paragraph from scratch.
        if self.partial_rows == 0 {
            write!(out, "\r\x1b[K")?;
        } else {
            write!(out, "\x1b[{}A\r\x1b[J", self.partial_rows)?;
        }
        self.partial_rows = 0;
        self.partial_col = 0;

        write!(out, "{}", self.pad)?;
        let pad = self.pad.clone();
        self.advance_partial_position(&pad);

        let budget = self.live_budget();
        if budget == 0 {
            // No room past the pad, surface nothing, just keep the
            // cursor positioned. Don't latch overflow. A future widen
            // should be able to reflow naturally on the next token.
            self.partial_overflowed = false;
            return Ok(());
        }

        // Refit branch: buffer fits the row again (post-resize wider,
        // for example). Render verbatim and drop the overflow latch.
        if visible_width(&self.partial) <= budget {
            let buf = self.partial.clone();
            write!(out, "{buf}")?;
            self.advance_partial_position(&buf);
            self.partial_overflowed = false;
            return Ok(());
        }

        // Tail-window branch: emit the dim marker. `DIM`/`RESET` are
        // zero visible width. Only the U+2026 contributes to the cursor.
        write!(out, "{DIM}{TAIL_WINDOW_MARKER}{RESET}")?;
        self.advance_partial_position(&TAIL_WINDOW_MARKER.to_string());

        if budget >= 2 {
            let tail = tail_by_width(&self.partial, budget - 1);
            write!(out, "{tail}")?;
            // Clone-free: `tail` borrows from `self.partial`. Walk a
            // copy here because `advance_partial_position` takes
            // `&mut self`.
            let tail_owned = tail.to_owned();
            self.advance_partial_position(&tail_owned);
        }

        self.partial_overflowed = true;
        Ok(())
    }

    /// Append-only fast path: emit `text` (the new bytes just appended
    /// to `self.partial`) directly to the terminal, plus the pad if
    /// this is the first byte of a new partial. Mirrors the pre-tail-
    /// window behavior exactly when the buffer fits the live budget.
    fn append_partial_bytes<W: Write>(
        &mut self,
        text: &str,
        already_drawn: bool,
        out: &mut W,
    ) -> Result<()> {
        if !already_drawn {
            write!(out, "{}", self.pad)?;
            let pad = self.pad.clone();
            self.advance_partial_position(&pad);
        }
        write!(out, "{text}")?;
        self.advance_partial_position(text);
        Ok(())
    }

    fn term_width(&self) -> usize {
        if let Some(width) = self.term_width_override {
            return width.max(1);
        }
        // Honor an explicit COLUMNS env var (set by hosts that pipe stdio
        // to a child and want the child to use the host's notion of the
        // terminal width). This takes precedence over `/dev/tty` because
        // the host's measurement reflects the real surface where output
        // will be displayed; the child's `/dev/tty` query may diverge in
        // edge cases (multiplexers, pipes through wrappers).
        if let Some(width) = std::env::var("COLUMNS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
        {
            return width;
        }
        terminal::size()
            .map(|(columns, _)| usize::from(columns.max(1)))
            .unwrap_or(80)
    }

    #[doc(hidden)]
    pub fn set_term_width_override_for_tests(&mut self, width: usize) {
        self.term_width_override = Some(width);
    }

    #[doc(hidden)]
    pub fn partial_rows_for_tests(&self) -> usize {
        self.partial_rows
    }

    #[doc(hidden)]
    pub fn partial_overflowed_for_tests(&self) -> bool {
        self.partial_overflowed
    }

    #[doc(hidden)]
    pub fn partial_col_for_tests(&self) -> usize {
        self.partial_col
    }
}

#[cfg(test)]
mod visible_width_tests {
    use super::*;

    #[test]
    fn ascii_string_width_matches_char_count() {
        assert_eq!(visible_width("plain ascii"), 11);
        assert_eq!(visible_width(""), 0);
        assert_eq!(visible_width("a"), 1);
    }

    #[test]
    fn cjk_string_width_is_double_char_count() {
        // Each CJK character has East Asian Width = Wide = 2 cells.
        assert_eq!(visible_width("日本語"), 6);
    }

    #[test]
    fn single_flag_is_two_cells() {
        // Regional indicator pair (U+1F1FA + U+1F1F8 = 🇺🇸) forms a flag
        // emoji. Standards-compliant terminals render it as a single 2-cell
        // glyph; fonts without flag ligatures typically show two narrow
        // tofu boxes that still land at ~2 cells total. Counting 2 matches
        // both rendering modes better than the unicode-width default of 4.
        assert_eq!(visible_width("🇺🇸"), 2);
        assert_eq!(visible_width("🇨🇳"), 2);
        assert_eq!(visible_width("🇯🇵"), 2);
    }

    #[test]
    fn flag_plus_label_width_accounts_for_pair_as_two_cells() {
        assert_eq!(visible_width("🇺🇸 United States"), 16);
        assert_eq!(visible_width("🇨🇳 China"), 8);
        assert_eq!(visible_width("🇬🇧 United Kingdom"), 17);
    }

    #[test]
    fn lone_regional_indicator_is_single_cell() {
        // An unpaired regional indicator is not a flag. Terminals with
        // Nerd Font render it as a single tofu box; we match that.
        assert_eq!(visible_width("\u{1F1FA}"), 1);
    }

    #[test]
    fn ansi_escapes_are_stripped_before_counting() {
        assert_eq!(visible_width("\x1b[1mbold\x1b[0m"), 4);
        assert_eq!(visible_width("\x1b[38;2;255;0;0m🇺🇸\x1b[0m hi"), 5);
    }
}

#[cfg(test)]
mod erase_partial_tests {
    //! Regression coverage for the partial-redraw race that surfaced as a
    //! visible "duplicate paragraph" in scrollback (one wrap row of raw
    //! markdown left behind above the rendered version).
    //!
    //! Pre-0.3.4 the partial could grow beyond the terminal width and
    //! the renderer relied on width-at-emit tracking plus a multi-row
    //! `\x1b[<n>A\r\x1b[J` rewind to undo every wrap before re-rendering
    //! the line styled. That worked, but any drift between emit-time and
    //! flush-time width could under-step the rewind and strand raw rows
    //! in scrollback. 0.3.4 removes the failure mode at its root: the
    //! live partial is *projected* through a tail-window so it is always
    //! exactly one row tall, regardless of how long the buffer grows.
    //! `partial_rows` therefore stays at 0 for any in-flight partial,
    //! the rewind is always `\r\x1b[K`, and there is no width-at-emit vs
    //! width-at-flush race to lose.

    use super::*;

    fn extract_erase_seq(out: &[u8]) -> Option<String> {
        // The interesting prefix of a flush is the cursor-up + clear.
        // Either `\r\x1b[K` (single-row partial) or `\x1b[<n>A\r\x1b[J`
        // (multi-row). Find whichever appears first in the stream.
        let s = String::from_utf8_lossy(out);
        // Search for either prefix.
        let candidates = [("\r\x1b[K", 4usize)];
        for (needle, len) in candidates {
            if let Some(idx) = s.find(needle) {
                return Some(s[idx..idx + len].to_string());
            }
        }
        // Multi-row form `\x1b[<n>A\r\x1b[J`.
        let mut i = 0;
        let bytes = s.as_bytes();
        while i + 2 < bytes.len() {
            if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'A' {
                    // Look for trailing `\r\x1b[J`.
                    let tail_start = j + 1;
                    let tail = "\r\x1b[J".as_bytes();
                    if bytes.len() >= tail_start + tail.len()
                        && &bytes[tail_start..tail_start + tail.len()] == tail
                    {
                        let end = tail_start + tail.len();
                        return Some(String::from_utf8_lossy(&bytes[i..end]).into_owned());
                    }
                }
            }
            i += 1;
        }
        None
    }

    #[test]
    fn partial_collapses_to_single_row_when_buffer_overflows_width() {
        // 135-cell wide pane, 170 char ASCII buffer. Pre-0.3.4 this
        // wrapped onto 2 physical rows. The tail-window invariant is
        // that the live row is always exactly 1 row, regardless of how
        // long the buffer grows.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(135);

        let mut out = Vec::<u8>::new();
        // Stream the partial in two chunks (no \n yet). Together they
        // overflow the budget, second chunk trips the tail-window.
        let part_a: String = "a".repeat(100);
        let part_b: String = "b".repeat(70);
        r.write_chunk(&part_a, &mut out).unwrap();
        r.write_chunk(&part_b, &mut out).unwrap();

        assert_eq!(
            r.partial_rows_for_tests(),
            0,
            "tail-window keeps the partial on a single row"
        );
        assert!(
            r.partial_overflowed_for_tests(),
            "buffer outgrew the row → overflow mode latched"
        );
        // Buffer is preserved in full so the newline flush can render
        // the styled paragraph correctly.
        assert_eq!(r.partial.len(), 170);
        assert!(r.partial_col_for_tests() <= 135);
    }

    #[test]
    fn newline_flush_after_overflow_uses_single_row_erase() {
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(135);

        let mut out = Vec::<u8>::new();
        // Buffer is 170 chars, pre-0.3.4 wrapped to 2 rows. Tail-window
        // keeps it on 1 row. The newline flush therefore only needs a
        // single-row erase.
        r.write_chunk(&"x".repeat(170), &mut out).unwrap();
        assert!(r.partial_overflowed_for_tests());
        out.clear();

        r.write_chunk("\n", &mut out).unwrap();
        let seq = extract_erase_seq(&out).expect("erase sequence emitted");
        assert_eq!(
            seq, "\r\x1b[K",
            "tail-window always leaves the partial on the current row"
        );
    }

    #[test]
    fn resize_after_emit_does_not_break_redraw() {
        // Emit at width 135, the buffer overflows the row and the
        // tail-window kicks in, so the partial is 1 row tall. Then
        // "resize" wider before the \n arrives. Pre-0.3.4 this test
        // pinned the width-at-emit row count to be preserved across a
        // resize. The tail-window makes the invariant stronger: the
        // erase is single-row regardless of resize direction.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(135);

        let mut out = Vec::<u8>::new();
        r.write_chunk(&"x".repeat(170), &mut out).unwrap();

        // Simulate a resize to a much wider terminal.
        r.set_term_width_override_for_tests(300);
        out.clear();

        r.write_chunk("\n", &mut out).unwrap();
        let seq = extract_erase_seq(&out).expect("erase sequence emitted");
        assert_eq!(
            seq, "\r\x1b[K",
            "tail-window partial is always one row. Resize does not change that"
        );
    }

    #[test]
    fn single_row_partial_uses_cr_clear() {
        // A single-row partial that RESTYLES on commit (bold markup) still
        // needs an erase — and it must be the single-row `\r\x1b[K` form, not
        // the multi-row `\x1b[<n>A\r\x1b[J` rewind. (Plain prose that is
        // byte-identical to its styled render skips the erase entirely; that
        // is covered by `duplicate_line_commit_tests`.)
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(135);

        let mut out = Vec::<u8>::new();
        r.write_chunk("hello **world**", &mut out).unwrap();
        out.clear();

        r.write_chunk("\n", &mut out).unwrap();
        let seq = extract_erase_seq(&out).expect("erase sequence emitted");
        assert_eq!(seq, "\r\x1b[K");
    }

    #[test]
    fn very_wide_partial_still_renders_in_single_row() {
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(50);

        let mut out = Vec::<u8>::new();
        // pad(2) + 130 cells of content. Pre-0.3.4 this wrapped onto
        // 3 physical rows. The tail-window stays on 1.
        r.write_chunk(&"x".repeat(130), &mut out).unwrap();
        assert_eq!(r.partial_rows_for_tests(), 0);
        assert!(r.partial_overflowed_for_tests());
        out.clear();

        r.write_chunk("\n", &mut out).unwrap();
        let seq = extract_erase_seq(&out).expect("erase sequence emitted");
        assert_eq!(
            seq, "\r\x1b[K",
            "single-row erase irrespective of buffer size"
        );
    }

    #[test]
    fn columns_env_var_is_honored_when_no_override() {
        // term_width_override takes precedence; clear it and verify
        // COLUMNS is consulted before falling back to /dev/tty / 80.
        let mut r = StreamingMarkdownRenderer::new(0, false, true);
        // SAFETY: tests in this module are not executed in parallel with
        // other tests touching the COLUMNS env var.
        // SAFETY: tests run single-threaded under `cargo test -- --test-threads=1`
        // for this module; in parallel runs, the env var is restored
        // before the test exits and other tests use the override path.
        unsafe { std::env::set_var("COLUMNS", "200") };

        let mut out = Vec::<u8>::new();
        // 150 chars at COLUMNS=200 fits in 1 row (no wrap).
        r.write_chunk(&"x".repeat(150), &mut out).unwrap();
        assert_eq!(r.partial_rows_for_tests(), 0);

        unsafe { std::env::remove_var("COLUMNS") };
    }

    #[test]
    fn paragraph_break_resets_partial_position_and_overflow_flag() {
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(50);

        let mut out = Vec::<u8>::new();
        r.write_chunk(&"x".repeat(130), &mut out).unwrap();
        // Tail-window holds the row at 1 even with a 130-char buffer.
        assert_eq!(r.partial_rows_for_tests(), 0);
        assert!(r.partial_overflowed_for_tests());

        // \n flushes the partial. New partial is empty → all counters
        // reset and the next partial starts back in the zero-overhead
        // append-only path.
        r.write_chunk("\n", &mut out).unwrap();
        assert_eq!(r.partial_rows_for_tests(), 0);
        assert_eq!(r.partial_col_for_tests(), 0);
        assert!(!r.partial_overflowed_for_tests());
    }
}

#[cfg(test)]
mod tail_by_width_tests {
    //! Unit coverage for the suffix-by-visual-width helper used by the
    //! tail-window projection. The invariants pinned here:
    //!
    //! 1. `visible_width(result) <= budget`, always. No row overflow.
    //! 2. No grapheme cluster is cut across the boundary, combining
    //!    marks and VS-15/VS-16 travel with their base codepoint, never
    //!    orphaned at the start of the returned suffix.
    //! 3. When the entire input already fits, the input is returned
    //!    unchanged (caller can fast-path the "no truncation" case).
    //! 4. `budget == 0` and empty inputs are degenerate but safe, they
    //!    yield an empty slice without panicking.

    use super::*;

    #[test]
    fn budget_zero_returns_empty() {
        assert_eq!(tail_by_width("anything", 0), "");
        assert_eq!(tail_by_width("", 0), "");
    }

    #[test]
    fn empty_input_returns_empty() {
        assert_eq!(tail_by_width("", 10), "");
    }

    #[test]
    fn budget_at_least_total_returns_input() {
        assert_eq!(tail_by_width("hello", 5), "hello");
        assert_eq!(tail_by_width("hello", 100), "hello");
    }

    #[test]
    fn ascii_tail_is_rightmost_budget_cells() {
        // "abcdefghij" is 10 cells. Budget 4 → keep the last 4.
        assert_eq!(tail_by_width("abcdefghij", 4), "ghij");
        assert_eq!(tail_by_width("abcdefghij", 1), "j");
    }

    #[test]
    fn cjk_clusters_never_split() {
        // "日本語abc" = 2+2+2+1+1+1 = 9 cells.
        let s = "日本語abc";
        // Budget 3 → "abc" (1+1+1 = 3 cells exactly).
        assert_eq!(tail_by_width(s, 3), "abc");
        // Budget 4, adding 語 (2 cells) would push us to 5 (over). So
        // drop the cluster entirely and return "abc" (3 cells, <= 4).
        assert_eq!(tail_by_width(s, 4), "abc");
        // Budget 5 → "語abc" (2+1+1+1 = 5 cells exactly).
        assert_eq!(tail_by_width(s, 5), "語abc");
        // Budget 7 → "本語abc" (2+2+1+1+1 = 7).
        assert_eq!(tail_by_width(s, 7), "本語abc");
    }

    #[test]
    fn vs16_emoji_travels_with_base_at_boundary() {
        // "x⚠️y", x(1) + ⚠️(2) + y(1) = 4 cells. ⚠️ is base+VS16.
        let s = "x\u{26A0}\u{FE0F}y";
        assert_eq!(visible_width(s), 4);
        // Budget 1 → just "y".
        assert_eq!(tail_by_width(s, 1), "y");
        // Budget 2 → keeping ⚠️ alone needs 2 cells but would orphan y.
        // We walk LTR from the start of the input dropping clusters;
        // budget 2 means we need to drop 2 cells. After dropping "x"
        // (1 cell) we're at 1 dropped. Next cluster is ⚠️ at 2 cells,
        // dropping it pushes us to 3 > target_drop=2 → drop it whole.
        // Result: "y" (1 cell, <= 2).
        assert_eq!(tail_by_width(s, 2), "y");
        // Budget 3 → drop only "x". Result: "⚠️y" with full VS16.
        assert_eq!(tail_by_width(s, 3), "\u{26A0}\u{FE0F}y");
    }

    #[test]
    fn combining_marks_never_orphaned_at_left_edge() {
        // "Áb" = "A" + combining acute (U+0301) + "b". 2 cells visible.
        let s = "A\u{0301}b";
        assert_eq!(visible_width(s), 2);
        // Budget 1: drop the whole "Á" cluster, keep "b".
        let tail = tail_by_width(s, 1);
        assert_eq!(tail, "b");
        // Combining mark must never be the first byte of the suffix.
        assert!(!tail.starts_with('\u{0301}'));
    }

    #[test]
    fn result_visible_width_never_exceeds_budget() {
        // Property-style sweep: random-ish lengths, every budget should
        // honor the upper bound.
        let inputs = [
            "plain ascii content for the suffix",
            "日本語混在 mixed ascii 文字列",
            "x\u{26A0}\u{FE0F}y\u{2705}z\u{23F8}\u{FE0F}w", // VS16 + emoji mix
            "A\u{0301}B\u{0302}C\u{0303}D",                 // combining marks
        ];
        for s in inputs {
            for budget in 0..=visible_width(s) + 2 {
                let tail = tail_by_width(s, budget);
                let w = visible_width(tail);
                assert!(
                    w <= budget,
                    "tail_by_width({s:?}, {budget}) = {tail:?} (width {w}) exceeds budget",
                );
            }
        }
    }
}

#[cfg(test)]
mod tail_window_tests {
    //! Integration coverage for the tail-window projection of the live
    //! partial row. The visible behavior we promise to streaming hosts:
    //!
    //! - While the partial fits, output bytes are byte-identical to the
    //!   pre-tail-window fast path (no flicker, no extra escapes).
    //! - The instant the partial would overflow the row, the renderer
    //!   switches to `\r\x1b[K` + pad + dim `…` + tail-window and stays
    //!   in that mode until the next newline flush.
    //! - Resize, CJK, VS-16, and combining marks all behave: the row is
    //!   always exactly one row tall and never overflows the budget.
    use super::*;

    fn strip_ansi(text: &str) -> String {
        let plain = ansi_re().replace_all(text, "");
        plain.replace('\r', "")
    }

    const DIM_MARK: &str = "\x1b[2m…\x1b[0m";

    #[test]
    fn short_partial_takes_fast_path_no_dim_marker() {
        // Budget is large. The partial fits → exact same byte stream as
        // pre-0.3.4 behavior, no `\r\x1b[K`, no dim marker.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(80);
        let mut out = Vec::<u8>::new();
        r.write_chunk("hello", &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(!s.contains(DIM_MARK), "no dim marker when fitting");
        assert!(!s.contains("\x1b[K"), "no row-clear when fitting");
        assert!(!r.partial_overflowed_for_tests());
    }

    #[test]
    fn overflow_renders_single_row_with_dim_marker_and_tail() {
        // pad(2) + 26 letters at width 20 → budget = 18.
        // Buffer size 26 > 18 → tail-window: pad + dim `…` + 17 tail cells.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(20);
        let mut out = Vec::<u8>::new();
        r.write_chunk("abcdefghijklmnopqrstuvwxyz", &mut out)
            .unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains(DIM_MARK), "dim marker present when overflowed");
        // Visible-stripped form must end with the last 17 chars of input.
        let visible = strip_ansi(&s);
        assert!(
            visible.ends_with("jklmnopqrstuvwxyz"),
            "tail should be the rightmost 17 cells. Got {visible:?}",
        );
        assert_eq!(r.partial_rows_for_tests(), 0);
        assert!(r.partial_overflowed_for_tests());
    }

    #[test]
    fn tail_window_slides_left_as_tokens_arrive() {
        // First chunk fills the row exactly. Second pushes us into
        // overflow with a sliding tail. Verify the tail shifts.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(20); // budget = 18
        let mut out = Vec::<u8>::new();
        r.write_chunk("abcdefghijklmnopqr", &mut out).unwrap(); // 18 cells, fits
        out.clear();

        r.write_chunk("st", &mut out).unwrap();
        let s1 = String::from_utf8(out).unwrap();
        assert!(s1.contains(DIM_MARK));
        let v1 = strip_ansi(&s1);
        assert!(
            v1.ends_with("defghijklmnopqrst"),
            "first overflow tail: {v1:?}"
        );

        let mut out = Vec::<u8>::new();
        r.write_chunk("uv", &mut out).unwrap();
        let s2 = String::from_utf8(out).unwrap();
        let v2 = strip_ansi(&s2);
        assert!(
            v2.ends_with("fghijklmnopqrstuv"),
            "second overflow tail: {v2:?}"
        );
    }

    #[test]
    fn resize_wider_after_overflow_renders_full_buffer() {
        // Buffer overflowed at width 20; widen to width 80; next token
        // should fit again and the overflow flag should clear.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(20);
        let mut out = Vec::<u8>::new();
        r.write_chunk("abcdefghijklmnopqrstuvwxyz", &mut out)
            .unwrap();
        assert!(r.partial_overflowed_for_tests());

        r.set_term_width_override_for_tests(80);
        let mut out = Vec::<u8>::new();
        // Even a 1-byte token after a resize-wider should drop back to
        // the no-truncation rendering.
        r.write_chunk("!", &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(!s.contains(DIM_MARK), "no dim marker after partial refits");
        let visible = strip_ansi(&s);
        // The new repaint contains the full buffer.
        assert!(visible.contains("abcdefghijklmnopqrstuvwxyz!"));
        assert!(!r.partial_overflowed_for_tests());
    }

    #[test]
    fn cjk_buffer_overflow_keeps_clusters_intact_in_tail() {
        // Each kanji is 2 cells. Width 10 → budget 8. Write 10 kanji
        // (20 cells) → overflow, tail of 7 cells (budget-1 for marker)
        // → drop clusters from the left until 7-cells suffix fits.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(10);
        let mut out = Vec::<u8>::new();
        r.write_chunk("日本語日本語日本語日", &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains(DIM_MARK));
        let visible = strip_ansi(&s);
        // Find the dim marker boundary and check the tail.
        let mark_pos = visible.find('…').expect("marker in stripped output");
        let tail: String = visible[mark_pos + '…'.len_utf8()..].to_string();
        // No orphan kanji bytes. Visible_width of the tail must be even
        // and `<= 7` (one less than budget for the marker cell).
        let w = visible_width(&tail);
        assert!(w <= 7, "tail width {w} exceeds 7 for {tail:?}");
        assert_eq!(w % 2, 0, "kanji clusters never split (odd width)");
    }

    #[test]
    fn vs16_emoji_at_tail_boundary_stays_intact() {
        // "x⚠️y..." with VS-16. Budget tuned so the cluster lands on
        // the boundary. We must not orphan VS-16 onto the tail.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(8); // budget 6
        let mut out = Vec::<u8>::new();
        // pad(2) + "ab\u{26A0}\u{FE0F}cdef" = 2 + 1+1+2+1+1+1+1 = 10 cells.
        r.write_chunk("ab\u{26A0}\u{FE0F}cdef", &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let visible = strip_ansi(&s);
        // No bare VS-16 ever appears right after the dim marker.
        let mark_pos = visible.find('…').expect("marker present");
        let after_mark = &visible[mark_pos + '…'.len_utf8()..];
        assert!(
            !after_mark.starts_with('\u{FE0F}'),
            "VS-16 orphaned at tail start: {after_mark:?}",
        );
    }

    #[test]
    fn budget_smaller_than_marker_emits_pad_only_no_panic() {
        // Pathological: pad width >= terminal width. We expect a safe
        // no-op render with pad emitted and the overflow flag NOT
        // latched (so a widen-resize repaints from scratch).
        let mut r = StreamingMarkdownRenderer::new(10, false, true);
        r.set_term_width_override_for_tests(10);
        let mut out = Vec::<u8>::new();
        r.write_chunk("anything", &mut out).unwrap();
        // No panic, no infinite loop. partial buffer still holds the
        // content for the eventual newline flush.
        assert_eq!(r.partial, "anything");
        assert!(!r.partial_overflowed_for_tests());
    }

    #[test]
    fn finish_after_overflow_renders_styled_full_paragraph() {
        // The whole point of the live row being a *preview*: when the
        // newline (or EOF / finish) lands, the canonical render is the
        // full styled paragraph, nothing should be missing from the
        // buffer just because the live row was truncated.
        let mut r = StreamingMarkdownRenderer::new(2, false, true);
        r.set_term_width_override_for_tests(20);
        let mut out = Vec::<u8>::new();
        let long: String = "x".repeat(60);
        r.write_chunk(&long, &mut out).unwrap();
        assert!(r.partial_overflowed_for_tests());
        out.clear();

        r.finish(&mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let visible = strip_ansi(&s);
        // All 60 x's were committed.
        assert!(
            visible.contains(&"x".repeat(60)),
            "full paragraph rendered on finish. Got {visible:?}",
        );
        // Buffer drained and counters reset.
        assert!(r.partial.is_empty());
        assert!(!r.partial_overflowed_for_tests());
    }
}

#[cfg(test)]
mod duplicate_line_commit_tests {
    //! Regression coverage for the "response duplicated in scrollback" bug.
    //!
    //! While streaming, the trailing partial row is drawn as raw, unstyled
    //! bytes. At commit (a `\n`, or `finish()` at EOF) the renderer used to
    //! ALWAYS erase that row with `\r\x1b[K` and re-emit the styled render —
    //! even for plain prose, where the styled render is byte-identical to
    //! what is already on screen. A bare terminal hides the redundant
    //! reprint via the in-place erase, but a host that pins its own live
    //! area below the stream (an inline-redraw compositor) cannot tell the
    //! `\r\x1b[K` cancelled the first copy and renders the line twice. It
    //! bit reasoning models whose final content block has no trailing
    //! newline, so `finish()` triggers the commit.
    //!
    //! The fix: when the styled render (minus trailing `\n`) equals the raw
    //! bytes already on screen, emit a bare `\n` and skip the erase+reprint.
    //! Lines that actually change under styling still take the reprint path.

    use super::*;

    fn out_string(r: &mut StreamingMarkdownRenderer, input: &str) -> String {
        let mut out = Vec::<u8>::new();
        // Stream the whole input as one chunk, then EOF-commit.
        r.write_chunk(input, &mut out).unwrap();
        r.finish(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn plain_prose_eof_commit_emits_no_erase_and_no_duplicate() {
        // The exact shape of the reported bug: a short greeting with no
        // trailing newline, committed by finish() at EOF.
        let mut r = StreamingMarkdownRenderer::new(0, false, true);
        r.set_term_width_override_for_tests(80);
        let s = out_string(&mut r, "Hey! What can I help you with?");

        assert!(
            !s.contains("\r\x1b[K"),
            "no in-place erase for an unchanged plain line; got {s:?}"
        );
        assert_eq!(
            s.matches("Hey! What can I help you with?").count(),
            1,
            "greeting must appear exactly once; got {s:?}"
        );
        // The line is terminated so the next output starts on its own row.
        assert!(
            s.ends_with('\n'),
            "committed line ends with a newline: {s:?}"
        );
    }

    #[test]
    fn plain_prose_newline_commit_emits_no_erase() {
        // Same content, but the producer ends with `\n`. The newline path
        // must also skip the erase+reprint (parts[0] is empty → the drawn
        // row already equals the whole committed line).
        let mut r = StreamingMarkdownRenderer::new(0, false, true);
        r.set_term_width_override_for_tests(80);
        let mut out = Vec::<u8>::new();
        r.write_chunk("Hey! What can I help you with?", &mut out)
            .unwrap();
        r.write_chunk("\n", &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();

        assert!(
            !s.contains("\r\x1b[K"),
            "no in-place erase for an unchanged plain line on newline commit; got {s:?}"
        );
        assert_eq!(s.matches("Hey! What can I help you with?").count(), 1);
    }

    #[test]
    fn styled_line_still_reprints_on_commit() {
        // A line that changes under styling (bold markup) MUST take the
        // erase+reprint path: the raw `**world**` on screen has to be
        // replaced with the styled render.
        let mut r = StreamingMarkdownRenderer::new(0, false, true);
        r.set_term_width_override_for_tests(80);
        let s = out_string(&mut r, "hello **world** now");

        assert!(
            s.contains("\r\x1b[K"),
            "a line that restyles must erase the raw partial first; got {s:?}"
        );
        // Everything after the erase is the canonical styled render: bold SGR
        // present, and the raw `**world**` markup replaced. (The raw markup
        // legitimately appears BEFORE the `\r\x1b[K` — that's the preview row
        // the erase cancels — so only the post-erase segment is asserted.)
        let after_erase = s.rsplit("\r\x1b[K").next().unwrap();
        assert!(after_erase.contains(BOLD), "bold styling applied: {s:?}");
        assert!(
            !after_erase.contains("**world**"),
            "raw markup replaced by styled render after erase: {s:?}"
        );
    }

    #[test]
    fn leading_space_stripped_line_still_reprints() {
        // A paragraph with 1-3 leading spaces is stripped on render, so the
        // styled output differs from the raw drawn bytes → must reprint.
        let mut r = StreamingMarkdownRenderer::new(0, false, true);
        r.set_term_width_override_for_tests(80);
        let s = out_string(&mut r, "   indented prose");
        assert!(
            s.contains("\r\x1b[K"),
            "leading-space strip changes the line → reprint required; got {s:?}"
        );
    }

    #[test]
    fn overflowed_partial_still_reprints_full_paragraph() {
        // When the partial outgrew the row (tail-window latched), the drawn
        // row is only a preview, never the whole line, so the fast path must
        // NOT engage: finish() has to erase and render the full paragraph.
        let mut r = StreamingMarkdownRenderer::new(0, false, true);
        r.set_term_width_override_for_tests(20);
        let long: String = "z".repeat(60);
        let mut out = Vec::<u8>::new();
        r.write_chunk(&long, &mut out).unwrap();
        assert!(r.partial_overflowed_for_tests());
        out.clear();
        r.finish(&mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let visible = s.replace("\r\x1b[K", "").replace('\r', "");
        let visible = ansi_re().replace_all(&visible, "");
        assert!(
            visible.contains(&"z".repeat(60)),
            "full 60-char paragraph rendered on finish; got {visible:?}"
        );
    }

    #[test]
    fn multiline_chunk_with_trailing_bytes_reprints_first_line() {
        // "abc\ndef": the drawn row is `abc`, but the committed first line is
        // also `abc` (parts[0] == "" only when the chunk STARTS with \n).
        // Here parts[0] is "" is false — wait, split('\n') of "abc\ndef" is
        // ["abc","def"], first_complete = partial("")+"abc". The drawn row is
        // empty (nothing streamed yet) so drawn_matches_source is false and
        // it reprints. This pins that a fresh chunk containing a newline does
        // not spuriously take the skip path.
        let mut r = StreamingMarkdownRenderer::new(0, false, true);
        r.set_term_width_override_for_tests(80);
        let mut out = Vec::<u8>::new();
        r.write_chunk("abc\ndef", &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("abc"));
        assert_eq!(r.partial, "def");
    }
}

#[cfg(test)]
mod wrap_styled_cell_tests {
    //! Regression coverage for the cell-wrap width bug that surfaced as
    //! table rows mis-aligned by ±1 cell when a cell contained an emoji
    //! whose presentation width depends on a Variation Selector (VS15
    //! U+FE0E for text, VS16 U+FE0F for emoji presentation).
    //!
    //! `visible_width` uses `UnicodeWidthStr::width` which inspects the
    //! whole string and applies VS-aware emoji-presentation rules. The
    //! wrap function used to call `UnicodeWidthChar::width` per
    //! codepoint, which can't see the following VS and therefore
    //! disagrees with `visible_width` on the same input. When the
    //! disagreement caused the wrap function to pack one extra glyph
    //! onto a line, `align_cell`'s `saturating_sub` clamped the padding
    //! to zero and the produced row overflowed the column by 1 cell,
    //! pushing the closing `│` off the right edge of the terminal.
    //!
    //! The invariant these tests pin: every line returned by
    //! `wrap_styled_cell(text, width)` must have `visible_width(line)
    //! <= width`. If that holds, `align_cell` always pads correctly.
    use super::*;

    fn assert_lines_fit(text: &str, width: usize) {
        let lines = wrap_styled_cell(text, width);
        for (i, line) in lines.iter().enumerate() {
            let w = visible_width(line);
            assert!(
                w <= width,
                "line {i} (visible_width={w}) exceeds wrap target {width}: {line:?}",
            );
        }
    }

    #[test]
    fn vs16_emoji_with_text_wraps_within_column() {
        // The user-reported failure: "⚠️ Degraded" wrapped at the
        // narrow column it ends up in when an 18-col status table is
        // squeezed by --table-fit. Pre-fix, the wrap function counted
        // ⚠ as 1 cell, VS16 as 0, so a "fits-in-6" check let through
        // a line that was actually 7 cells wide.
        assert_lines_fit("⚠️ Degraded", 6);
        assert_lines_fit("⚠️ Degraded", 5);
        assert_lines_fit("⚠️ Degraded", 4);
        assert_lines_fit("⚠️ Degraded", 3);
    }

    #[test]
    fn vs16_club_suit_wraps_within_column() {
        // The probe-table failure: ♣️ (U+2663 + VS16). VS16 forces
        // emoji presentation → terminal renders 2 cells but
        // UnicodeWidthChar::width('♣') = 1.
        assert_lines_fit("♣️ Black Club", 6);
        assert_lines_fit("♣️ Black Club", 4);
    }

    #[test]
    fn check_mark_with_text_wraps_within_column() {
        // U+2705 has default emoji presentation (no VS16 needed) —
        // UnicodeWidthChar already returns 2 for it, so this case was
        // already correct pre-fix. Pinning it as a non-regression.
        assert_lines_fit("✅ Healthy", 6);
        assert_lines_fit("✅ Healthy", 4);
    }

    #[test]
    fn pause_button_vs16_wraps_within_column() {
        // U+23F8 + VS16 = ⏸️
        assert_lines_fit("⏸️ Paused", 5);
        assert_lines_fit("⏸️ Paused", 4);
    }

    #[test]
    fn ascii_only_baseline_still_wraps_correctly() {
        assert_lines_fit("plain ascii cell content", 10);
        assert_lines_fit("plain ascii cell content", 5);
        assert_lines_fit("plain ascii cell content", 3);
    }

    #[test]
    fn cjk_wraps_within_column() {
        // Non-emoji wide characters (CJK). UnicodeWidthChar already
        // returns 2 for these — guard against accidental regressions.
        assert_lines_fit("日本語 text", 6);
        assert_lines_fit("日本語 text", 4);
    }

    #[test]
    fn vs16_alone_in_cell_wraps_within_column() {
        // Just the emoji + VS16, no trailing text.
        assert_lines_fit("⚠️", 3);
        assert_lines_fit("⚠️", 2);
        assert_lines_fit("♣️", 3);
        assert_lines_fit("♣️", 2);
    }

    #[test]
    fn vs16_at_word_boundary_keeps_glyph_intact() {
        // The wrap atomizes glyphs; VS16 must travel with its base
        // codepoint, never broken off onto the next line. We can't
        // easily check "VS16 stayed with ⚠" by inspecting the line
        // string (visible_width strips it as zero-width), so we check
        // the byte sequence directly.
        let lines = wrap_styled_cell("⚠️ Degraded", 4);
        // The first line must contain the full ⚠️ sequence (U+26A0
        // followed by U+FE0F), not ⚠ alone with VS16 orphaned onto
        // the next line.
        let warn_with_vs = "\u{26A0}\u{FE0F}";
        assert!(
            lines.iter().any(|l| l.contains(warn_with_vs)),
            "expected at least one line to contain the full ⚠️ sequence; got {lines:?}"
        );
        // No line should start with a bare VS16.
        for line in &lines {
            assert!(
                !line.starts_with('\u{FE0F}'),
                "VS16 was orphaned onto a continuation line: {lines:?}"
            );
        }
    }
}

#[cfg(test)]
mod wrap_styled_tests {
    //! `wrap_styled(text, first, next)` gives row 1 a budget of `first`
    //! cells and every later row a budget of `next` cells (`--wrap`).
    use super::*;

    const TEXT: &str = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda";

    #[test]
    fn first_and_next_budgets_are_honored() {
        let rows = wrap_styled(TEXT, 12, 24);
        assert!(rows.len() > 2, "{rows:?}");
        assert!(visible_width(&rows[0]) <= 12, "{rows:?}");
        for row in &rows[1..] {
            assert!(visible_width(row) <= 24, "{rows:?}");
        }
        // Row 2 must use the wider budget, not the first-row budget.
        assert!(visible_width(&rows[1]) > 12, "{rows:?}");
    }

    #[test]
    fn rows_have_no_trailing_spaces() {
        for row in wrap_styled(TEXT, 11, 17) {
            let plain = ansi_re().replace_all(&row, "");
            assert!(!plain.ends_with(' '), "{row:?}");
        }
    }

    #[test]
    fn equal_budgets_match_wrap_styled_cell() {
        assert_eq!(wrap_styled(TEXT, 15, 15), wrap_styled_cell(TEXT, 15));
    }
}
