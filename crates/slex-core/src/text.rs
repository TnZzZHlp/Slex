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

/// Cleans raw input text according to `opts`.
pub fn clean_text(input: &str, opts: &TextCleanOptions) -> String {
    // 1. Strip UTF-8 BOM and normalize line endings to `\n`.
    let normalized = input
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    // 2. Optionally merge single line-breaks within paragraphs.
    let mut text = if opts.merge_line_breaks {
        merge_hard_line_breaks(&normalized)
    } else {
        normalized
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
        text = text.trim().to_string();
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
    // Horizontal rule (`---`, `***`, `___`)
    let non_space: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if non_space.len() >= 3
        && matches!(non_space[0], '-' | '*' | '_')
        && non_space.iter().all(|&c| c == non_space[0])
    {
        return true;
    }
    // Single-line display math (`$$...$$` or `\[...\]`)
    if (trimmed.starts_with("$$") && trimmed.ends_with("$$") && trimmed.len() >= 4)
        || (trimmed.starts_with("\\[") && trimmed.ends_with("\\]") && trimmed.len() >= 4)
    {
        return true;
    }
    false
}

/// Merges single `\n` breaks inside plain prose paragraphs while preserving blank-line paragraph
/// breaks as well as Markdown structures (headings, lists, tables, blockquotes, fenced code
/// blocks) and display math blocks (`$$...$$`, `\[...\]`).
/// Handles PDF word hyphenation (`trans-\nlation` -> `translation`) and avoids inserting
/// spaces between CJK characters.
fn merge_hard_line_breaks(input: &str) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    let mut prose_lines: Vec<&str> = Vec::new();
    let mut code_fence: Option<(char, usize)> = None;
    let mut in_dollar_math = false;
    let mut in_bracket_math = false;
    let mut pending_blank = false;

    let flush_prose = |prose: &mut Vec<&str>, out: &mut Vec<String>, blank: &mut bool| {
        if !prose.is_empty() {
            if *blank && !out.is_empty() {
                out.push(String::new());
            }
            *blank = false;
            out.push(join_paragraph_lines(prose));
            prose.clear();
        }
    };

    for raw_line in input.split('\n') {
        let line = raw_line.trim_end();
        let trimmed = line.trim();

        // Inside a fenced code block or multi-line display math block: preserve verbatim.
        if let Some(marker) = code_fence {
            out_lines.push(line.to_string());
            if is_closing_code_fence(trimmed, marker) {
                code_fence = None;
            }
            continue;
        }
        if in_dollar_math {
            out_lines.push(line.to_string());
            if trimmed == "$$" || (trimmed.ends_with("$$") && !trimmed.starts_with("$$")) {
                in_dollar_math = false;
            }
            continue;
        }
        if in_bracket_math {
            out_lines.push(line.to_string());
            if trimmed == "\\]" || trimmed.ends_with("\\]") {
                in_bracket_math = false;
            }
            continue;
        }

        if trimmed.is_empty() {
            flush_prose(&mut prose_lines, &mut out_lines, &mut pending_blank);
            if !out_lines.is_empty() {
                pending_blank = true;
            }
            continue;
        }

        // Opening fenced code block
        if let Some(marker) = parse_code_fence(trimmed) {
            flush_prose(&mut prose_lines, &mut out_lines, &mut pending_blank);
            if pending_blank && !out_lines.is_empty() {
                out_lines.push(String::new());
                pending_blank = false;
            }
            out_lines.push(line.to_string());
            code_fence = Some(marker);
            continue;
        }

        // Opening multi-line `$$` display math block
        if trimmed == "$$" || (trimmed.starts_with("$$") && !trimmed[2..].contains("$$")) {
            flush_prose(&mut prose_lines, &mut out_lines, &mut pending_blank);
            if pending_blank && !out_lines.is_empty() {
                out_lines.push(String::new());
                pending_blank = false;
            }
            out_lines.push(line.to_string());
            in_dollar_math = true;
            continue;
        }

        // Opening multi-line `\[` display math block
        if trimmed == "\\[" || (trimmed.starts_with("\\[") && !trimmed[2..].contains("\\]")) {
            flush_prose(&mut prose_lines, &mut out_lines, &mut pending_blank);
            if pending_blank && !out_lines.is_empty() {
                out_lines.push(String::new());
                pending_blank = false;
            }
            out_lines.push(line.to_string());
            in_bracket_math = true;
            continue;
        }

        // Structural Markdown line (heading, list, quote, table, hr, single-line display math)
        if is_markdown_structural_line(trimmed) {
            flush_prose(&mut prose_lines, &mut out_lines, &mut pending_blank);
            if pending_blank && !out_lines.is_empty() {
                out_lines.push(String::new());
                pending_blank = false;
            }
            out_lines.push(line.to_string());
            continue;
        }

        prose_lines.push(line);
    }

    flush_prose(&mut prose_lines, &mut out_lines, &mut pending_blank);
    out_lines.join("\n")
}

