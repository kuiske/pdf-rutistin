//! Human-readable log of everything the engine does to a document.

use lopdf::{Object, ObjectId, StringFormat};
use std::fmt::Display;

#[derive(Default)]
pub struct Report {
    lines: Vec<String>,
    section_open: bool,
}

impl Report {
    /// Start a new titled section. Sections with no lines are dropped.
    pub fn section(&mut self, title: impl Display) {
        self.close_empty_section();
        self.lines.push(format!("── {title}"));
        self.section_open = true;
    }

    pub fn line(&mut self, text: impl Display) {
        self.lines.push(format!("   {text}"));
        self.section_open = false;
    }

    /// An indented continuation line under the previous one.
    pub fn detail(&mut self, text: impl Display) {
        self.lines.push(format!("       {text}"));
    }

    fn close_empty_section(&mut self) {
        if self.section_open {
            self.lines.pop();
            self.section_open = false;
        }
    }

    pub fn into_lines(mut self) -> Vec<String> {
        self.close_empty_section();
        self.lines
    }
}

pub fn human(n: impl TryInto<u64>) -> String {
    let n = n.try_into().unwrap_or(u64::MAX) as f64;
    if n >= 1e6 {
        format!("{:.2} MB", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1} kB", n / 1e3)
    } else {
        format!("{n} B")
    }
}

/// "−12.3%" style change from `before` to `after`.
pub fn change(before: usize, after: usize) -> String {
    if before == 0 {
        return "±0%".into();
    }
    let pct = (after as f64 / before as f64 - 1.0) * 100.0;
    if pct < 0.0 {
        format!("−{:.1}%", -pct)
    } else {
        format!("+{pct:.1}%")
    }
}

pub fn oid(id: ObjectId) -> String {
    format!("{} {} R", id.0, id.1)
}

/// Decode a PDF text string (UTF-16BE with BOM, UTF-8 with BOM, or
/// PDFDocEncoding approximated as Latin-1).
pub fn text_string(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    bytes.iter().map(|&b| b as char).collect()
}

pub fn truncate(s: &str, max: usize) -> String {
    let s = s.replace(['\n', '\r'], " ");
    if s.chars().count() <= max {
        s
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// Short, readable rendering of a PDF object (for metadata values etc.).
pub fn show(o: &Object) -> String {
    let s = match o {
        Object::String(b, StringFormat::Literal) => format!("{:?}", text_string(b)),
        Object::String(b, StringFormat::Hexadecimal) => format!("{:?}", text_string(b)),
        Object::Name(n) => format!("/{}", String::from_utf8_lossy(n)),
        Object::Reference(id) => oid(*id),
        Object::Array(a) => format!("[{}]", a.iter().map(show).collect::<Vec<_>>().join(" ")),
        Object::Dictionary(d) => format!("<< {} keys >>", d.len()),
        Object::Stream(s) => format!("stream ({})", human(s.content.len())),
        Object::Integer(i) => i.to_string(),
        Object::Real(r) => r.to_string(),
        Object::Boolean(b) => b.to_string(),
        Object::Null => "null".into(),
    };
    truncate(&s, 100)
}

pub fn name(n: &[u8]) -> String {
    String::from_utf8_lossy(n).into_owned()
}

/// Pull `prefix:Name = value` pairs out of an XMP packet, without a full
/// XML parser: attributes on elements, and leaf text nodes (attributed to
/// the nearest non-RDF ancestor, so `dc:title/rdf:Alt/rdf:li` → `dc:title`).
pub fn xmp_fields(xml: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let text = rest[..lt].trim();
        if !text.is_empty()
            && let Some(owner) = stack
                .iter()
                .rev()
                .find(|n| !n.starts_with("rdf:") && !n.starts_with("x:"))
        {
            push_field(&mut out, owner, text);
        }
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else { break };
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        if tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        if let Some(closing) = tag.strip_prefix('/') {
            if let Some(pos) = stack.iter().rposition(|n| n == closing.trim()) {
                stack.truncate(pos);
            }
            continue;
        }
        let self_closing = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let mut parts = tag.splitn(2, char::is_whitespace);
        let elem = parts.next().unwrap_or("").to_string();
        let attrs = parts.next().unwrap_or("");
        for (k, v) in parse_attrs(attrs) {
            if k.starts_with("xmlns")
                || k.starts_with("rdf:")
                || k.starts_with("x:")
                || k.starts_with("xml:")
            {
                continue;
            }
            push_field(&mut out, &k, &v);
        }
        if !self_closing {
            stack.push(elem);
        }
    }
    out
}

fn push_field(out: &mut Vec<(String, String)>, key: &str, value: &str) {
    let value = value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    // Join repeated values (e.g. several dc:creator entries).
    if let Some(last) = out.iter_mut().find(|(k, _)| k == key) {
        last.1.push_str("; ");
        last.1.push_str(&value);
    } else {
        out.push((key.to_string(), value));
    }
}

fn parse_attrs(mut s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while let Some(eq) = s.find('=') {
        let key = s[..eq].trim().to_string();
        let after = s[eq + 1..].trim_start();
        let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            break;
        };
        let body = &after[1..];
        let Some(end) = body.find(q) else { break };
        out.push((key, body[..end].to_string()));
        s = &body[end + 1..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmp() {
        let x = r#"<?xpacket begin=""?><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF>
            <rdf:Description rdf:about="" xmp:CreatorTool="Word &amp; Co" pdf:Producer="Foo">
              <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Hello</rdf:li></rdf:Alt></dc:title>
              <dc:creator><rdf:Seq><rdf:li>A</rdf:li><rdf:li>B</rdf:li></rdf:Seq></dc:creator>
            </rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let f = xmp_fields(x);
        assert_eq!(
            f,
            vec![
                ("xmp:CreatorTool".into(), "Word & Co".into()),
                ("pdf:Producer".into(), "Foo".into()),
                ("dc:title".into(), "Hello".into()),
                ("dc:creator".into(), "A; B".into()),
            ]
        );
    }

    #[test]
    fn text_strings() {
        assert_eq!(text_string(&[0xfe, 0xff, 0, b'H', 0, b'i']), "Hi");
        assert_eq!(text_string(b"caf\xe9"), "café");
    }
}
