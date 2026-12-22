# TODO

## Font subsetting

Done so far: `strip_font_tables` (on by default) drops tables that viewers don't
use (`GPOS`, `GSUB`, `name`…) from TrueType/OpenType fonts, in `src/fonts.rs`.
That needs no glyph usage, and also helps fonts that are already subset: some
producers empty the unused glyphs but leave the layout tables, which can be most
of the font. What's left below is removing the glyphs themselves; make it a
separate setting (e.g. `subset_fonts`).

Gain depends on the input: all 208 embedded fonts in the four real-world test
PDFs (Numbers license, NI manuals, DaVinci Resolve manual) were already subset
(`ABCDEF+` prefix). It pays off for fully embedded fonts (some Office exports,
print workflows, CJK). Build a corpus with such fonts before going far.

Libraries:
- `subsetter` (Typst) for TrueType/CFF OpenType. It renumbers glyphs and
  **drops `cmap`**, so it's meant for CID-keyed (`Type0`) fonts.
- `ttf-parser` / `skrifa` to read `cmap`; `write-fonts` to build a new one;
  `allsorts` as an alternative subsetter.
- Nothing for Type 1 (`/FontFile`); leave those alone.

Steps:
1. **Glyph usage.** Extend the walker in `src/placement.rs` to track `Tf` and
   collect bytes from `Tj`, `TJ`, `'`, `"` across pages, forms, annotation
   appearances and patterns. Any unmeasurable use leaves that font alone. Never
   subset fonts in `AcroForm /DR` (form fields need the full font).
2. **Bytes → glyph IDs, per font type:**
   - `Type0` + `Identity-H` (start here): codes = CIDs. After subsetting,
     write a `/CIDToGIDMap` (old CID → new GID); content, widths and
     `ToUnicode` stay untouched.
   - Simple TrueType: code → encoding → font `cmap`. Either write a new
     (3,0) `cmap` into the subset, or convert to `Type0` and rewrite strings.
   - Bare CFF (`/FontFile3`): wrap into minimal OpenType first.
   - Non-Identity CMaps: skip.
3. **Bookkeeping.** Add the `ABCDEF+` prefix to `/BaseFont` and `/FontName`;
   skip fonts that already have one. The reverse doesn't hold: fonts without a
   prefix (e.g. named `CIDFont+F1`) may already have their unused glyphs emptied,
   so compare sizes before keeping the result.
4. **Testing.** Render-compare with mutool (PSNR, as in the existing scratch
   scripts) and compare text extraction.

Estimate: `Identity-H` only, a day or two; with simple TrueType, about a week.

## Font merging (`mergeEmbeddedFonts`)

Likely the bigger win: the DaVinci manual (4061 pages) holds 148 subsets of
roughly a dozen typefaces (e.g. 17× NotoSans-Regular, 16× NotoSans-Bold),
typical of books assembled from chapters.

Harder than subsetting: each subset has its own glyph numbering, so the work is
to union glyph outlines into one font with a single numbering, rewrite strings
in every affected content stream, and update widths and `ToUnicode`. It also
has to prove the copies really are the same typeface version (compare outlines
or metrics, not just names). Reuses the glyph-usage walker from subsetting.

## Other gaps

- CCITT G4 / JBIG2 encoding for bitonal images (currently Flate).
- JPEG 2000, CCITT and JBIG2 source images are passed through untouched.
- Encrypted inputs are written out unencrypted; consider re-encrypting.
- Finder tags on output; PDF/A.
- Turn the scratch test generator and PSNR comparison into integration tests.