fn join_paragraph_lines(lines: &[&str]) -> String {
    let mut out = String::new();
    for raw_line in lines {
        let line = raw_line.trim_start();
        if line.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(line);
            continue;
        }

        let prev_char = out.chars().last();
        let next_char = line.chars().next();

        // Handle hyphenated word wrap: e.g. "trans-" + "lation" -> "translation"
        if prev_char == Some('-')
            && next_char.is_some_and(|c| c.is_ascii_alphabetic())
            && out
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
    out
}

/// Splits `camelCase`, `PascalCase`, `HTTPServer`, `snake_case`, and `kebab-case` tokens.
fn split_code_identifiers(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 16);

    for i in 0..chars.len() {
        let ch = chars[i];
        let prev = i.checked_sub(1).map(|idx| chars[idx]);
        let next = chars.get(i + 1).copied();

        if (ch == '_' || ch == '-')
            && prev.is_some_and(char::is_alphanumeric)
            && next.is_some_and(char::is_alphanumeric)
        {
            out.push(' ');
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
    }

    out
}

fn normalize_horizontal_whitespace(input: &str) -> String {
    let mut code_fence: Option<(char, usize)> = None;
    let mut in_dollar_math = false;
    let mut in_bracket_math = false;

    input
        .split('\n')
        .map(|line| {
            let trimmed = line.trim();
            if let Some(marker) = code_fence {
                if is_closing_code_fence(trimmed, marker) {
                    code_fence = None;
                }
                return line.trim_end().to_string();
            }
            if in_dollar_math {
                if trimmed == "$$" || (trimmed.ends_with("$$") && !trimmed.starts_with("$$")) {
                    in_dollar_math = false;
                }
                return line.trim_end().to_string();
            }
            if in_bracket_math {
                if trimmed == "\\]" || trimmed.ends_with("\\]") {
                    in_bracket_math = false;
                }
                return line.trim_end().to_string();
            }
            if let Some(marker) = parse_code_fence(trimmed) {
                code_fence = Some(marker);
                return line.trim_end().to_string();
            }
            if trimmed == "$$" || (trimmed.starts_with("$$") && !trimmed[2..].contains("$$")) {
                in_dollar_math = true;
                return line.trim_end().to_string();
            }
            if trimmed == "\\[" || (trimmed.starts_with("\\[") && !trimmed[2..].contains("\\]")) {
                in_bracket_math = true;
                return line.trim_end().to_string();
            }

            let leading_indent = if is_markdown_structural_line(trimmed) {
                let indent_len = line.len() - line.trim_start().len();
                &line[..indent_len]
            } else {
                ""
            };
            let body = if leading_indent.is_empty() {
                line
            } else {
                &line[leading_indent.len()..]
            };

            let mut collapsed = String::with_capacity(line.len());
            collapsed.push_str(leading_indent);
            let mut in_space = false;
            for ch in body.chars() {
                if ch == ' ' || ch == '\t' {
                    if !in_space {
                        collapsed.push(' ');
                        in_space = true;
                    }
                } else {
                    collapsed.push(ch);
                    in_space = false;
                }
            }
            if leading_indent.is_empty() {
                collapsed.trim().to_string()
            } else {
                collapsed.trim_end().to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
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
}
