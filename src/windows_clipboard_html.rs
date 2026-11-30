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
}
