use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// Configurable text preprocessing pipeline executed before dispatching translation requests.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextCleanOptions {
    /// Merge hard single line-breaks (e.g. from PDFs or terminal captures) while preserving paragraphs.
    #[serde(default = "default_true")]
    pub merge_line_breaks: bool,
    /// Split programming identifiers (`camelCase`, `snake_case`, `kebab-case`) into words.
    #[serde(default)]
    pub split_identifiers: bool,
    /// Collapse redundant horizontal whitespace inside lines.
    #[serde(default = "default_true")]
    pub normalize_whitespace: bool,
    /// Trim leading and trailing whitespace.
    #[serde(default = "default_true")]
    pub trim: bool,
}

const fn default_true() -> bool {
    true
}

impl Default for TextCleanOptions {
    fn default() -> Self {
        Self {
            merge_line_breaks: true,
            split_identifiers: false,
            normalize_whitespace: true,
            trim: true,
        }
    }
}

/// Single-pass line-ending normalization (`\r\n` and `\r` -> `\n`), zero-copy when no `\r` exists.
fn normalize_line_endings(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&b'\r') {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push_str(&input[seg_start..i]);
            out.push('\n');
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            seg_start = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&input[seg_start..]);
    Cow::Owned(out)
}

/// Cleans raw input text according to `opts`.
pub fn clean_text(input: &str, opts: &TextCleanOptions) -> String {
    // 1. Strip UTF-8 BOM and normalize line endings to `\n` in at most one pass.
    let stripped = input.trim_start_matches('\u{feff}');
    let normalized = normalize_line_endings(stripped);

    // 2. Optionally merge single line-breaks within paragraphs.
    let mut text = if opts.merge_line_breaks {
        merge_hard_line_breaks(&normalized)
    } else {
        normalized.into_owned()
    };

    // 3. Optionally split code identifiers.
    if opts.split_identifiers {
        text = split_code_identifiers(&text);
    }

    // 4. Optionally collapse horizontal whitespace per line.
    if opts.normalize_whitespace {
        text = normalize_horizontal_whitespace(&text);
    }

    if opts.trim {
        let trimmed = text.trim();
        if trimmed.len() != text.len() {
            text = trimmed.to_string();
        }
    }

    text
}

const fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x303F
            | 0x3040..=0x309F
            | 0x30A0..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

/// Returns `(fence_char, fence_len)` if `trimmed` starts a `CommonMark` fenced code block.
fn parse_code_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

fn is_closing_code_fence(trimmed: &str, marker: (char, usize)) -> bool {
    let count = trimmed.chars().take_while(|&c| c == marker.0).count();
    count >= marker.1 && trimmed[count * marker.0.len_utf8()..].trim().is_empty()
}

fn is_markdown_structural_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    // ATX heading (`# `, `## `, ... up to 6 `#`)
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
            return true;
        }
    }
    // Blockquote or table row
    if trimmed.starts_with('>') || trimmed.starts_with('|') {
        return true;
    }
    // Unordered list item (`- `, `* `, `+ `)
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    // Ordered list item (`1. `, `2) `)
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if rest.starts_with(". ") || rest.starts_with(") ") {
            return true;
        }
    }
    // Horizontal rule (`---`, `***`, `___`) — zero-allocation check.
    let first_byte = trimmed.as_bytes()[0];
    if matches!(first_byte, b'-' | b'*' | b'_') {
        let marker = char::from(first_byte);
        let mut count = 0usize;
        let mut all_match = true;
        for ch in trimmed.chars() {
            if ch.is_whitespace() {
                continue;
            }
            if ch == marker {
                count += 1;
            } else {
                all_match = false;
                break;
            }
        }
        if all_match && count >= 3 {
            return true;
        }
    }
    // Single-line display math (`$$...$$` or `\[...\]`)
    (trimmed.starts_with("$$") && trimmed.ends_with("$$") && trimmed.len() >= 4)
        || (trimmed.starts_with("\\[") && trimmed.ends_with("\\]") && trimmed.len() >= 4)
}

