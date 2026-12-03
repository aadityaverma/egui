//! Reading a reply while it is still arriving.
//!
//! Tokens are raw JSON. The only part safe to show early is the prose of the
//! first `text` node, so this pulls that one string out of an incomplete
//! document. Widgets wait for the whole reply to parse.

/// The JSON-unescaped `md` of the first `text` node, as far as it has streamed.
/// Empty until that string has started. A half-arrived escape is held back
/// rather than shown garbled.
pub fn partial_first_text(raw: &str) -> String {
    let mut from = 0;
    while let Some(rel) = raw[from..].find("\"type\"") {
        let after_key = from + rel + "\"type\"".len();
        let rest = raw[after_key..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            from = after_key;
            continue;
        };
        let rest = rest.trim_start();
        if let Some(rest) = rest.strip_prefix("\"text\"") {
            return md_value(rest).unwrap_or_default();
        }
        from = after_key;
    }
    String::new()
}

/// `rest` follows `"type":"text"`; find `"md":"` before the node ends and decode.
fn md_value(rest: &str) -> Option<String> {
    let key = rest.find("\"md\"")?;
    let rest = rest[key + 4..].trim_start().strip_prefix(':')?;
    let rest = rest.trim_start().strip_prefix('"')?;
    Some(unescape_partial(rest))
}

/// Decode a JSON string body up to its closing quote or the end of input.
fn unescape_partial(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => {
                let Some(e) = chars.next() else { break };
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    '"' | '\\' | '/' => out.push(e),
                    'u' => {
                        let Some(hi) = hex4(&mut chars) else { break };
                        if (0xD800..0xDC00).contains(&hi) {
                            // Needs its pair; wait for it.
                            if chars.next() != Some('\\') || chars.next() != Some('u') {
                                break;
                            }
                            let Some(lo) = hex4(&mut chars) else { break };
                            let cp =
                                0x10000 + ((hi - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF);
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            }
                        } else if let Some(ch) = char::from_u32(hi) {
                            out.push(ch);
                        }
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// Four hex digits, or `None` if the input ends first or they are not hex.
fn hex4(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<u32> {
    let mut v = 0;
    for _ in 0..4 {
        v = v * 16 + chars.next()?.to_digit(16)?;
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_before_the_string_starts() {
        assert_eq!(partial_first_text(""), "");
        assert_eq!(partial_first_text("[{\"type\":\"te"), "");
        assert_eq!(partial_first_text("[{\"type\":\"text\",\"md\":"), "");
    }

    #[test]
    fn grows_token_by_token() {
        let full = r#"[{"type":"text","md":"Hello there"},{"type":"button","label":"Go"}]"#;
        let mut last = 0;
        for end in 0..=full.len() {
            let got = partial_first_text(&full[..end]);
            assert!(got.len() >= last, "prose must only grow: {got:?}");
            assert!("Hello there".starts_with(&got), "{got:?}");
            last = got.len();
        }
        assert_eq!(partial_first_text(full), "Hello there");
    }

    #[test]
    fn stops_at_the_closing_quote() {
        let raw = r#"[{"type":"text","md":"Hi"},{"type":"text","md":"later"}]"#;
        assert_eq!(partial_first_text(raw), "Hi");
    }

    #[test]
    fn decodes_escapes() {
        let raw = r#"[{"type":"text","md":"a\nb \"q\" \\ é 🏖"}]"#;
        assert_eq!(partial_first_text(raw), "a\nb \"q\" \\ é 🏖");
    }

    #[test]
    fn a_half_arrived_escape_is_held_back() {
        let head = r#"[{"type":"text","md":"ok "#;
        for tail in ["\\", "\\u", "\\u00", "\\ud83c", "\\ud83c\\udf"] {
            assert_eq!(
                partial_first_text(&format!("{head}{tail}")),
                "ok ",
                "{tail:?}"
            );
        }
    }

    #[test]
    fn skips_a_leading_non_text_node() {
        let raw = r#"[{"type":"heading","md":"Title"},{"type":"text","md":"Body"}"#;
        assert_eq!(partial_first_text(raw), "Body");
    }

    #[test]
    fn tolerates_whitespace_and_a_code_fence() {
        let raw = "```json\n[ { \"type\" : \"text\" , \"md\" : \"Hi\" ";
        assert_eq!(partial_first_text(raw), "Hi");
    }

    #[test]
    fn an_escaped_type_inside_prose_is_not_a_node() {
        let raw = r#"[{"type":"text","md":"say \"type\":\"text\" ok"}]"#;
        assert_eq!(partial_first_text(raw), "say \"type\":\"text\" ok");
    }
}
