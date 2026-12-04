use crate::clipboard::{ClipboardError, HtmlFragment};

pub(super) const MAX_HEADER_BYTES: usize = 64 * 1024;

pub(super) fn parse(data: &[u8]) -> Result<HtmlFragment<'_>, ClipboardError> {
    let mut begin_html = None;
    let mut end_html = None;
    let mut begin_fragment = None;
    let mut end_fragment = None;
    let mut header_bytes = 0;
    while header_bytes < data.len().min(MAX_HEADER_BYTES) {
        let remaining = &data[header_bytes..data.len().min(MAX_HEADER_BYTES)];
        let Some(end) = remaining
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n'))
        else {
            break;
        };
        let Some(separator) = remaining[..end].iter().position(|byte| *byte == b':') else {
            break;
        };
        let (name, value) = (&remaining[..separator], &remaining[separator + 1..end]);
        let target = match name {
            b"StartHTML" => Some(&mut begin_html),
            b"EndHTML" => Some(&mut end_html),
            b"StartFragment" => Some(&mut begin_fragment),
            b"EndFragment" => Some(&mut end_fragment),
            b"Version" | b"StartSelection" | b"EndSelection" | b"SourceURL" => None,
            other
                if !other.is_empty()
                    && other.iter().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
                    }) =>
            {
                None
            }
            _ => break,
        };
        if let Some(target) = target {
            let offset = std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.trim().parse::<i64>().ok())
                .ok_or(ClipboardError::Protocol)?;
            if target.replace(offset).is_some() {
                return Err(ClipboardError::Protocol);
            }
        }
        let crlf = remaining.get(end..end + 2) == Some(b"\r\n");
        header_bytes += end + 1 + usize::from(crlf);
        if begin_html.is_some_and(|offset| offset >= 0 && header_bytes as i64 >= offset)
            || begin_fragment.is_some_and(|offset| header_bytes as i64 >= offset)
        {
            break;
        }
    }

    let offset = |value: Option<i64>| {
        value
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(ClipboardError::Protocol)
    };
    let first = offset(begin_fragment)?;
    let last = offset(end_fragment)?;
    let (begin, end) = match (begin_html, end_html) {
        (Some(-1), Some(-1)) => (first, last),
        _ => (offset(begin_html)?, offset(end_html)?),
    };
    if begin < header_bytes || first < begin || first > last || last > end {
        return Err(ClipboardError::Protocol);
    }
    let context = data.get(begin..end).ok_or(ClipboardError::Protocol)?;
    HtmlFragment::new(context, first - begin, last - begin)
}

pub(super) fn encode(fragment: &HtmlFragment<'_>) -> Vec<u8> {
    const HEADER: &str = "Version:1.0\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n";
    let (prefix, suffix) = if fragment.start == 0 && fragment.end == fragment.context.len() {
        (
            "<html><body><!--StartFragment-->",
            "<!--EndFragment--></body></html>",
        )
    } else {
        ("", "")
    };
    let begin = HEADER.len();
    let end = begin + prefix.len() + fragment.context.len() + suffix.len();
    let first = begin + prefix.len() + fragment.start;
    let last = begin + prefix.len() + fragment.end;
    let mut result = format!(
        "Version:1.0\r\nStartHTML:{begin:010}\r\nEndHTML:{end:010}\r\nStartFragment:{first:010}\r\nEndFragment:{last:010}\r\n"
    )
    .into_bytes();
    result.extend_from_slice(prefix.as_bytes());
    result.extend_from_slice(fragment.context.as_bytes());
    result.extend_from_slice(suffix.as_bytes());
    result.push(0);
    result
}