/// Merges single `\n` breaks inside plain prose paragraphs while preserving blank-line paragraph
/// breaks as well as Markdown structures (headings, lists, tables, blockquotes, fenced code
/// blocks) and display math blocks (`$$...$$`, `\[...\]`).
/// Handles PDF word hyphenation (`trans-\nlation` -> `translation`) and avoids inserting
/// spaces between CJK characters.
fn merge_hard_line_breaks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut has_output = false;
    let mut prose_lines: Vec<&str> = Vec::with_capacity(8);
    let mut code_fence: Option<(char, usize)> = None;
    let mut in_dollar_math = false;
    let mut in_bracket_math = false;
    let mut pending_blank = false;

    let push_line = |out: &mut String, has_output: &mut bool, line: &str| {
        if *has_output {
            out.push('\n');
        }
        out.push_str(line);
        *has_output = true;
    };

    let flush_prose = |prose: &mut Vec<&str>,
                       out: &mut String,
                       has_output: &mut bool,
                       blank: &mut bool| {
        if !prose.is_empty() {
            if *blank && *has_output {
                out.push('\n');
            }
            *blank = false;
            if *has_output {
                out.push('\n');
            }
            append_joined_paragraph_lines(out, prose);
            *has_output = true;
            prose.clear();
        }
    };

    for raw_line in input.split('\n') {
        let line = raw_line.trim_end();
        let trimmed = line.trim();

        // Inside a fenced code block or multi-line display math block: preserve verbatim.
        if let Some(marker) = code_fence {
            push_line(&mut out, &mut has_output, line);
            if is_closing_code_fence(trimmed, marker) {
                code_fence = None;
            }
            continue;
        }
        if in_dollar_math {
            push_line(&mut out, &mut has_output, line);
            if trimmed == "$$" || (trimmed.ends_with("$$") && !trimmed.starts_with("$$")) {
                in_dollar_math = false;
            }
            continue;
        }
        if in_bracket_math {
            push_line(&mut out, &mut has_output, line);
            if trimmed == "\\]" || trimmed.ends_with("\\]") {
                in_bracket_math = false;
            }
            continue;
        }

        if trimmed.is_empty() {
            flush_prose(&mut prose_lines, &mut out, &mut has_output, &mut pending_blank);
            if has_output {
                pending_blank = true;
            }
            continue;
        }

        // Opening fenced code block
        if let Some(marker) = parse_code_fence(trimmed) {
            flush_prose(&mut prose_lines, &mut out, &mut has_output, &mut pending_blank);
            if pending_blank && has_output {
                out.push('\n');
                pending_blank = false;
            }
            push_line(&mut out, &mut has_output, line);
            code_fence = Some(marker);
            continue;
        }

        // Opening multi-line `$$` display math block
        if trimmed == "$$" || (trimmed.starts_with("$$") && !trimmed[2..].contains("$$")) {
            flush_prose(&mut prose_lines, &mut out, &mut has_output, &mut pending_blank);
            if pending_blank && has_output {
                out.push('\n');
                pending_blank = false;
            }
            push_line(&mut out, &mut has_output, line);
            in_dollar_math = true;
            continue;
        }

        // Opening multi-line `\[` display math block
        if trimmed == "\\[" || (trimmed.starts_with("\\[") && !trimmed[2..].contains("\\]")) {
            flush_prose(&mut prose_lines, &mut out, &mut has_output, &mut pending_blank);
            if pending_blank && has_output {
                out.push('\n');
                pending_blank = false;
            }
            push_line(&mut out, &mut has_output, line);
            in_bracket_math = true;
            continue;
        }

        // Structural Markdown line (heading, list, quote, table, hr, single-line display math)
        if is_markdown_structural_line(trimmed) {
            flush_prose(&mut prose_lines, &mut out, &mut has_output, &mut pending_blank);
            if pending_blank && has_output {
                out.push('\n');
                pending_blank = false;
            }
            push_line(&mut out, &mut has_output, line);
            continue;
        }

        prose_lines.push(line);
    }

    flush_prose(&mut prose_lines, &mut out, &mut has_output, &mut pending_blank);
    out
}

fn append_joined_paragraph_lines(out: &mut String, lines: &[&str]) {
    let start_len = out.len();
    for raw_line in lines {
        let line = raw_line.trim_start();
        if line.is_empty() {
            continue;
        }
        if out.len() == start_len {
            out.push_str(line);
            continue;
        }

        let segment = &out[start_len..];
        let prev_char = segment.chars().next_back();
        let next_char = line.chars().next();

        // Handle hyphenated word wrap: e.g. "trans-" + "lation" -> "translation"
        if prev_char == Some('-')
            && next_char.is_some_and(|c| c.is_ascii_alphabetic())
            && segment
                .chars()
                .rev()
                .nth(1)
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            out.pop();
        } else if !prev_char.is_some_and(is_cjk) && !next_char.is_some_and(is_cjk) {
            out.push(' ');
        }
        out.push_str(line);
    }
}

