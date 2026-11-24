//! Walk page content streams to find how large each image is drawn, so that
//! its effective resolution (pixels per inch on the page) can be computed.

use lopdf::content::Content;
use lopdf::{Dictionary, Document, Object, ObjectId};
use std::collections::{HashMap, HashSet};

type Matrix = [f32; 6];
const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
const MAX_FORM_DEPTH: usize = 12;

fn mul(m: &Matrix, n: &Matrix) -> Matrix {
    // m × n, both in PDF's [a b c d e f] row-vector convention.
    [
        m[0] * n[0] + m[1] * n[2],
        m[0] * n[1] + m[1] * n[3],
        m[2] * n[0] + m[3] * n[2],
        m[2] * n[1] + m[3] * n[3],
        m[4] * n[0] + m[5] * n[2] + n[4],
        m[4] * n[1] + m[5] * n[3] + n[5],
    ]
}

fn num(o: &Object) -> Option<f32> {
    match o {
        Object::Integer(i) => Some(*i as f32),
        Object::Real(r) => Some(*r as f32),
        _ => None,
    }
}

fn matrix_from(objs: &[Object]) -> Option<Matrix> {
    if objs.len() != 6 {
        return None;
    }
    let mut m = [0.0; 6];
    for (slot, o) in m.iter_mut().zip(objs) {
        *slot = num(o)?;
    }
    Some(m)
}

pub fn resolve<'a>(doc: &'a Document, o: &'a Object) -> &'a Object {
    doc.dereference(o).map(|(_, o)| o).unwrap_or(o)
}

pub fn resolve_dict<'a>(doc: &'a Document, o: &'a Object) -> Option<&'a Dictionary> {
    match resolve(doc, o) {
        Object::Dictionary(d) => Some(d),
        Object::Stream(s) => Some(&s.dict),
        _ => None,
    }
}

/// Effective resolution of every image that is drawn somewhere, in DPI.
/// If an image is drawn several times, the lowest resolution (largest
/// placement) wins, since that's the one that needs the most pixels.
#[derive(Default, Debug)]
pub struct Placements {
    pub dpi: HashMap<ObjectId, f32>,
    /// Images that are referenced from somewhere we couldn't measure (e.g.
    /// an unparseable content stream). They must not be downsampled.
    pub unmeasurable: HashSet<ObjectId>,
}

impl Placements {
    pub fn effective_dpi(&self, id: ObjectId) -> Option<f32> {
        if self.unmeasurable.contains(&id) {
            None
        } else {
            self.dpi.get(&id).copied()
        }
    }

    fn record(&mut self, id: ObjectId, dpi: f32) {
        if !dpi.is_finite() || dpi <= 0.0 {
            self.unmeasurable.insert(id);
            return;
        }
        let e = self.dpi.entry(id).or_insert(f32::INFINITY);
        *e = e.min(dpi);
    }
}

pub fn measure(doc: &Document) -> Placements {
    let mut out = Placements::default();
    for (_, page_id) in doc.get_pages() {
        let user_unit = doc
            .get_dictionary(page_id)
            .ok()
            .and_then(|p| p.get(b"UserUnit").ok())
            .and_then(num)
            .unwrap_or(1.0);
        let base = [user_unit, 0.0, 0.0, user_unit, 0.0, 0.0];
        let resources = page_resources(doc, page_id);
        let data = doc.get_page_content(page_id);
        let mut stack = Vec::new();
        walk(doc, &data, &resources, base, &mut out, &mut stack);
    }
    out
}

/// Gather the page's XObject dictionary, honouring inheritance.
fn page_resources(doc: &Document, page_id: ObjectId) -> Vec<Dictionary> {
    let mut out = Vec::new();
    if let Ok((direct, inherited)) = doc.get_page_resources(page_id) {
        if let Some(d) = direct {
            out.push(d.clone());
        }
        for id in inherited {
            if let Ok(d) = doc.get_dictionary(id) {
                out.push(d.clone());
            }
        }
    }
    out
}

fn lookup_xobject(doc: &Document, resources: &[Dictionary], name: &[u8]) -> Option<ObjectId> {
    for res in resources {
        let Some(xobjs) = res.get(b"XObject").ok().and_then(|x| resolve_dict(doc, x)) else {
            continue;
        };
        if let Ok(Object::Reference(id)) = xobjs.get(name) {
            return Some(*id);
        }
    }
    None
}