/// Supplies a safe, limited rich-text representation to RTF-only Windows
/// editors. The original HTML remains available to applications that support it.
#[cfg(any(windows, test))]
pub(super) fn encode_rtf(fragment: &HtmlFragment<'_>) -> Result<Vec<u8>, ClipboardError> {
    use std::fmt::Write as _;

    let mut output = String::from(r"{\rtf1\ansi\uc1 ");
    let mut html = &fragment.context[fragment.start..fragment.end];
    let mut groups = Vec::<(&str, bool)>::new();
    let mut hidden = None;

    while !html.is_empty() {
        if let Some(comment) = html.strip_prefix("<!--") {
            html = comment.split_once("-->").map_or("", |(_, rest)| rest);
            continue;
        }
        if html.starts_with('<')
            && let Some((tag, rest)) = split_tag(html)
        {
            html = rest;
            let tag = tag.trim();
            let closing = tag.starts_with('/');
            let tag = tag.trim_start_matches('/');
            let end = tag
                .find(|ch: char| !ch.is_ascii_alphanumeric())
                .unwrap_or(tag.len());
            let (name, attributes) = tag.split_at(end);
            let name_is = |other: &str| name.eq_ignore_ascii_case(other);
            if let Some(hidden_tag) = hidden {
                if closing && name_is(hidden_tag) {
                    hidden = None;
                }
                continue;
            }
            if !closing && (name_is("script") || name_is("style")) {
                hidden = Some(name);
                continue;
            }
            if closing {
                if let Some(index) = groups.iter().rposition(|(tag, _)| name_is(tag)) {
                    for (_, field) in groups.drain(index..).rev() {
                        output.push_str(if field { "}}" } else { "}" });
                    }
                }
                if name_is("p") || name_is("div") || name_is("li") {
                    output.push_str(r"\par ");
                }
                continue;
            }
            if name_is("br") {
                output.push_str(r"\line ");
            }
            let mut bold = name_is("b") || name_is("strong");
            let mut underline = name_is("u");
            let italic = name_is("i") || name_is("em");
            let mut href = None;
            for (key, value) in tag_attributes(attributes) {
                if name_is("a") && key.eq_ignore_ascii_case("href") {
                    let decoded = decode_entities(value);
                    if ["https://", "http://", "mailto:"].iter().any(|prefix| {
                        decoded
                            .get(..prefix.len())
                            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
                    }) && !decoded
                        .chars()
                        .any(|ch| ch.is_control() || matches!(ch, '"' | '\\' | '{' | '}'))
                    {
                        href = Some(decoded);
                    }
                } else if key.eq_ignore_ascii_case("style") {
                    for (key, value) in value.split(';').filter_map(|pair| pair.split_once(':')) {
                        let value = value.trim().to_ascii_lowercase();
                        if key.trim().eq_ignore_ascii_case("font-weight") {
                            bold |= matches!(
                                value.as_str(),
                                "bold" | "bolder" | "600" | "700" | "800" | "900"
                            );
                        } else if key.trim().eq_ignore_ascii_case("text-decoration")
                            || key.trim().eq_ignore_ascii_case("text-decoration-line")
                        {
                            underline |= value.split_whitespace().any(|part| part == "underline");
                        }
                    }
                }
            }
            // Keep nested spans balanced even when an inner span has no style.
            if [
                b"span".as_slice(),
                b"a",
                b"b",
                b"strong",
                b"u",
                b"i",
                b"em",
                b"div",
                b"p",
                b"li",
            ]
            .iter()
            .any(|candidate| name.as_bytes().eq_ignore_ascii_case(candidate))
                && !tag.ends_with('/')
            {
                if groups.len() >= 256 {
                    return Err(ClipboardError::RepresentationTooLarge);
                }
                groups.push((name, href.is_some()));
                if let Some(href) = href {
                    output.push_str(r#"{\field{\*\fldinst HYPERLINK ""#);
                    rtf_text(&mut output, &href);
                    output.push_str(r#""}{\fldrslt "#);
                } else {
                    output.push('{');
                }
                if bold {
                    output.push_str(r"\b ");
                }
                if underline {
                    output.push_str(r"\ul ");
                }
                if italic {
                    output.push_str(r"\i ");
                }
            }
        } else {
            // Include the first literal '<' if it wasn't a complete tag.
            let start = html.chars().next().unwrap().len_utf8();
            let end = html[start..]
                .find('<')
                .map_or(html.len(), |offset| start + offset);
            let (text, rest) = html.split_at(end);
            html = rest;
            if hidden.is_none() {
                rtf_text(&mut output, &decode_entities(text));
            }
        }
        if output.len() > crate::clipboard::MAX_HTML_BYTES * 8 {
            return Err(ClipboardError::RepresentationTooLarge);
        }
    }
    for (_, field) in groups.into_iter().rev() {
        output.push_str(if field { "}}" } else { "}" });
    }
    write!(&mut output, "}}\0").expect("writing to a String");
    Ok(output.into_bytes())
}

#[cfg(any(windows, test))]
fn split_tag(html: &str) -> Option<(&str, &str)> {
    let first = *html.as_bytes().get(1)?;
    if !first.is_ascii_alphabetic() && !matches!(first, b'/' | b'!') {
        return None;
    }
    let mut quote = None;
    for (index, byte) in html.bytes().take(16 * 1024).enumerate().skip(1) {
        if let Some(delimiter) = quote {
            if byte == delimiter {
                quote = None;
            }
        } else if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
        } else if byte == b'>' {
            return Some((&html[1..index], &html[index + 1..]));
        } else if byte == b'<' {
            break;
        }
    }
    None
}

#[cfg(any(windows, test))]
fn tag_attributes(mut input: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        loop {
            input = input.trim_start_matches(|ch: char| ch.is_ascii_whitespace() || ch == '/');
            if input.is_empty() {
                return None;
            }
            let end = input
                .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '=' | '/'))
                .unwrap_or(input.len());
            let (key, remaining) = input.split_at(end);
            let Some(value) = remaining.trim_start().strip_prefix('=') else {
                input = remaining;
                continue;
            };
            let value = value.trim_start();
            if let Some(delimiter @ ('\'' | '"')) = value.chars().next() {
                let (value, rest) = value[1..].split_once(delimiter)?;
                input = rest;
                return Some((key, value));
            }
            let end = value.find(char::is_whitespace).unwrap_or(value.len());
            let (value, rest) = value.split_at(end);
            input = rest;
            return Some((key, value));
        }
    })
}

