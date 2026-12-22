mod support;

use mdstream::renderer::StreamingMarkdownRenderer;
use support::strip_ansi;

#[test]
fn renders_inline_markdown_and_rules() {
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);
    // Pin width so the thematic-break rule is deterministic regardless of
    // whether the test harness runs attached to a TTY.
    renderer.set_term_width_override_for_tests(40);

    let styled = strip_ansi(&renderer.render_line(
        "***both*** **bold** *italic* ~~gone~~ `code` <https://a.test> https://b.test\n",
    ));
    let rule = strip_ansi(&renderer.render_line("---\n"));

    assert_eq!(
        styled,
        "both bold italic gone code https://a.test https://b.test\n"
    );
    assert_eq!(rule, "────────────────────────────────────────\n");
}

#[test]
fn inline_code_uses_foreground_only_style() {
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);

    let rendered = renderer.render_line("`code`\n");

    assert!(!rendered.contains("\x1b[48;"));
    assert!(rendered.contains("\x1b[38;2;180;140;255m"));
    assert_eq!(strip_ansi(&rendered), "code\n");
}

#[test]
fn bare_url_skips_when_preceded_by_word_or_slash() {
    // Python `_BARE_URL_RE` at mdstream.py:149 carries `(?<![\w/])` to avoid
    // linkifying URLs that abut a word character or `/` on the left. The Rust
    // `regex` crate has no lookbehind, so the equivalent guard lives in
    // `format_inline` as a manual pre-match byte check.
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);

    let glued = renderer.render_line("xhttps://example.com\n");
    // Stripped output should be byte-identical to the input (no styling applied).
    assert_eq!(strip_ansi(&glued), "xhttps://example.com\n");
    // And no ANSI escape sequences should have been injected at all.
    assert!(
        !glued.contains('\x1b'),
        "expected no ANSI escapes, got: {glued:?}"
    );

    let path_glued = renderer.render_line("/foo/https://example.com\n");
    assert_eq!(strip_ansi(&path_glued), "/foo/https://example.com\n");
    assert!(
        !path_glued.contains('\x1b'),
        "expected no ANSI escapes, got: {path_glued:?}"
    );
}

#[test]
fn bare_url_still_formats_after_whitespace_or_at_start() {
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);

    // Leading-space case: should still get ANSI styling.
    let leading_space = renderer.render_line("see https://example.com now\n");
    assert!(
        leading_space.contains('\x1b'),
        "expected ANSI styling around the URL, got: {leading_space:?}"
    );
    assert_eq!(strip_ansi(&leading_space), "see https://example.com now\n");

    // Start-of-line case: should still get ANSI styling.
    let start_of_line = renderer.render_line("https://example.com\n");
    assert!(
        start_of_line.contains('\x1b'),
        "expected ANSI styling around the URL, got: {start_of_line:?}"
    );
    assert_eq!(strip_ansi(&start_of_line), "https://example.com\n");
}

#[test]
fn nested_stash_does_not_leak_placeholder_markers() {
    // `apply_escapes` stashes backslash escapes first, then `code_span_re`
    // stashes the wrapping code span whose value contains the inner escape
    // placeholder keys. `restore_placeholders` used to iterate forward, so by
    // the time it expanded the outer code-span placeholder, it had already
    // moved past the inner escape placeholders and never re-visited them.
    // The result: literal `\u{0}MDSTREAM0\u{0}` markers in the output, which
    // most terminals display as the visible ASCII `MDSTREAM0`.
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);

    let rendered = renderer.render_line("`\\| h \\|`\n");

    assert!(
        !rendered.contains('\u{0}'),
        "NUL-bracketed placeholder key leaked into output: {rendered:?}"
    );
    assert!(
        !rendered.contains("MDSTREAM"),
        "literal MDSTREAM marker leaked into output: {rendered:?}"
    );
    assert_eq!(strip_ansi(&rendered), "| h |\n");
}

