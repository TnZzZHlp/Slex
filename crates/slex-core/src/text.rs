use serde::{Deserialize, Serialize};

/// Configurable text preprocessing pipeline executed before dispatching translation requests.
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

fn default_true() -> bool {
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

fn is_cjk(ch: char) -> bool {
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

/// Merges single `\n` breaks inside paragraphs while preserving blank-line paragraph breaks.
/// Handles PDF word hyphenation (`trans-\nlation` -> `translation`) and avoids inserting
/// spaces between CJK characters.
fn merge_hard_line_breaks(input: &str) -> String {
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();

    for line in input.split('\n') {
        if line.trim().is_empty() {
            if !current_lines.is_empty() {
                paragraphs.push(join_paragraph_lines(&current_lines));
                current_lines.clear();
            }
        } else {
            current_lines.push(line.trim_end());
        }
    }
    if !current_lines.is_empty() {
        paragraphs.push(join_paragraph_lines(&current_lines));
    }

    paragraphs.join("\n\n")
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
            out.push_str(line);
        } else if prev_char.is_some_and(is_cjk) || next_char.is_some_and(is_cjk) {
            out.push_str(line);
        } else {
            out.push(' ');
            out.push_str(line);
        }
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
            && prev.is_some_and(|p| p.is_alphanumeric())
            && next.is_some_and(|n| n.is_alphanumeric())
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
    input
        .split('\n')
        .map(|line| {
            let mut collapsed = String::with_capacity(line.len());
            let mut in_space = false;
            for ch in line.chars() {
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
            collapsed.trim().to_string()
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
}
