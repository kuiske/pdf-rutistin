//! Whole-document optimisation pipeline. Every step records what it did in
//! a [`Report`].

use crate::deflate::FlateEncoder;
use crate::fonts;
use crate::images::{self, ImageJob, Outcome};
use crate::placement::{self, resolve, resolve_dict};
use crate::profile::Profile;
use crate::report::{Report, change, human, name, oid, show, truncate, xmp_fields};
use anyhow::{Context, Result};
use lopdf::{Dictionary, Document, Object, ObjectId, SaveOptions};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Default)]
pub struct Stats {
    pub images_seen: usize,
    pub images_downsampled: usize,
    pub images_recompressed: usize,
    pub images_grayscaled: usize,
    pub images_removed: usize,
    pub image_errors: usize,
    pub fonts_trimmed: usize,
    pub streams_recompressed: usize,
    pub streams_deduplicated: usize,
    pub objects_removed: usize,
    pub metadata_items_removed: usize,
    pub was_encrypted: bool,
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "images: {} seen, {} recompressed ({} downsampled, {} grayscaled), {} removed, {} failed; \
             fonts: {} trimmed; streams: {} recompressed, {} deduplicated; {} metadata items and {} unused objects removed",
            self.images_seen,
            self.images_recompressed,
            self.images_downsampled,
            self.images_grayscaled,
            self.images_removed,
            self.image_errors,
            self.fonts_trimmed,
            self.streams_recompressed,
            self.streams_deduplicated,
            self.metadata_items_removed,
            self.objects_removed,
        )
    }
}

pub struct Optimisation {
    pub output: Vec<u8>,
    pub report: Report,
}

pub fn load(input: &[u8], password: Option<&str>) -> Result<Document> {
    let doc = match password {
        Some(pw) => Document::load_mem_with_options(input, lopdf::LoadOptions::with_password(pw)),
        None => Document::load_mem(input),
    }
    .context("could not parse PDF")?;
    // lopdf leaves /Encrypt in place when it couldn't decrypt; carrying on
    // would rewrite ciphertext as if it were plain data.
    if doc.is_encrypted() {
        if password.is_some() {
            anyhow::bail!("wrong password for encrypted PDF");
        }
        anyhow::bail!("PDF is encrypted; pass --password");
    }
    Ok(doc)
}

/// The stages [`optimise_with_progress`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Reading,
    Cleaning,
    Fonts,
    Images,
    Streams,
    Writing,
}

impl Phase {
    pub const fn label(self) -> &'static str {
        match self {
            Phase::Reading => "Reading the PDF",
            Phase::Cleaning => "Removing metadata and unused objects",
            Phase::Fonts => "Trimming fonts",
            Phase::Images => "Recompressing images",
            Phase::Streams => "Recompressing other streams",
            Phase::Writing => "Writing the output",
        }
    }
}

/// A progress notification: `done` of `total` items in `phase` (both 0 for
/// phases that aren't itemised).
#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub phase: Phase,
    pub done: usize,
    pub total: usize,
}

/// Progress callback. It may be called from worker threads, so it must be `Sync`.
pub type ProgressFn<'a> = &'a (dyn Fn(Progress) + Sync);

fn phase(progress: ProgressFn, phase: Phase) {
    progress(Progress {
        phase,
        done: 0,
        total: 0,
    });
}

/// Optimise a PDF held in memory.
pub fn optimise(input: &[u8], profile: &Profile, password: Option<&str>) -> Result<Optimisation> {
    optimise_with_progress(input, profile, password, &|_| {})
}

/// [`optimise`], calling `progress` as work proceeds.
pub fn optimise_with_progress(
    input: &[u8],
    profile: &Profile,
    password: Option<&str>,
    progress: ProgressFn,
) -> Result<Optimisation> {
    phase(progress, Phase::Reading);
    let mut doc = load(input, password)?;
    let mut stats = Stats {
        was_encrypted: doc.was_encrypted(),
        ..Default::default()
    };
    let mut rep = Report::default();

    let kinds_before = classify(&doc);
    let sizes_before = sizes_by_category(&doc, &kinds_before);
    describe_input(&doc, input.len(), &mut rep);

    phase(progress, Phase::Cleaning);
    rep.section("Metadata and optional structures");
    stats.metadata_items_removed = cleanup(&mut doc, profile, &kinds_before, &mut rep);

    // Drop unreachable objects and merge duplicates first so images are
    // processed once each.
    rep.section("Unreachable objects (removed)");
    stats.objects_removed = prune(&mut doc, &kinds_before, &mut rep);

    if profile.deduplicate_streams {
        rep.section("Duplicate streams (merged)");
        stats.streams_deduplicated = deduplicate_streams(&mut doc, &kinds_before, &mut rep);
    }

    if profile.strip_font_tables {
        phase(progress, Phase::Fonts);
        rep.section("Font tables (unused ones removed)");
        stats.fonts_trimmed =
            strip_font_tables(&mut doc, &kinds_before, profile.flate_encoder, &mut rep);
    }

    rep.section("Images");
    process_images(&mut doc, profile, &mut stats, &mut rep, progress);

    rep.section("Objects left unreachable by the image pass (removed)");
    stats.objects_removed += prune(&mut doc, &kinds_before, &mut rep);

    let kinds_after = classify(&doc);
    if profile.recompress_flate {
        rep.section("Other streams");
        stats.streams_recompressed = recompress_streams(
            &mut doc,
            &kinds_after,
            profile.flate_encoder,
            &mut rep,
            progress,
        );
    }
    let sizes_after = sizes_by_category(&doc, &kinds_after);
    let objects_after = doc.objects.len();
    phase(progress, Phase::Writing);
    doc.renumber_objects();

    let mut output = Vec::with_capacity(input.len() / 2);
    let options = SaveOptions::builder()
        .use_object_streams(profile.object_streams)
        .use_xref_streams(profile.object_streams)
        .compression_level(9)
        .build();
    doc.save_with_options(&mut output, options)
        .context("could not write PDF")?;

    rep.section("Output");
    rep.line(format!(
        "{objects_after} objects (renumbered), written with {}",
        if profile.object_streams {
            "object streams and a cross-reference stream"
        } else {
            "a classic cross-reference table"
        }
    ));
    if stats.was_encrypted {
        rep.line("input was encrypted; output is written unencrypted");
    }
    rep.section(
        "Size by kind (stream data; \"other structure\" is dictionaries, xref tables etc.)",
    );
    size_table(
        &sizes_before,
        &sizes_after,
        input.len(),
        output.len(),
        &mut rep,
    );

    rep.section("Summary");
    rep.line(&stats);
    Ok(Optimisation {
        output,
        report: rep,
    })
}