#[test]
fn nested_stash_survives_link_with_bold_code_escape() {
    // Stress four levels of stashing: a link whose label contains bold which
    // contains a code span which contains an escaped pipe.
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);

    let rendered = renderer.render_line("[**`\\|`**](https://example.com)\n");

    assert!(
        !rendered.contains('\u{0}'),
        "placeholder key leaked: {rendered:?}"
    );
    assert!(
        !rendered.contains("MDSTREAM"),
        "literal MDSTREAM marker leaked: {rendered:?}"
    );
    // The link label should still contain the resolved pipe character.
    let plain = strip_ansi(&rendered);
    assert!(
        plain.contains('|'),
        "pipe lost during nested stash resolution: {plain:?}"
    );
    assert!(plain.contains("https://example.com"), "URL lost: {plain:?}");
}

#[test]
fn renders_links_images_and_escapes() {
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);

    let image = strip_ansi(&renderer.render_line("![Alt](https://example.com/image.png)\n"));
    let link = strip_ansi(&renderer.render_line("[OpenAI](https://openai.com)\n"));
    let escaped = strip_ansi(&renderer.render_line("\\*not italic\\* and https://example.com\n"));

    assert_eq!(image, "Image: Alt (https://example.com/image.png)\n");
    assert_eq!(link, "OpenAI (https://openai.com)\n");
    assert_eq!(escaped, "*not italic* and https://example.com\n");
}

#[test]
fn decodes_basic_html_entities() {
    let mut renderer = StreamingMarkdownRenderer::new(0, true, true);

    let rendered = strip_ansi(
        &renderer
            .render_line("**A**&nbsp;&amp;&nbsp;&lt;tag&gt;&nbsp;&quot;x&quot;&nbsp;&#39;y&#39;\n"),
    );

    // &nbsp; decodes to a real non-breaking space (U+00A0), matching HTML.
    assert_eq!(
        rendered,
        "A\u{00A0}&\u{00A0}<tag>\u{00A0}\"x\"\u{00A0}'y'\n"
    );
}

// ===========================================================================
// Batch D: nested inline styles must use attribute-specific OFF codes, not a
// blanket reset, so an inner span closing does not strip the outer style from
// the text that follows it on the same line.
// ===========================================================================

fn render(md: &str) -> String {
    let mut r = StreamingMarkdownRenderer::new(0, true, true);
    r.render_line(md)
}

#[test]
fn bold_inside_italic_keeps_italic_after_inner_span() {
    // *a **b** c* : after **b** closes, " c" must still be italic.
    let raw = render("*a **b** c*\n");
    // find the trailing " c" and confirm italic (ESC[3m) is still active,
    // i.e. no full reset (ESC[0m) appears before it that isn't re-opened.
    let idx = raw.find(" c").expect("missing ' c'");
    let before = &raw[..idx];
    // italic opened, and not terminated by a full reset before " c"
    assert!(before.contains("\x1b[3m"), "italic never opened: {raw:?}");
    assert!(
        !before[before.rfind("\x1b[3m").unwrap()..].contains("\x1b[0m"),
        "full reset clobbered italic before ' c': {raw:?}"
    );
}

#[test]
fn italic_inside_bold_keeps_bold_after_inner_span() {
    let raw = render("**a *b* c**\n");
    let idx = raw.find(" c").expect("missing ' c'");
    let before = &raw[..idx];
    assert!(before.contains("\x1b[1m"), "bold never opened: {raw:?}");
    assert!(
        !before[before.rfind("\x1b[1m").unwrap()..].contains("\x1b[0m"),
        "full reset clobbered bold before ' c': {raw:?}"
    );
}

#[test]
fn code_inside_italic_keeps_italic_after_code() {
    let raw = render("*a `b` c*\n");
    let idx = raw.find(" c").expect("missing ' c'");
    let before = &raw[..idx];
    assert!(before.contains("\x1b[3m"), "italic never opened: {raw:?}");
    assert!(
        !before[before.rfind("\x1b[3m").unwrap()..].contains("\x1b[0m"),
        "full reset clobbered italic before ' c': {raw:?}"
    );
}