/// Removes hard line breaks from OCR text while preserving paragraphs and Markdown.
///
/// Strips the UTF-8 BOM, normalizes line endings, then merges hard single line breaks while
/// preserving blank-line paragraphs and Markdown structures (headings, lists, tables, blockquotes,
/// fenced code blocks and display math blocks).
pub fn remove_line_breaks(input: &str) -> String {
    let stripped = input.trim_start_matches('\u{feff}');
    let normalized = normalize_line_endings(stripped);
    merge_hard_line_breaks(&normalized)
}

const fn is_horizontal_space(ch: char) -> bool {
    ch == ' ' || ch == '\t' || ch == '\u{3000}'
}

/// Returns the byte length of the Markdown structural prefix to preserve for a trimmed line
/// (`## `, `- `, `* `, `+ `, `1. `, `> `, leading `|`), or `None` when the line has no such
/// cleanable prefix.
fn markdown_cleanable_prefix_len(trimmed: &str) -> Option<usize> {
    if trimmed.is_empty() {
        return None;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if rest.is_empty() {
            return Some(hashes);
        }
        if rest.starts_with(' ') || rest.starts_with('\t') {
            return Some(hashes + 1);
        }
        return None;
    }
    if let Some(after) = trimmed.strip_prefix('>') {
        return Some(if after.starts_with(' ') { 2 } else { 1 });
    }
    if trimmed.starts_with('|') {
        return Some(1);
    }
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return Some(2);
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if rest.starts_with(". ") || rest.starts_with(") ") {
            return Some(digits + 2);
        }
    }
    None
}

/// Collapses horizontal whitespace runs inside a single already-trimmed line. Whitespace adjacent
/// to a CJK character is removed entirely (CJK does not need word separation); whitespace between
/// two non-CJK characters collapses to a single ASCII space.
fn collapse_horizontal_spaces_cjk(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if is_horizontal_space(ch) {
            let mut j = i;
            while j < chars.len() && is_horizontal_space(chars[j]) {
                j += 1;
            }
            let prev = out.chars().next_back();
            let next = chars.get(j).copied();
            if prev.is_some_and(is_cjk) || next.is_some_and(is_cjk) {
                // Remove the run entirely.
            } else if prev.is_some() {
                out.push(' ');
            }
            i = j;
        } else {
            out.push(ch);
            i += 1;
        }
    }
    out
}

/// Removes redundant horizontal whitespace from OCR text.
///
/// Fenced code blocks and multi-line math blocks are preserved verbatim; Markdown structural
/// prefixes (`## `, `- `, `> `, table pipes, etc.) keep their leading indentation so rendering
/// stays intact.
pub fn remove_redundant_spaces(input: &str) -> String {
    let stripped = input.trim_start_matches('\u{feff}');
    let normalized = normalize_line_endings(stripped);
    let mut code_fence: Option<(char, usize)> = None;
    let mut in_dollar_math = false;
    let mut in_bracket_math = false;
    let mut out = String::with_capacity(normalized.len());

    for (idx, line) in normalized.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim();

        if let Some(marker) = code_fence {
            if is_closing_code_fence(trimmed, marker) {
                code_fence = None;
            }
            out.push_str(line.trim_end());
            continue;
        }
        if in_dollar_math {
            if trimmed == "$$" || (trimmed.ends_with("$$") && !trimmed.starts_with("$$")) {
                in_dollar_math = false;
            }
            out.push_str(line.trim_end());
            continue;
        }
        if in_bracket_math {
            if trimmed == "\\]" || trimmed.ends_with("\\]") {
                in_bracket_math = false;
            }
            out.push_str(line.trim_end());
            continue;
        }
        if let Some(marker) = parse_code_fence(trimmed) {
            code_fence = Some(marker);
            out.push_str(line.trim_end());
            continue;
        }
        if trimmed == "$$" || (trimmed.starts_with("$$") && !trimmed[2..].contains("$$")) {
            in_dollar_math = true;
            out.push_str(line.trim_end());
            continue;
        }
        if trimmed == "\\[" || (trimmed.starts_with("\\[") && !trimmed[2..].contains("\\]")) {
            in_bracket_math = true;
            out.push_str(line.trim_end());
            continue;
        }

        let indent_len = line.len() - line.trim_start().len();
        let leading_indent = &line[..indent_len];

        if let Some(prefix_len) = markdown_cleanable_prefix_len(trimmed) {
            let prefix = &trimmed[..prefix_len];
            let remainder = trimmed[prefix_len..].trim();
            out.push_str(leading_indent);
            out.push_str(prefix);
            out.push_str(&collapse_horizontal_spaces_cjk(remainder));
            continue;
        }

        if is_markdown_structural_line(trimmed) {
            // Horizontal rule or single-line display math: keep verbatim.
            out.push_str(leading_indent);
            out.push_str(trimmed);
            continue;
        }

        out.push_str(&collapse_horizontal_spaces_cjk(line.trim()));
    }

    out
}