/// Mark every image reachable from these resources as unmeasurable.
fn poison(doc: &Document, resources: &[Dictionary], out: &mut Placements) {
    for res in resources {
        let Some(xobjs) = res.get(b"XObject").ok().and_then(|x| resolve_dict(doc, x)) else {
            continue;
        };
        for (_, v) in xobjs.iter() {
            if let Object::Reference(id) = v {
                out.unmeasurable.insert(*id);
                if let Ok(s) = doc.get_object(*id).and_then(Object::as_stream)
                    && let Ok(Object::Reference(m)) = s.dict.get(b"SMask")
                {
                    out.unmeasurable.insert(*m);
                }
            }
        }
    }
}

fn walk(
    doc: &Document,
    data: &[u8],
    resources: &[Dictionary],
    base: Matrix,
    out: &mut Placements,
    form_stack: &mut Vec<ObjectId>,
) {
    let Ok(content) = Content::decode(data) else {
        poison(doc, resources, out);
        return;
    };
    let mut ctm = base;
    let mut saved: Vec<Matrix> = Vec::new();
    for op in &content.operations {
        match op.operator.as_str() {
            "q" => saved.push(ctm),
            "Q" => ctm = saved.pop().unwrap_or(base),
            "cm" => {
                if let Some(m) = matrix_from(&op.operands) {
                    ctm = mul(&m, &ctm);
                }
            }
            "Do" => {
                let Some(Object::Name(name)) = op.operands.first() else {
                    continue;
                };
                let Some(id) = lookup_xobject(doc, resources, name) else {
                    continue;
                };
                let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else {
                    continue;
                };
                let subtype = stream
                    .dict
                    .get(b"Subtype")
                    .and_then(Object::as_name)
                    .unwrap_or(b"");
                match subtype {
                    b"Image" => record_image(doc, id, &stream.dict, &ctm, out),
                    b"Form" => {
                        if form_stack.contains(&id) || form_stack.len() >= MAX_FORM_DEPTH {
                            continue;
                        }
                        let fm = stream
                            .dict
                            .get(b"Matrix")
                            .ok()
                            .and_then(|m| m.as_array().ok())
                            .and_then(|a| matrix_from(a))
                            .unwrap_or(IDENTITY);
                        let inner_ctm = mul(&fm, &ctm);
                        let mut inner_res = Vec::new();
                        if let Some(r) = stream
                            .dict
                            .get(b"Resources")
                            .ok()
                            .and_then(|r| resolve_dict(doc, r))
                        {
                            inner_res.push(r.clone());
                        }
                        // Forms without resources inherit the parent's (deprecated but common).
                        inner_res.extend(resources.iter().cloned());
                        let Ok(inner) = stream.decompressed_content() else {
                            poison(doc, &inner_res, out);
                            continue;
                        };
                        form_stack.push(id);
                        walk(doc, &inner, &inner_res, inner_ctm, out, form_stack);
                        form_stack.pop();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn record_image(
    doc: &Document,
    id: ObjectId,
    dict: &Dictionary,
    ctm: &Matrix,
    out: &mut Placements,
) {
    let w = dict.get(b"Width").ok().and_then(num).unwrap_or(0.0);
    let h = dict.get(b"Height").ok().and_then(num).unwrap_or(0.0);
    // The image occupies the unit square; its drawn size in points is the
    // length of the transformed unit vectors.
    let w_pt = (ctm[0] * ctm[0] + ctm[1] * ctm[1]).sqrt();
    let h_pt = (ctm[2] * ctm[2] + ctm[3] * ctm[3]).sqrt();
    let dpi = (w / (w_pt / 72.0)).min(h / (h_pt / 72.0));
    out.record(id, dpi);
    // A soft mask is drawn exactly where its image is.
    if let Ok(Object::Reference(m)) = dict.get(b"SMask")
        && let Some(md) = doc
            .get_object(*m)
            .ok()
            .and_then(|o| o.as_stream().ok())
            .map(|s| &s.dict)
    {
        let mw = md.get(b"Width").ok().and_then(num).unwrap_or(0.0);
        let mh = md.get(b"Height").ok().and_then(num).unwrap_or(0.0);
        out.record(*m, (mw / (w_pt / 72.0)).min(mh / (h_pt / 72.0)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_multiply() {
        let scale = [2.0, 0.0, 0.0, 3.0, 0.0, 0.0];
        let translate = [1.0, 0.0, 0.0, 1.0, 10.0, 20.0];
        // Scale then translate.
        assert_eq!(mul(&scale, &translate), [2.0, 0.0, 0.0, 3.0, 10.0, 20.0]);
        // Translate then scale.
        assert_eq!(mul(&translate, &scale), [2.0, 0.0, 0.0, 3.0, 20.0, 60.0]);
    }
}