// ---------------------------------------------------------------------------
// Classification: what is each stream for?

#[derive(Clone, Debug)]
struct Kind {
    /// Coarse bucket for the size table.
    category: &'static str,
    /// Specific description, e.g. "font program /FontFile2 (ABCDEF+Arial)".
    label: String,
}

fn kind(category: &'static str, label: impl Into<String>) -> Kind {
    Kind {
        category,
        label: label.into(),
    }
}

/// Work out what each stream is from how it's referenced.
fn classify(doc: &Document) -> HashMap<ObjectId, Kind> {
    let mut out: HashMap<ObjectId, Kind> = HashMap::new();
    let refd = |o: Option<&Object>| o.and_then(|o| o.as_reference().ok());

    for (num, pid) in doc.get_pages() {
        for cid in doc.get_page_contents(pid) {
            out.insert(cid, kind("page content", format!("page {num} content")));
        }
        if let Some(t) = refd(
            doc.get_dictionary(pid)
                .ok()
                .and_then(|p| p.get(b"Thumb").ok()),
        ) {
            out.insert(t, kind("thumbnail", format!("page {num} thumbnail")));
        }
    }

    fn find_icc(o: &Object, out: &mut HashMap<ObjectId, Kind>, doc: &Document) {
        match o {
            Object::Array(a) => {
                if a.first().and_then(|f| f.as_name().ok()) == Some(b"ICCBased")
                    && let Some(Object::Reference(id)) = a.get(1)
                {
                    let n = doc
                        .get_object(*id)
                        .ok()
                        .and_then(|s| s.as_stream().ok())
                        .and_then(|s| s.dict.get(b"N").ok())
                        .map(show);
                    out.insert(
                        *id,
                        kind(
                            "ICC profile",
                            format!("ICC profile (N={})", n.unwrap_or_else(|| "?".into())),
                        ),
                    );
                }
                a.iter().for_each(|x| find_icc(x, out, doc));
            }
            Object::Dictionary(d) => d.iter().for_each(|(_, v)| find_icc(v, out, doc)),
            Object::Stream(s) => s.dict.iter().for_each(|(_, v)| find_icc(v, out, doc)),
            _ => {}
        }
    }

    for (id, obj) in &doc.objects {
        find_icc(obj, &mut out, doc);
        // Fonts and their descriptors may be written inline in other objects.
        each_dict(obj, &mut |dict| {
            let ty = dict.get(b"Type").and_then(Object::as_name).unwrap_or(b"");
            match ty {
                b"FontDescriptor" => {
                    let font = dict.get(b"FontName").map(show).unwrap_or_default();
                    for key in [b"FontFile".as_slice(), b"FontFile2", b"FontFile3"] {
                        if let Some(f) = refd(dict.get(key).ok()) {
                            let sub = doc
                                .get_object(f)
                                .ok()
                                .and_then(|s| s.as_stream().ok())
                                .and_then(|s| s.dict.get(b"Subtype").ok())
                                .map(|s| format!(" {}", show(s)))
                                .unwrap_or_default();
                            out.insert(
                                f,
                                kind("font", format!("font program /{}{sub} ({font})", name(key))),
                            );
                        }
                    }
                    if let Some(c) = refd(dict.get(b"CIDSet").ok()) {
                        out.insert(c, kind("font", format!("CIDSet ({font})")));
                    }
                }
                b"Font" => {
                    let font = dict
                        .get(b"BaseFont")
                        .map(show)
                        .unwrap_or_else(|_| format!("Type 3 font {}", oid(*id)));
                    if let Some(t) = refd(dict.get(b"ToUnicode").ok()) {
                        out.insert(t, kind("font", format!("ToUnicode CMap ({font})")));
                    }
                    if let Some(e) = refd(dict.get(b"Encoding").ok())
                        && doc.get_object(e).is_ok_and(|o| o.as_stream().is_ok())
                    {
                        out.insert(e, kind("font", format!("encoding CMap ({font})")));
                    }
                    if let Some(cp) = dict
                        .get(b"CharProcs")
                        .ok()
                        .and_then(|c| resolve_dict(doc, c))
                    {
                        for (glyph, r) in cp.iter() {
                            if let Object::Reference(g) = r {
                                out.insert(
                                    *g,
                                    kind("font", format!("Type 3 glyph /{} ({font})", name(glyph))),
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        });
        if let Object::Stream(s) = obj {
            let dict = &s.dict;
            let ty = dict.get(b"Type").and_then(Object::as_name).unwrap_or(b"");
            let subtype = dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .unwrap_or(b"");
            out.entry(*id).or_insert_with(|| match (ty, subtype) {
                (_, b"Image") => kind("image", "image"),
                (_, b"Form") => kind("form XObject", "form XObject"),
                (b"Metadata", _) => kind("XMP metadata", "XMP metadata"),
                (b"EmbeddedFile", _) => kind("embedded file", "embedded file"),
                (b"ObjStm", _) => kind("xref/obj streams", "object stream"),
                (b"XRef", _) => kind("xref/obj streams", "cross-reference stream"),
                (b"CMap", _) => kind("font", "CMap"),
                _ if dict.has(b"PatternType") => kind("other", "pattern"),
                _ if dict.has(b"ShadingType") => kind("other", "shading"),
                _ if dict.has(b"FunctionType") => kind("other", "function"),
                _ => kind("other", "stream"),
            });
        }
    }
    out
}

fn label(kinds: &HashMap<ObjectId, Kind>, id: ObjectId) -> String {
    kinds
        .get(&id)
        .map(|k| k.label.clone())
        .unwrap_or_else(|| "stream".into())
}

fn stream_len(doc: &Document, id: ObjectId) -> Option<usize> {
    doc.get_object(id)
        .ok()
        .and_then(|o| o.as_stream().ok())
        .map(|s| s.content.len())
}

fn filters_str(s: &lopdf::Stream) -> String {
    match s.filters() {
        Ok(f) if !f.is_empty() => f
            .iter()
            .map(|f| format!("/{}", name(f)))
            .collect::<Vec<_>>()
            .join(" "),
        _ => "unfiltered".into(),
    }
}

fn sizes_by_category(doc: &Document, kinds: &HashMap<ObjectId, Kind>) -> Sizes {
    let mut m = Sizes::new();
    for (id, obj) in &doc.objects {
        if let Object::Stream(s) = obj {
            let cat = kinds.get(id).map_or("other", |k| k.category);
            let e = m.entry(cat).or_default();
            e.0 += 1;
            e.1 += s.content.len();
        }
    }
    m
}

type Sizes = BTreeMap<&'static str, (usize, usize)>;

/// Before/after table of stream counts and bytes per category.
fn size_table(before: &Sizes, after: &Sizes, in_len: usize, out_len: usize, rep: &mut Report) {
    rep.line(format!(
        "{:<16} {:>6} {:>11}   {:>6} {:>11}   {:>8}",
        "kind", "count", "before", "count", "after", "change"
    ));
    let mut cats: Vec<&&str> = before.keys().chain(after.keys()).collect();
    cats.sort();
    cats.dedup();
    let (mut sb, mut sa) = (0, 0);
    for cat in cats {
        let (bn, bb) = before.get(*cat).copied().unwrap_or_default();
        let (an, ab) = after.get(*cat).copied().unwrap_or_default();
        sb += bb;
        sa += ab;
        rep.line(format!(
            "{:<16} {bn:>6} {:>11}   {an:>6} {:>11}   {:>8}",
            cat,
            human(bb),
            human(ab),
            change(bb, ab)
        ));
    }
    let (stb, sta) = (in_len.saturating_sub(sb), out_len.saturating_sub(sa));
    rep.line(format!(
        "{:<16} {:>6} {:>11}   {:>6} {:>11}   {:>8}",
        "other structure",
        "",
        human(stb),
        "",
        human(sta),
        change(stb, sta)
    ));
    rep.line(format!(
        "{:<16} {:>6} {:>11}   {:>6} {:>11}   {:>8}",
        "total",
        "",
        human(in_len),
        "",
        human(out_len),
        change(in_len, out_len)
    ));
}

fn describe_input(doc: &Document, len: usize, rep: &mut Report) {
    rep.section("Input");
    let streams = doc
        .objects
        .values()
        .filter(|o| matches!(o, Object::Stream(_)))
        .count();
    rep.line(format!(
        "PDF {}, {} pages, {} objects ({} streams), {}{}",
        doc.version,
        doc.get_pages().len(),
        doc.objects.len(),
        streams,
        human(len),
        if doc.was_encrypted() {
            ", encrypted (decrypted for processing)"
        } else {
            ""
        }
    ));
}

// ---------------------------------------------------------------------------
// Cleanup

fn catalog_id(doc: &Document) -> Option<ObjectId> {
    doc.trailer.get(b"Root").and_then(Object::as_reference).ok()
}

/// One line describing an XMP stream, plus a detail line per field.
fn describe_xmp(doc: &Document, o: &Object, owner: &str, rep: &mut Report) {
    let (id, obj) = match doc.dereference(o) {
        Ok((id, obj)) => (id, obj),
        Err(_) => (None, o),
    };
    let Ok(s) = obj.as_stream() else {
        rep.line(format!("{owner}: /Metadata {} removed", show(o)));
        return;
    };
    let at = id.map(|i| format!(" {}", oid(i))).unwrap_or_default();
    rep.line(format!(
        "{owner}: XMP metadata{at} ({}) removed",
        human(s.content.len())
    ));
    let data = if s.filters().is_ok_and(|f| !f.is_empty()) {
        s.decompressed_content().unwrap_or_default()
    } else {
        s.content.clone()
    };
    for (k, v) in xmp_fields(&String::from_utf8_lossy(&data)) {
        rep.detail(format!("{k} = {}", truncate(&v, 100)));
    }
}

fn describe_piece_info(doc: &Document, o: &Object) -> String {
    resolve_dict(doc, o)
        .map(|d| {
            d.iter()
                .map(|(k, _)| name(k))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// Remove optional structures according to the profile. Returns how many
/// items were removed.
fn cleanup(
    doc: &mut Document,
    profile: &Profile,
    kinds: &HashMap<ObjectId, Kind>,
    rep: &mut Report,
) -> usize {
    let mut removed = 0;
    let page_ids: Vec<(u32, ObjectId)> = doc.get_pages().into_iter().collect();

    // --- Catalog ---
    if let Some(root_id) = catalog_id(doc) {
        let root = doc.get_dictionary(root_id).cloned().unwrap_or_default();
        if let Ok(m) = root.get(b"Metadata") {
            if profile.strip_metadata {
                describe_xmp(doc, m, "document", rep);
                removed += 1;
            } else {
                rep.line("document XMP metadata kept (strip_metadata = false)");
            }
        }
        if let Ok(p) = root.get(b"PieceInfo") {
            if profile.remove_piece_info {
                rep.line(format!(
                    "document: application data /PieceInfo removed ({})",
                    describe_piece_info(doc, p)
                ));
                removed += 1;
            } else {
                rep.line("document /PieceInfo kept (remove_piece_info = false)");
            }
        }
        if root.has(b"StructTreeRoot") {
            if profile.remove_structure_tree {
                rep.line("document: logical structure tree (/StructTreeRoot, /MarkInfo) removed; this drops tagging/accessibility");
                removed += 1;
            } else {
                rep.line("document structure tree kept (remove_structure_tree = false)");
            }
        }
        if let Ok(root) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
            if profile.strip_metadata {
                root.remove(b"Metadata");
            }
            if profile.remove_piece_info {
                root.remove(b"PieceInfo");
            }
            if profile.remove_structure_tree {
                root.remove(b"StructTreeRoot");
                root.remove(b"MarkInfo");
            }
        }
    }

    // --- Info dictionary ---
    if let Some(info) = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|i| resolve_dict(doc, i))
        .cloned()
    {
        if profile.strip_metadata {
            for (k, v) in info.iter() {
                let v = show(resolve(doc, v));
                if k == b"Title" {
                    rep.line(format!(
                        "Info /Title = {v} kept (shown in viewer title bars)"
                    ));
                } else {
                    rep.line(format!("Info /{} = {v} removed", name(k)));
                    removed += 1;
                }
            }
            match info.get(b"Title") {
                Ok(t) => {
                    let mut new_info = Dictionary::new();
                    new_info.set("Title", t.clone());
                    let id = doc.add_object(new_info);
                    doc.trailer.set("Info", id);
                }
                Err(_) => {
                    doc.trailer.remove(b"Info");
                }
            }
        } else {
            rep.line(format!(
                "Info dictionary kept ({} entries; strip_metadata = false)",
                info.len()
            ));
        }
    }

    // --- Pages ---
    let mut thumbs_kept = 0;
    for (num, pid) in page_ids {
        let page = doc.get_dictionary(pid).cloned().unwrap_or_default();
        let who = format!("page {num}");
        if let Ok(t) = page.get(b"Thumb") {
            if profile.remove_thumbnails {
                let size = t
                    .as_reference()
                    .ok()
                    .and_then(|id| stream_len(doc, id))
                    .map(human)
                    .unwrap_or_default();
                rep.line(format!("{who}: thumbnail {} ({size}) removed", show(t)));
                removed += 1;
            } else {
                thumbs_kept += 1;
            }
        }
        if let Ok(p) = page.get(b"PieceInfo")
            && profile.remove_piece_info
        {
            rep.line(format!(
                "{who}: application data /PieceInfo removed ({})",
                describe_piece_info(doc, p)
            ));
            removed += 1;
        }
        if let Ok(m) = page.get(b"Metadata")
            && profile.strip_metadata
        {
            describe_xmp(doc, m, &who, rep);
            removed += 1;
        }
        if let Ok(page) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
            if profile.remove_thumbnails {
                page.remove(b"Thumb");
            }
            if profile.remove_piece_info {
                page.remove(b"PieceInfo");
            }
            if profile.strip_metadata {
                page.remove(b"Metadata");
            }
            if profile.remove_structure_tree {
                page.remove(b"StructParents");
            }
        }
        if profile.remove_links {
            let n = remove_link_annots(doc, pid);
            if n > 0 {
                rep.line(format!("{who}: {n} link annotation(s) removed"));
                removed += n;
            }
        }
    }
    if thumbs_kept > 0 {
        rep.line(format!(
            "{thumbs_kept} page thumbnail(s) kept (remove_thumbnails = false)"
        ));
    }

    // --- Everything else: XObjects, fonts, marked-content property lists… ---
    let skip: HashSet<ObjectId> = catalog_id(doc)
        .into_iter()
        .chain(doc.get_pages().into_values())
        .collect();
    let mut ids: Vec<ObjectId> = doc
        .objects
        .keys()
        .filter(|id| !skip.contains(id))
        .copied()
        .collect();
    ids.sort();
    let mut found_xmp: Vec<(String, Object)> = Vec::new();
    for id in ids {
        let owner = match doc.objects.get(&id) {
            Some(Object::Stream(_)) => format!("{} {}", label(kinds, id), oid(id)),
            Some(Object::Dictionary(d)) => match d.get(b"Type").and_then(Object::as_name) {
                Ok(t) => format!("/{} dictionary {}", name(t), oid(id)),
                Err(_) => format!("dictionary {}", oid(id)),
            },
            _ => continue,
        };
        let dict = match doc.objects.get(&id) {
            Some(Object::Stream(s)) => s.dict.clone(),
            Some(Object::Dictionary(d)) => d.clone(),
            _ => continue,
        };
        if let Ok(p) = dict.get(b"PieceInfo")
            && profile.remove_piece_info
        {
            rep.line(format!(
                "{owner}: application data /PieceInfo removed ({})",
                describe_piece_info(doc, p)
            ));
            removed += 1;
        }
        if let Ok(a) = dict.get(b"Alternates")
            && profile.strip_alternate_images
        {
            let n = resolve(doc, a).as_array().map(|a| a.len()).unwrap_or(0);
            rep.line(format!("{owner}: {n} alternate image(s) removed"));
            removed += 1;
        }
        let Some(obj) = doc.objects.get_mut(&id) else {
            continue;
        };
        if profile.strip_metadata {
            let mut taken = Vec::new();
            take_metadata(obj, &mut taken);
            found_xmp.extend(taken.into_iter().map(|m| (owner.clone(), m)));
        }
        let d = match obj {
            Object::Stream(s) => &mut s.dict,
            Object::Dictionary(d) => d,
            _ => continue,
        };
        if profile.remove_piece_info {
            d.remove(b"PieceInfo");
        }
        if profile.strip_alternate_images {
            d.remove(b"Alternates");
        }
        if profile.remove_structure_tree {
            d.remove(b"StructParent");
            d.remove(b"StructParents");
        }
    }
    for (owner, m) in &found_xmp {
        describe_xmp(doc, m, owner, rep);
    }
    removed + found_xmp.len()
}

/// Remove `/Metadata` entries from an object and any dictionaries nested
/// directly inside it (e.g. inline marked-content property lists).
fn take_metadata(o: &mut Object, found: &mut Vec<Object>) {
    let d = match o {
        Object::Dictionary(d) => d,
        Object::Stream(s) => &mut s.dict,
        Object::Array(a) => {
            a.iter_mut().for_each(|x| take_metadata(x, found));
            return;
        }
        _ => return,
    };
    if let Some(m) = d.remove(b"Metadata") {
        found.push(m);
    }
    d.iter_mut().for_each(|(_, v)| take_metadata(v, found));
}

fn remove_link_annots(doc: &mut Document, pid: ObjectId) -> usize {
    let Some(annots) = doc
        .get_dictionary(pid)
        .ok()
        .and_then(|p| p.get(b"Annots").ok())
        .map(|a| placement::resolve(doc, a).clone())
    else {
        return 0;
    };
    let Ok(list) = annots.as_array() else {
        return 0;
    };
    let kept: Vec<Object> = list
        .iter()
        .filter(|a| {
            !resolve_dict(doc, a)
                .and_then(|d| d.get(b"Subtype").ok())
                .is_some_and(|t| t.as_name().is_ok_and(|n| n == b"Link"))
        })
        .cloned()
        .collect();
    let n = list.len() - kept.len();
    if let Ok(page) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
        page.set("Annots", kept);
    }
    n
}

/// Remove objects not reachable from the trailer, listing each one.
fn prune(doc: &mut Document, kinds: &HashMap<ObjectId, Kind>, rep: &mut Report) -> usize {
    let seen: HashSet<ObjectId> = doc.traverse_objects(|_| {}).into_iter().collect();
    let mut gone: Vec<ObjectId> = doc
        .objects
        .keys()
        .filter(|id| !seen.contains(id))
        .copied()
        .collect();
    gone.sort();
    for id in &gone {
        let desc = match doc.objects.get(id) {
            Some(Object::Stream(s)) => {
                format!("{} ({})", label(kinds, *id), human(s.content.len()))
            }
            Some(Object::Dictionary(d)) => match d.get(b"Type").and_then(Object::as_name) {
                Ok(t) => format!("/{} dictionary", name(t)),
                Err(_) => {
                    let keys: Vec<String> = d
                        .iter()
                        .take(6)
                        .map(|(k, _)| format!("/{}", name(k)))
                        .collect();
                    let more = if d.len() > 6 { " …" } else { "" };
                    format!("dictionary ({}{more})", keys.join(" "))
                }
            },
            Some(o) => format!("{} object", o.enum_variant()),
            None => continue,
        };
        rep.line(format!("{} {desc}", oid(*id)));
        doc.objects.remove(id);
    }
    gone.len()
}

// ---------------------------------------------------------------------------
// Images

/// Describe an image's format, e.g. "3000×2000 /DeviceRGB 8 bpc /FlateDecode 17.6 MB".
fn describe_image(doc: &Document, s: &lopdf::Stream) -> String {
    let d = &s.dict;
    let dim = |k: &[u8]| d.get(k).map(show).unwrap_or_else(|_| "?".into());
    let cs = if d
        .get(b"ImageMask")
        .and_then(Object::as_bool)
        .unwrap_or(false)
    {
        "stencil mask".to_string()
    } else {
        match d.get(b"ColorSpace").map(|c| resolve(doc, c)) {
            Ok(Object::Array(a))
                if a.first().and_then(|f| f.as_name().ok()) == Some(b"ICCBased") =>
            {
                let n = a
                    .get(1)
                    .and_then(|r| resolve_dict(doc, r))
                    .and_then(|i| i.get(b"N").ok())
                    .map(show);
                format!("ICC (N={})", n.unwrap_or_default())
            }
            Ok(Object::Array(a))
                if a.first().and_then(|f| f.as_name().ok()) == Some(b"Indexed") =>
            {
                format!(
                    "Indexed over {}",
                    a.get(1).map(|b| show(resolve(doc, b))).unwrap_or_default()
                )
            }
            Ok(c) => truncate(&show(c), 40),
            Err(_) => "no colour space".into(),
        }
    };
    let bpc = d
        .get(b"BitsPerComponent")
        .map(show)
        .unwrap_or_else(|_| "1".into());
    format!(
        "{}×{} {cs} {bpc} bpc {} {}",
        dim(b"Width"),
        dim(b"Height"),
        filters_str(s),
        human(s.content.len())
    )
}

/// Collect image XObjects, recompress them in parallel, write them back.
fn process_images(
    doc: &mut Document,
    profile: &Profile,
    stats: &mut Stats,
    rep: &mut Report,
    progress: ProgressFn,
) {
    let placements = placement::measure(doc);

    // Images referenced as masks of other images: mask → owner.
    let mut masks: HashMap<ObjectId, ObjectId> = HashMap::new();
    for (owner, obj) in &doc.objects {
        if let Object::Stream(s) = obj {
            for key in [b"SMask".as_slice(), b"Mask"] {
                if let Ok(Object::Reference(id)) = s.dict.get(key) {
                    masks.insert(*id, *owner);
                }
            }
        }
    }

    let mut image_ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(id, o)| match o {
            Object::Stream(s)
                if s.dict
                    .get(b"Subtype")
                    .and_then(Object::as_name)
                    .is_ok_and(|n| n == b"Image") =>
            {
                Some(*id)
            }
            _ => None,
        })
        .collect();
    image_ids.sort();
    stats.images_seen = image_ids.len();
    if image_ids.is_empty() {
        rep.line("no images");
        return;
    }

    let header = |doc: &Document, id: ObjectId| -> String {
        let s = doc
            .get_object(id)
            .and_then(Object::as_stream)
            .expect("image stream");
        let role = masks
            .get(&id)
            .map(|o| format!(", mask of {}", oid(*o)))
            .unwrap_or_default();
        let dpi = match (
            placements.effective_dpi(id),
            placements.unmeasurable.contains(&id),
        ) {
            (_, true) => ", placement unmeasurable".to_string(),
            (Some(d), _) => format!(", drawn at {d:.0} dpi"),
            (None, _) => ", not drawn on any page".to_string(),
        };
        format!("{} image {}{role}{dpi}", oid(id), describe_image(doc, s))
    };

    if profile.remove_all_images {
        for &id in &image_ids {
            if masks.contains_key(&id) {
                continue;
            }
            rep.line(header(doc, id));
            rep.detail(
                "→ removed (remove_all_images = true); replaced by an invisible 1×1 stencil",
            );
            stats.images_removed += 1;
        }
        remove_images(doc, &image_ids, &masks);
        return;
    }

    let mut unsupported: HashMap<ObjectId, String> = HashMap::new();
    let jobs: Vec<(ObjectId, ImageJob)> = image_ids
        .iter()
        .filter_map(|&id| {
            let s = doc.get_object(id).ok()?.as_stream().ok()?;
            let is_mask = masks.contains_key(&id);
            // Soft masks have no colour space; treat them as gray.
            let comps = if is_mask && s.dict.get(b"ColorSpace").is_err() {
                Some((1, false))
            } else {
                images::color_components(doc, &s.dict)
            };
            let Some((components, convertible)) = comps else {
                unsupported.insert(id, "colour space not handled".into());
                return None;
            };
            Some((
                id,
                ImageJob {
                    stream: s.clone(),
                    components,
                    convertible_colorspace: convertible,
                    is_mask,
                    effective_dpi: placements.effective_dpi(id),
                },
            ))
        })
        .collect();

    let total = jobs.len();
    let done = AtomicUsize::new(0);
    progress(Progress {
        phase: Phase::Images,
        done: 0,
        total,
    });
    let mut results: HashMap<ObjectId, Result<images::ImageResult>> = jobs
        .into_par_iter()
        .map(|(id, job)| {
            let r = images::optimise(job, profile);
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(Progress {
                phase: Phase::Images,
                done: n,
                total,
            });
            (id, r)
        })
        .collect();

    for id in image_ids {
        rep.line(header(doc, id));
        if let Some(reason) = unsupported.get(&id) {
            rep.detail(format!("→ kept: {reason}"));
            continue;
        }
        let old_len = stream_len(doc, id).unwrap_or(0);
        match results.remove(&id) {
            Some(Ok(r)) => {
                for n in &r.notes {
                    rep.detail(n);
                }
                match r.outcome {
                    Outcome::Replaced(opt) => {
                        let new_len = opt.stream.content.len();
                        rep.detail(format!(
                            "→ replaced with {}: {} → {} ({})",
                            filters_str(&opt.stream),
                            human(old_len),
                            human(new_len),
                            change(old_len, new_len)
                        ));
                        stats.images_downsampled += opt.changes.downsampled as usize;
                        stats.images_recompressed += 1;
                        stats.images_grayscaled += opt.changes.grayscaled as usize;
                        doc.objects.insert(id, Object::Stream(opt.stream));
                    }
                    Outcome::Kept(reason) => rep.detail(format!("→ kept: {reason}")),
                }
            }
            Some(Err(e)) => {
                stats.image_errors += 1;
                rep.detail(format!("→ kept: failed: {e:#}"));
            }
            None => {}
        }
    }
}

/// Replace every image (except masks, which go away with their image) by a
/// 1×1 fully transparent stencil, so content streams stay valid.
fn remove_images(doc: &mut Document, ids: &[ObjectId], masks: &HashMap<ObjectId, ObjectId>) {
    for id in ids.iter().filter(|id| !masks.contains_key(id)) {
        let mut d = Dictionary::new();
        d.set("Type", Object::Name(b"XObject".to_vec()));
        d.set("Subtype", Object::Name(b"Image".to_vec()));
        d.set("Width", 1);
        d.set("Height", 1);
        d.set("ImageMask", true);
        // With Decode [1 0], a 0 sample is *not* painted.
        d.set("Decode", vec![Object::Integer(1), Object::Integer(0)]);
        doc.objects
            .insert(*id, Object::Stream(lopdf::Stream::new(d, vec![0xff])));
    }
}

// ---------------------------------------------------------------------------
// Deduplication and stream recompression

/// Merge byte-identical streams. Returns how many were merged away.
fn deduplicate_streams(
    doc: &mut Document,
    kinds: &HashMap<ObjectId, Kind>,
    rep: &mut Report,
) -> usize {
    let mut canonical: HashMap<(String, &[u8]), ObjectId> = HashMap::new();
    let mut remap: BTreeMap<ObjectId, ObjectId> = BTreeMap::new();
    let mut ids: Vec<&ObjectId> = doc.objects.keys().collect();
    ids.sort();
    for id in ids {
        let Some(Object::Stream(s)) = doc.objects.get(id) else {
            continue;
        };
        // Structural streams are regenerated on save; XMP is per-object by design.
        let t = s.dict.get(b"Type").and_then(Object::as_name).unwrap_or(b"");
        if matches!(t, b"XRef" | b"ObjStm" | b"Metadata") {
            continue;
        }
        let mut dict = s.dict.clone();
        dict.remove(b"Length");
        let key = (format!("{dict:?}"), s.content.as_slice());
        match canonical.get(&key) {
            Some(&c) => {
                remap.insert(*id, c);
            }
            None => {
                canonical.insert(key, *id);
            }
        }
    }
    for (dup, keep) in &remap {
        let size = stream_len(doc, *dup).unwrap_or(0);
        rep.line(format!(
            "{} {} ({}) is identical to {} → merged",
            oid(*dup),
            label(kinds, *dup),
            human(size),
            oid(*keep)
        ));
    }
    if remap.is_empty() {
        return 0;
    }
    fn rewrite(o: &mut Object, remap: &BTreeMap<ObjectId, ObjectId>) {
        match o {
            Object::Reference(r) => {
                if let Some(n) = remap.get(r) {
                    *r = *n;
                }
            }
            Object::Array(a) => a.iter_mut().for_each(|x| rewrite(x, remap)),
            Object::Dictionary(d) => d.iter_mut().for_each(|(_, v)| rewrite(v, remap)),
            Object::Stream(s) => s.dict.iter_mut().for_each(|(_, v)| rewrite(v, remap)),
            _ => {}
        }
    }
    for obj in doc.objects.values_mut() {
        rewrite(obj, &remap);
    }
    for (_, v) in doc.trailer.iter_mut() {
        rewrite(v, &remap);
    }
    for id in remap.keys() {
        doc.objects.remove(id);
    }
    remap.len()
}

/// Call `f` with every dictionary in `o`, including inline (nested) ones.
fn each_dict<'a>(o: &'a Object, f: &mut impl FnMut(&'a Dictionary)) {
    let dict = match o {
        Object::Array(a) => return a.iter().for_each(|x| each_dict(x, f)),
        Object::Dictionary(d) => d,
        Object::Stream(s) => &s.dict,
        _ => return,
    };
    f(dict);
    dict.iter().for_each(|(_, v)| each_dict(v, f));
}

/// Font programs of the fonts offered to form fields (`/AcroForm /DR`).
/// Viewers lay out new text with these, so they need their shaping tables.
fn form_font_files(doc: &Document) -> HashSet<ObjectId> {
    let sub =
        |d: &Dictionary, key: &[u8]| d.get(key).ok().and_then(|o| resolve_dict(doc, o)).cloned();
    let mut out = HashSet::new();
    let Some(fonts) = doc
        .catalog()
        .ok()
        .and_then(|c| sub(c, b"AcroForm"))
        .and_then(|f| sub(&f, b"DR"))
        .and_then(|r| sub(&r, b"Font"))
    else {
        return out;
    };
    for (_, font) in fonts.iter() {
        let Some(font) = resolve_dict(doc, font) else {
            continue;
        };
        let descendant = font
            .get(b"DescendantFonts")
            .ok()
            .and_then(|d| resolve(doc, d).as_array().ok())
            .and_then(|a| resolve_dict(doc, a.first()?));
        if let Some(descriptor) = sub(descendant.unwrap_or(font), b"FontDescriptor") {
            out.extend(
                [b"FontFile2".as_slice(), b"FontFile3"]
                    .iter()
                    .filter_map(|key| descriptor.get(key).ok()?.as_reference().ok()),
            );
        }
    }
    out
}

/// Remove tables PDF viewers don't use from TrueType/OpenType font programs.
fn strip_font_tables(
    doc: &mut Document,
    kinds: &HashMap<ObjectId, Kind>,
    encoder: FlateEncoder,
    rep: &mut Report,
) -> usize {
    let mut files: BTreeMap<ObjectId, &'static [u8]> = BTreeMap::new();
    for obj in doc.objects.values() {
        each_dict(obj, &mut |d| {
            for key in [b"FontFile2".as_slice(), b"FontFile3"] {
                if let Ok(Object::Reference(id)) = d.get(key) {
                    files.insert(*id, key);
                }
            }
        });
    }
    let in_forms = form_font_files(doc);

    // (id, FontFile key, old size, uncompressed size, compressed, removed tables)
    let trimmed: Vec<_> = files
        .into_par_iter()
        .filter(|(id, _)| !in_forms.contains(id))
        .filter_map(|(id, key)| {
            let s = doc.get_object(id).ok()?.as_stream().ok()?;
            let raw = match s.filters().unwrap_or_default().as_slice() {
                [] => s.content.clone(),
                [f] if *f == b"FlateDecode" && !s.dict.has(b"DecodeParms") => inflate(&s.content)?,
                _ => return None,
            };
            let stripped = fonts::strip_tables(&raw)?;
            let new = encoder.compress(&stripped.data).ok()?;
            let old_len = s.content.len();
            (new.len() < old_len).then_some((
                id,
                key,
                old_len,
                stripped.data.len(),
                new,
                stripped.removed,
            ))
        })
        .collect();

    let n = trimmed.len();
    for (id, key, old_len, raw_len, new, removed) in trimmed {
        rep.line(format!("{} {}", oid(id), label(kinds, id)));
        let tables: Vec<String> = removed
            .iter()
            .map(|(tag, len)| format!("{tag} {}", human(*len)))
            .collect();
        rep.detail(format!("removed (uncompressed): {}", tables.join(", ")));
        rep.detail(format!(
            "→ {} → {} ({})",
            human(old_len),
            human(new.len()),
            change(old_len, new.len())
        ));
        if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
            s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            if key == b"FontFile2" {
                s.dict.set("Length1", raw_len as i64);
            }
            s.set_content(new);
            s.allows_compression = false;
        }
    }
    n
}

enum StreamPlan {
    Recompress { content: Vec<u8>, plain: bool },
    Skip(String),
}

/// Recompress plain-Flate and unfiltered streams at maximum compression,
/// listing every non-image stream and what happened to it.
fn recompress_streams(
    doc: &mut Document,
    kinds: &HashMap<ObjectId, Kind>,
    encoder: FlateEncoder,
    rep: &mut Report,
    progress: ProgressFn,
) -> usize {
    let mut plans: Vec<(ObjectId, String, StreamPlan)> = doc
        .objects
        .iter()
        .filter_map(|(id, o)| {
            let Object::Stream(s) = o else { return None };
            let is_image = s
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|n| n == b"Image");
            // The image and font passes mark streams they wrote as final.
            if !s.allows_compression {
                return None;
            }
            let filters = s.filters().unwrap_or_default();
            let has_parms = s.dict.has(b"DecodeParms");
            let plan = if s
                .dict
                .get(b"Type")
                .and_then(Object::as_name)
                .is_ok_and(|n| n == b"Metadata")
            {
                // XMP should stay readable by tools that don't inflate (and PDF/A wants it plain).
                StreamPlan::Skip("XMP is left uncompressed on purpose".into())
            } else {
                match filters.as_slice() {
                    [] => StreamPlan::Recompress {
                        content: s.content.clone(),
                        plain: true,
                    },
                    [f] if *f == b"FlateDecode" && !has_parms => StreamPlan::Recompress {
                        content: s.content.clone(),
                        plain: false,
                    },
                    [f] if *f == b"FlateDecode" => {
                        StreamPlan::Skip("Flate with a predictor; left as is".into())
                    }
                    _ => StreamPlan::Skip(format!("{} is not recompressed", filters_str(s))),
                }
            };
            // Images were covered by the image pass; only mention those that still get work here.
            if is_image && matches!(plan, StreamPlan::Skip(_)) {
                return None;
            }
            let desc = format!(
                "{} {} ({}, {})",
                oid(*id),
                label(kinds, *id),
                filters_str(s),
                human(s.content.len())
            );
            Some((*id, desc, plan))
        })
        .collect();
    plans.sort_by_key(|(id, _, _)| *id);
    if plans.is_empty() {
        rep.line("no other streams");
        return 0;
    }

    // (id, description, Ok((old size, new data)) or Err(reason kept))
    type Recompressed = (ObjectId, String, Result<(usize, Vec<u8>), String>);
    let total = plans.len();
    let done = AtomicUsize::new(0);
    progress(Progress {
        phase: Phase::Streams,
        done: 0,
        total,
    });
    let results: Vec<Recompressed> = plans
        .into_par_iter()
        .map(|(id, desc, plan)| {
            let r = match plan {
                StreamPlan::Skip(why) => Err(why),
                StreamPlan::Recompress { content, plain } => {
                    let raw = if plain {
                        Some(content.clone())
                    } else {
                        inflate(&content)
                    };
                    match raw.and_then(|r| encoder.compress(&r).ok()) {
                        Some(new) => Ok((content.len(), new)),
                        None => Err("could not inflate (corrupt Flate data?); left as is".into()),
                    }
                }
            };
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(Progress {
                phase: Phase::Streams,
                done: n,
                total,
            });
            (id, desc, r)
        })
        .collect();

    let mut n = 0;
    for (id, desc, r) in results {
        rep.line(desc);
        match r {
            Err(why) => rep.detail(format!("→ kept: {why}")),
            Ok((old, new)) if new.len() + 20 < old => {
                rep.detail(format!(
                    "→ Flate {}: {} → {} ({})",
                    encoder.describe(),
                    human(old),
                    human(new.len()),
                    change(old, new.len())
                ));
                if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
                    s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
                    s.set_content(new);
                }
                n += 1;
            }
            Ok((old, new)) => {
                rep.detail(format!(
                    "→ kept: Flate {} gives {} vs {} (no gain)",
                    encoder.describe(),
                    human(new.len()),
                    human(old)
                ));
            }
        }
    }
    n
}

fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    // Bound the output so a decompression bomb can't exhaust memory.
    flate2::read::ZlibDecoder::new(data)
        .take(512 << 20)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fonts::tests::fake_font;
    use lopdf::{Stream, dictionary};

    /// A PDF with one Type0 font whose CIDFont and descriptor are inline.
    fn pdf_with_inline_font(in_form: bool) -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        let program = fake_font(&[(b"GPOS", 50_000), (b"glyf", 3000), (b"head", 54)]);
        let file = doc.add_object(Stream::new(
            dictionary! { "Length1" => program.len() as i64 },
            program,
        ));
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "Test", "Encoding" => "Identity-H",
            "DescendantFonts" => vec![dictionary! {
                "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "Test",
                "FontDescriptor" => dictionary! {
                    "Type" => "FontDescriptor", "FontName" => "Test", "FontFile2" => file,
                },
            }.into()],
        });
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        });
        doc.set_object(
            pages,
            dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 },
        );
        let mut catalog = dictionary! { "Type" => "Catalog", "Pages" => pages };
        if in_form {
            catalog.set(
                "AcroForm",
                dictionary! { "DR" => dictionary! { "Font" => dictionary! { "F1" => font } } },
            );
        }
        let catalog = doc.add_object(catalog);
        doc.trailer.set("Root", catalog);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    /// The only font program in `pdf`: its /Length1 and uncompressed size.
    fn font_program(pdf: &[u8]) -> (i64, usize) {
        let doc = load(pdf, None).unwrap();
        let kinds = classify(&doc);
        let (id, _) = kinds
            .iter()
            .find(|(_, k)| k.label.starts_with("font program"))
            .expect("inline descriptor is classified as a font");
        assert_eq!(kinds[id].category, "font");
        let s = doc.get_object(*id).unwrap().as_stream().unwrap();
        let length1 = s.dict.get(b"Length1").unwrap().as_i64().unwrap();
        (length1, inflate(&s.content).unwrap().len())
    }

    #[test]
    fn font_tables_are_stripped_only_when_enabled() {
        let input = pdf_with_inline_font(false);
        let run = |strip_font_tables| {
            let profile = Profile {
                strip_font_tables,
                ..Profile::web()
            };
            font_program(&optimise(&input, &profile, None).unwrap().output)
        };
        let (length1, size) = run(true);
        assert!(size < 4000);
        assert_eq!(length1 as usize, size);
        let (length1, size) = run(false);
        assert!(size > 50_000);
        assert_eq!(length1 as usize, size);
    }

    #[test]
    fn form_field_fonts_keep_their_tables() {
        let output = optimise(&pdf_with_inline_font(true), &Profile::web(), None)
            .unwrap()
            .output;
        assert!(font_program(&output).1 > 50_000);
    }
}