#[test]
fn strike_inside_bold_keeps_bold_after_strike() {
    let raw = render("**a ~~b~~ c**\n");
    let idx = raw.find(" c").expect("missing ' c'");
    let before = &raw[..idx];
    assert!(before.contains("\x1b[1m"), "bold never opened: {raw:?}");
    assert!(
        !before[before.rfind("\x1b[1m").unwrap()..].contains("\x1b[0m"),
        "full reset clobbered bold before ' c': {raw:?}"
    );
}

// ===========================================================================
// Batch B+C: emphasis must support `_` delimiters AND honor CommonMark
// flanking (a `*`/`_` adjacent to whitespace on the "inside" cannot open/close,
// so math like `2*3` and spaced `a * b` stay literal). `_` additionally cannot
// open/close intra-word.
// ===========================================================================

#[test]
fn underscore_italic_is_styled() {
    let raw = render("_italic_\n");
    assert!(
        raw.contains("\x1b[3m"),
        "underscore italic not styled: {raw:?}"
    );
    assert_eq!(strip_ansi(&raw), "italic\n");
}

#[test]
fn underscore_bold_is_styled() {
    let raw = render("__bold__\n");
    assert!(
        raw.contains("\x1b[1m"),
        "underscore bold not styled: {raw:?}"
    );
    assert_eq!(strip_ansi(&raw), "bold\n");
}

#[test]
fn underscore_bold_italic_is_styled() {
    let raw = render("___x___\n");
    assert!(
        raw.contains("\x1b[1m") && raw.contains("\x1b[3m"),
        "not bolditalic: {raw:?}"
    );
    assert_eq!(strip_ansi(&raw), "x\n");
}

#[test]
fn spaced_asterisks_are_literal_not_emphasis() {
    // 'a * b * c': the '*' are flanked by spaces -> literal, content preserved.
    let raw = render("a * b * c\n");
    assert_eq!(
        strip_ansi(&raw),
        "a * b * c\n",
        "spaced asterisks corrupted: {raw:?}"
    );
    assert!(!raw.contains("\x1b[3m"), "spurious italic: {raw:?}");
}

#[test]
fn asterisks_between_digits_preserve_all_text() {
    // Per CommonMark (ex356 `5*6*78` -> `5<em>6</em>78`), `*` between digits
    // DOES flank and form emphasis, so `2*3 ... 4*5` legitimately emphasizes
    // the span between the two asterisks. The property that must always hold
    // is NO TEXT LOSS: every digit and word survives, only the matched `*`
    // pair is consumed.
    let raw = render("2*3 = 6 and 4*5 = 20\n");
    let plain = strip_ansi(&raw);
    for tok in ["2", "3 = 6 and 4", "5 = 20"] {
        assert!(plain.contains(tok), "lost text {tok:?}: {plain:?}");
    }
    // exactly the two matched asterisks consumed, none leaked as literal text
    assert!(!plain.contains('*'), "literal asterisk leaked: {plain:?}");
}

#[test]
fn intraword_underscore_is_literal() {
    let raw = render("foo_bar_baz\n");
    assert_eq!(
        strip_ansi(&raw),
        "foo_bar_baz\n",
        "intraword underscore emphasized: {raw:?}"
    );
    assert!(!raw.contains("\x1b[3m"), "spurious italic: {raw:?}");
}

#[test]
fn asterisk_emphasis_still_works() {
    let raw = render("*italic* and **bold**\n");
    assert!(
        raw.contains("\x1b[3m") && raw.contains("\x1b[1m"),
        "asterisk emphasis broke: {raw:?}"
    );
    assert_eq!(strip_ansi(&raw), "italic and bold\n");
}

#[test]
fn intraword_asterisk_emphasis_works() {
    // foo*bar* : '*' can open/close intra-word for asterisks (unlike '_').
    let raw = render("foo*bar*\n");
    assert_eq!(strip_ansi(&raw), "foobar\n");
    assert!(
        raw.contains("\x1b[3m"),
        "intraword asterisk emphasis lost: {raw:?}"
    );
}

#[test]
fn unmatched_asterisk_run_stays_literal() {
    let raw = render("foo *****\n");
    assert_eq!(
        strip_ansi(&raw),
        "foo *****\n",
        "unmatched run mangled: {raw:?}"
    );
}

