//! Trimming embedded TrueType/OpenType font programs.

/// Tables that play no part in showing text from a PDF. Text is already laid
/// out as positioned glyphs, so shaping and kerning tables are never consulted;
/// PDF has its own widths, and names and signatures are only informative.
///
/// This is a deny list so that anything unfamiliar is kept.
#[rustfmt::skip]
const UNUSED_TABLES: &[&[u8; 4]] = &[
    // OpenType layout
    b"BASE", b"GDEF", b"GPOS", b"GSUB", b"JSTF", b"MATH",
    // Kerning and Apple layout
    b"kern", b"kerx", b"mort", b"morx", b"feat", b"trak",
    // Device-specific metrics
    b"LTSH", b"VDMX", b"hdmx", b"PCLT",
    // Embedded monochrome/grey bitmaps
    b"EBDT", b"EBLC", b"EBSC",
    // Descriptive
    b"DSIG", b"STAT", b"meta", b"name",
];

pub struct Stripped {
    pub data: Vec<u8>,
    /// Removed tables and their sizes, largest first.
    pub removed: Vec<(String, usize)>,
}

/// Rebuild an sfnt font without [`UNUSED_TABLES`]. Glyphs, glyph numbering,
/// `cmap` and hinting are untouched. Returns `None` if there is nothing to
/// remove, or if the data isn't a well-formed, non-variable single sfnt font.
pub fn strip_tables(font: &[u8]) -> Option<Stripped> {
    let version = font.get(..4)?;
    if ![b"\0\x01\0\0", b"true", b"OTTO"].contains(&version.try_into().ok()?) {
        return None;
    }
    let count = u16::from_be_bytes(font.get(4..6)?.try_into().ok()?) as usize;
    let directory = font.get(12..12 + 16 * count)?;

    let mut kept: Vec<([u8; 4], &[u8])> = Vec::new();
    let mut removed = Vec::new();
    for entry in directory.as_chunks::<16>().0 {
        let tag: [u8; 4] = entry[..4].try_into().ok()?;
        let offset = be32(&entry[8..]) as usize;
        let length = be32(&entry[12..]) as usize;
        let data = font.get(offset..offset.checked_add(length)?)?;
        if &tag == b"fvar" {
            return None;
        }
        if UNUSED_TABLES.contains(&&tag) {
            removed.push((String::from_utf8_lossy(&tag).trim().to_string(), length));
        } else {
            kept.push((tag, data));
        }
    }
    if removed.is_empty() || kept.is_empty() {
        return None;
    }
    removed.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    Some(Stripped {
        data: write_sfnt(version, &kept),
        removed,
    })
}

fn write_sfnt(version: &[u8], tables: &[([u8; 4], &[u8])]) -> Vec<u8> {
    let n = tables.len() as u16;
    let entry_selector = n.ilog2() as u16;
    let search_range = 16 << entry_selector;
    let mut out = version.to_vec();
    for v in [n, search_range, entry_selector, n * 16 - search_range] {
        out.extend(v.to_be_bytes());
    }

    let mut body = Vec::new();
    let body_start = out.len() + 16 * tables.len();
    let mut adjustment_at = None;
    for (tag, data) in tables {
        let start = body.len();
        body.extend_from_slice(data);
        if tag == b"head" && data.len() >= 12 {
            // checkSumAdjustment counts as zero while summing.
            body[start + 8..start + 12].fill(0);
            adjustment_at = Some(body_start + start + 8);
        }
        body.resize(body.len().next_multiple_of(4), 0);
        out.extend(tag);
        for v in [
            checksum(&body[start..]),
            (body_start + start) as u32,
            data.len() as u32,
        ] {
            out.extend(v.to_be_bytes());
        }
    }
    out.extend(body);
    if let Some(at) = adjustment_at {
        let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&out));
        out[at..at + 4].copy_from_slice(&adjustment.to_be_bytes());
    }
    out
}

/// Sum of big-endian words; `data` must be padded to a multiple of four.
fn checksum(data: &[u8]) -> u32 {
    data.as_chunks::<4>()
        .0
        .iter()
        .fold(0, |sum, word| sum.wrapping_add(be32(word)))
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A structurally valid sfnt with dummy table contents.
    pub(crate) fn fake_font(tables: &[(&[u8; 4], usize)]) -> Vec<u8> {
        let data: Vec<Vec<u8>> = tables
            .iter()
            .map(|(_, len)| (0..*len).map(|i| (i * 31 % 251) as u8).collect())
            .collect();
        let tables: Vec<_> = tables
            .iter()
            .zip(&data)
            .map(|((tag, _), d)| (**tag, d.as_slice()))
            .collect();
        write_sfnt(b"\0\x01\0\0", &tables)
    }

    fn table<'a>(font: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
        let n = u16::from_be_bytes([font[4], font[5]]) as usize;
        let e = font[12..12 + 16 * n]
            .as_chunks::<16>()
            .0
            .iter()
            .find(|e| &e[..4] == tag)?;
        let (offset, len) = (be32(&e[8..]) as usize, be32(&e[12..]) as usize);
        Some(&font[offset..offset + len])
    }

    #[test]
    fn drops_only_unused_tables() {
        let font = fake_font(&[
            (b"GPOS", 1000),
            (b"glyf", 333),
            (b"head", 54),
            (b"name", 77),
            (b"zzzz", 5),
        ]);
        let s = strip_tables(&font).unwrap();
        assert_eq!(s.removed, [("GPOS".into(), 1000), ("name".into(), 77)]);
        assert!(table(&s.data, b"GPOS").is_none());
        assert_eq!(table(&s.data, b"glyf"), table(&font, b"glyf"));
        assert_eq!(table(&s.data, b"zzzz"), table(&font, b"zzzz"));
        // A whole font with a correct checkSumAdjustment sums to this constant.
        assert_eq!(checksum(&s.data), 0xB1B0_AFBA);
        assert!(strip_tables(&s.data).is_none(), "second pass is a no-op");
    }

    #[test]
    fn leaves_odd_fonts_alone() {
        assert!(strip_tables(b"").is_none());
        assert!(strip_tables(b"\x01\0\x04\x01 bare CFF").is_none());
        assert!(strip_tables(&fake_font(&[(b"fvar", 20), (b"GPOS", 20)])).is_none());
        let mut truncated = fake_font(&[(b"GPOS", 20), (b"glyf", 100)]);
        truncated.truncate(80);
        assert!(strip_tables(&truncated).is_none());
    }
}