/// Splits `camelCase`, `PascalCase`, `HTTPServer`, `snake_case`, and `kebab-case` tokens.
fn split_code_identifiers(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let mut chars = input.chars().peekable();
    let mut prev: Option<char> = None;

    while let Some(ch) = chars.next() {
        let next = chars.peek().copied();

        if (ch == '_' || ch == '-')
            && prev.is_some_and(char::is_alphanumeric)
            && next.is_some_and(char::is_alphanumeric)
        {
            out.push(' ');
            prev = Some(ch);
            continue;
        }

        // Insert space before uppercase letter in `fooBar` or `HTTPServer` (`P`->`S` before `e`).
        if ch.is_ascii_uppercase() {
            let after_lower_or_digit =
                prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
            let acronym_end = prev.is_some_and(|p| p.is_ascii_uppercase())
                && next.is_some_and(|n| n.is_ascii_lowercase());
            if after_lower_or_digit || acronym_end {
                out.push(' ');
            }
        }

        out.push(ch);
        prev = Some(ch);
    }

    out
}

fn normalize_horizontal_whitespace(input: &str) -> String {
    let mut code_fence: Option<(char, usize)> = None;
    let mut in_dollar_math = false;
    let mut in_bracket_math = false;
    let mut out = String::with_capacity(input.len());

    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim();
        if let Some(marker) = code_fence {
            if is_closing_code_fence(trimmed, marker) {
                code_fence = None;
            }
            out.push_str(line.trim_end());
            continue;
        }
        if in_dollar_math {
            if trimmed == "$$" || (trimmed.ends_with("$$") && !trimmed.starts_with("$$")) {
                in_dollar_math = false;
            }
            out.push_str(line.trim_end());
            continue;
        }
        if in_bracket_math {
            if trimmed == "\\]" || trimmed.ends_with("\\]") {
                in_bracket_math = false;
            }
            out.push_str(line.trim_end());
            continue;
        }
        if let Some(marker) = parse_code_fence(trimmed) {
            code_fence = Some(marker);
            out.push_str(line.trim_end());
            continue;
        }
        if trimmed == "$$" || (trimmed.starts_with("$$") && !trimmed[2..].contains("$$")) {
            in_dollar_math = true;
            out.push_str(line.trim_end());
            continue;
        }
        if trimmed == "\\[" || (trimmed.starts_with("\\[") && !trimmed[2..].contains("\\]")) {
            in_bracket_math = true;
            out.push_str(line.trim_end());
            continue;
        }

        let leading_indent = if is_markdown_structural_line(trimmed) {
            let indent_len = line.len() - line.trim_start().len();
            &line[..indent_len]
        } else {
            ""
        };
        let body = if leading_indent.is_empty() {
            line.trim()
        } else {
            line[leading_indent.len()..].trim_end()
        };

        out.push_str(leading_indent);
        let mut in_space = false;
        for ch in body.chars() {
            if ch == ' ' || ch == '\t' {
                if !in_space {
                    out.push(' ');
                    in_space = true;
                }
            } else {
                out.push(ch);
                in_space = false;
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_pdf_line_breaks_and_hyphenation() {
        let input = "This is a trans-\nlation tool built\nfor speed.\n\nSecond\nparagraph.";
        let cleaned = clean_text(input, &TextCleanOptions::default());
        assert_eq!(
            cleaned,
            "This is a translation tool built for speed.\n\nSecond paragraph."
        );
    }

    #[test]
    fn merges_cjk_lines_without_extra_space() {
        let input = "这是一段被\n强制换行的中文\n句子。";
        let cleaned = clean_text(input, &TextCleanOptions::default());
        assert_eq!(cleaned, "这是一段被强制换行的中文句子。");
    }

    #[test]
    fn splits_code_identifiers_when_enabled() {
        let opts = TextCleanOptions {
            split_identifiers: true,
            ..Default::default()
        };
        assert_eq!(
            clean_text("parseHTTPResponse_with_retry-count", &opts),
            "parse HTTP Response with retry count"
        );
    }

    #[test]
    fn strips_bom_and_normalizes_whitespace() {
        let input = "\u{feff}  hello   \t  world  \r\n  next   line ";
        let cleaned = clean_text(input, &TextCleanOptions::default());
        assert_eq!(cleaned, "hello world next line");
    }

    #[test]
    fn preserves_markdown_and_math_blocks_when_merging_lines() {
        let input = "## Theorem 1\n- First item\n  - Nested item\n\n$$\n\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n$$\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nThis is a wrapped\nprose paragraph.";
        let cleaned = clean_text(input, &TextCleanOptions::default());
        assert_eq!(
            cleaned,
            "## Theorem 1\n- First item\n  - Nested item\n\n$$\n\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n$$\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nThis is a wrapped prose paragraph."
        );
    }

    #[test]
    fn remove_line_breaks_joins_prose_and_preserves_structure() {
        assert_eq!(
            remove_line_breaks("这是一段被\n强制换行的中文\n句子。"),
            "这是一段被强制换行的中文句子。"
        );
        assert_eq!(
            remove_line_breaks("This is a trans-\nlation tool\nfor speed."),
            "This is a translation tool for speed."
        );
        assert_eq!(
            remove_line_breaks("First\nline.\n\nSecond\nline."),
            "First line.\n\nSecond line."
        );
        assert_eq!(remove_line_breaks("\u{feff}Hello\r\nworld"), "Hello world");
    }

    #[test]
    fn remove_line_breaks_preserves_markdown_and_math() {
        let input = "## Title\n- item one\n- item two\n\n```rust\nlet x = 1;\n```\n\n$$\na + b\n$$\n\nWrapped\nparagraph.";
        let out = remove_line_breaks(input);
        assert_eq!(
            out,
            "## Title\n- item one\n- item two\n\n```rust\nlet x = 1;\n```\n\n$$\na + b\n$$\n\nWrapped paragraph."
        );
    }

    #[test]
    fn remove_redundant_spaces_handles_cjk_and_latin() {
        assert_eq!(
            remove_redundant_spaces("今 天 天 气 真 好 ， 25 度"),
            "今天天气真好，25度"
        );
        assert_eq!(
            remove_redundant_spaces("今\u{3000}天\u{3000}天\u{3000}气"),
            "今天天气"
        );
        assert_eq!(remove_redundant_spaces("Hello   \t  world"), "Hello world");
        assert_eq!(remove_redundant_spaces("版本 3 是 最新"), "版本3是最新");
    }

    #[test]
    fn remove_redundant_spaces_preserves_blocks_and_prefixes() {
        let input = "##  Hello   世界\n- item   one\n  - nested   item\n\n```\nlet   x = 1;\n```\n\n$$\na   + b\n$$\n\nplain  text   line";
        let out = remove_redundant_spaces(input);
        assert_eq!(
            out,
            "## Hello世界\n- item one\n  - nested item\n\n```\nlet   x = 1;\n```\n\n$$\na   + b\n$$\n\nplain text line"
        );
    }

    #[test]
    fn remove_redundant_spaces_handles_empty_input() {
        assert_eq!(remove_redundant_spaces(""), "");
        assert_eq!(remove_line_breaks(""), "");
    }

    #[test]
    fn remove_redundant_spaces_does_not_treat_hash_tag_as_heading() {
        assert_eq!(remove_redundant_spaces("  #tag   测 试"), "#tag测试");
        assert_eq!(remove_redundant_spaces("#1 例 子"), "#1例子");
    }
}