// ===========================================================================
// Batch F: backslash escapes apply to ALL ASCII punctuation (CommonMark §2.4).
// Batch G: numeric (&#NN; / &#xNN;) and the common named entities decode.
// ===========================================================================

#[test]
fn backslash_escapes_all_ascii_punctuation() {
    // ex12 class: every ASCII-punct escape drops the backslash, char stays.
    let raw = render("\\$ \\% \\& \\/ \\: \\; \\< \\= \\? \\@ \\^\n");
    assert_eq!(
        strip_ansi(&raw),
        "$ % & / : ; < = ? @ ^\n",
        "escape leak: {raw:?}"
    );
}

#[test]
fn backslash_before_non_punct_is_literal() {
    // A backslash before a non-punctuation char is a literal backslash.
    let raw = render("\\a\\9\n");
    assert_eq!(strip_ansi(&raw), "\\a\\9\n", "wrongly stripped: {raw:?}");
}

#[test]
fn numeric_decimal_entity_decodes() {
    let raw = render("&#35; &#65;\n");
    assert_eq!(
        strip_ansi(&raw),
        "# A\n",
        "decimal entity not decoded: {raw:?}"
    );
}

#[test]
fn numeric_hex_entity_decodes() {
    let raw = render("&#x40; &#X23;\n");
    assert_eq!(strip_ansi(&raw), "@ #\n", "hex entity not decoded: {raw:?}");
}

#[test]
fn common_named_entities_decode() {
    let raw = render("&copy; &reg; &mdash; &hellip;\n");
    let plain = strip_ansi(&raw);
    assert!(plain.contains('\u{00A9}'), "&copy; not decoded: {plain:?}");
    assert!(plain.contains('\u{00AE}'), "&reg; not decoded: {plain:?}");
    assert!(plain.contains('\u{2014}'), "&mdash; not decoded: {plain:?}");
}

#[test]
fn existing_basic_entities_still_work() {
    let raw = render("&amp; &lt; &gt; &quot; &#39;\n");
    assert_eq!(strip_ansi(&raw), "& < > \" '\n");
}

// ===========================================================================
// Batch L: link titles must not leak into the shown URL; email autolinks.
// ===========================================================================

#[test]
fn link_title_not_shown_in_url() {
    let raw = render("[text](/url \"the title\")\n");
    let plain = strip_ansi(&raw);
    assert!(plain.contains("text"), "label missing: {plain:?}");
    assert!(
        !plain.contains("the title"),
        "title leaked into output: {plain:?}"
    );
    assert!(!plain.contains('"'), "quote leaked: {plain:?}");
}

#[test]
fn link_without_title_unchanged() {
    let raw = render("[text](/url)\n");
    let plain = strip_ansi(&raw);
    assert!(
        plain.contains("text") && plain.contains("/url"),
        "link broke: {plain:?}"
    );
}

#[test]
fn email_autolink_is_styled() {
    let raw = render("<foo@bar.com>\n");
    let plain = strip_ansi(&raw);
    assert_eq!(
        plain, "foo@bar.com\n",
        "email autolink not unwrapped: {plain:?}"
    );
    assert!(raw.contains('\x1b'), "email autolink not styled: {raw:?}");
}

#[test]
fn namespaced_tag_is_not_an_autolink() {
    let line = "<ma::agent::policy>Current local time</ma::agent::policy>\n";
    assert_eq!(render(line), line);
}

#[test]
fn namespaced_tag_variants_stay_literal_while_uri_autolinks_still_style() {
    for literal in ["<ma::emit::output/>\n", "<my-ns::tag>\n", "<std::string>\n"] {
        assert_eq!(render(literal), literal, "tag was rewritten: {literal:?}");
    }

    for (input, expected) in [
        ("<https://example.com>\n", "https://example.com\n"),
        ("<mailto:a@b.test>\n", "mailto:a@b.test\n"),
        ("<urn:isbn:0451450523>\n", "urn:isbn:0451450523\n"),
    ] {
        let raw = render(input);
        assert_eq!(strip_ansi(&raw), expected, "autolink broken: {raw:?}");
        assert!(raw.contains('\x1b'), "autolink not styled: {raw:?}");
    }
}