#[cfg(any(windows, test))]
fn decode_entities(mut text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    while let Some((prefix, remaining)) = text.split_once('&') {
        output.push_str(prefix);
        let decoded = remaining
            .as_bytes()
            .get(..remaining.len().min(12))
            .and_then(|bytes| bytes.iter().position(|byte| *byte == b';'))
            .and_then(|end| {
                let name = &remaining[..end];
                let unicode = match name {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => '\u{a0}',
                    _ => {
                        let number = name.strip_prefix('#')?;
                        let number = if let Some(hex) = number.strip_prefix(['x', 'X']) {
                            u32::from_str_radix(hex, 16).ok()?
                        } else {
                            number.parse().ok()?
                        };
                        char::from_u32(number)?
                    }
                };
                Some((unicode, &remaining[end + 1..]))
            });
        if let Some((decoded, rest)) = decoded {
            output.push(decoded);
            text = rest;
        } else {
            output.push('&');
            text = remaining;
        }
    }
    output.push_str(text);
    output
}

#[cfg(any(windows, test))]
fn rtf_text(output: &mut String, text: &str) {
    use std::fmt::Write as _;
    for unit in text.encode_utf16() {
        match unit {
            0x5c | 0x7b | 0x7d => {
                output.push('\\');
                output.push(unit as u8 as char);
            }
            0x20..=0x7e => output.push(unit as u8 as char),
            0x09..=0x0d => output.push(' '),
            0x00..=0x1f | 0x7f => {}
            _ => {
                write!(output, r"\u{}?", unit as i16).expect("writing to a String");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_unicode_byte_ranges_and_drops_source_url() {
        let fragment = "<b>中文🙂</b> <a href=\"https://example.com/\">链接</a>";
        let header = "Version:0.9\rStartHTML:-1\rEndHTML:-1\rStartFragment:0000\rEndFragment:0000\rSourceURL:file:///C:/private\r";
        let start = header.len();
        let end = start + fragment.len();
        let source = header
            .replacen(
                "StartFragment:0000",
                &format!("StartFragment:{start:04}"),
                1,
            )
            .replacen("EndFragment:0000", &format!("EndFragment:{end:04}"), 1)
            + fragment;
        let first = parse(source.as_bytes()).unwrap();
        assert_eq!(first.context, fragment);
        let body = first.to_wire();
        let encoded = encode(&HtmlFragment::from_wire(&body).unwrap());
        let second = parse(&encoded).unwrap();
        assert_eq!(&second.context[second.start..second.end], fragment);
        assert!(second.context.starts_with("<html><body>"));
        assert!(
            !encoded
                .windows(b"SourceURL".len())
                .any(|part| part == b"SourceURL")
        );
        assert!(parse(&encoded[..encoded.len() - 8]).is_err());

        let nested = "<section>内<b>中文🙂</b></section>";
        let boundary = nested.find("<b>").unwrap();
        let inside_codepoint = nested.find('内').unwrap() + 1;
        assert!(HtmlFragment::new(nested.as_bytes(), inside_codepoint, nested.len()).is_err());
        let first = HtmlFragment::new(
            nested.as_bytes(),
            boundary,
            nested.find("</section>").unwrap(),
        )
        .unwrap();
        let encoded = encode(&first);
        let second = parse(&encoded).unwrap();
        assert_eq!(second.context, nested);
        assert_eq!(&second.context[second.start..second.end], "<b>中文🙂</b>");
    }

    #[test]
    fn rtf_fallback_keeps_shell_rich_text_and_never_copies_active_markup() {
        let html = r#"<span style="font-weight:700"><u>中文🙂</u></span>
            <a href="https://example.test/?a=1&amp;b=2">链接</a>
            <a href="javascript:bad()">label</a><script>hidden</script><br>\{literal}"#;
        let fragment = HtmlFragment::new(html.as_bytes(), 0, html.len()).unwrap();
        let rtf = String::from_utf8(encode_rtf(&fragment).unwrap()).unwrap();
        assert!(rtf.contains(r"{\b {\ul \u20013?\u25991?\u-10179?\u-8638?}}"));
        assert!(rtf.contains(r#"HYPERLINK "https://example.test/?a=1&b=2""#));
        assert!(rtf.contains(r"\line \\\{literal\}"));
        assert!(!rtf.contains("javascript:"));
        assert!(!rtf.contains("hidden"));
    }

    #[test]
    fn skips_unknown_cf_html_headers_before_offsets_and_drops_source_url() {
        let fragment = "<p>多字节 UTF-8 🧪</p>";
        let header = "Version:0.9\r\nDescription:clipboard-export\r\nSourceURL:https://internal.local/secret?token=1\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:0000\r\nEndFragment:0000\r\n";
        let start = header.len();
        let end = start + fragment.len();
        let source = header
            .replacen(
                "StartFragment:0000",
                &format!("StartFragment:{start:04}"),
                1,
            )
            .replacen("EndFragment:0000", &format!("EndFragment:{end:04}"), 1)
            + fragment;
        let parsed = parse(source.as_bytes()).unwrap();
        assert_eq!(&parsed.context[parsed.start..parsed.end], fragment);
        let encoded = encode(&parsed);
        assert!(
            !encoded
                .windows(b"SourceURL".len())
                .any(|part| part == b"SourceURL")
        );
        assert!(
            !encoded
                .windows(b"internal.local".len())
                .any(|part| part == b"internal.local")
        );
    }
}
