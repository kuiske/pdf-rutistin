//! Per-image optimisation: decode, optionally convert and downsample, then
//! re-encode as JPEG or Flate, and keep whichever is smallest.

use crate::profile::{ImageClass, Profile};
use crate::report::human;
use anyhow::{Result, anyhow, bail};
use lopdf::{Dictionary, Document, Object, Stream};

/// Filters lopdf can decode for us.
const DECODABLE: &[&[u8]] = &[
    b"FlateDecode",
    b"LZWDecode",
    b"ASCII85Decode",
    b"ASCIIHexDecode",
    b"RunLengthDecode",
];

/// Refuse to decode anything bigger than this many samples (~512 MiB).
const MAX_SAMPLES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Color,
    Gray,
    Bitonal,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Changes {
    pub downsampled: bool,
    pub grayscaled: bool,
}

pub struct Optimised {
    pub stream: Stream,
    pub changes: Changes,
}

pub enum Outcome {
    Replaced(Optimised),
    /// Left untouched, with the reason.
    Kept(String),
}

/// What happened to one image, step by step.
pub struct ImageResult {
    pub notes: Vec<String>,
    pub outcome: Outcome,
}

/// What we need to know about an image, gathered with the document at hand.
pub struct ImageJob {
    pub stream: Stream,
    pub components: u8,
    /// The colour space is a plain device/ICC space we can replace with DeviceGray.
    pub convertible_colorspace: bool,
    /// Image is used as a soft mask or stencil: never encode lossily.
    pub is_mask: bool,
    pub effective_dpi: Option<f32>,
}

/// Number of colour components, and whether the space may be swapped for
/// DeviceGray. Returns `None` for spaces we don't handle (Indexed, Lab, …).
pub fn color_components(doc: &Document, dict: &Dictionary) -> Option<(u8, bool)> {
    if dict
        .get(b"ImageMask")
        .and_then(Object::as_bool)
        .unwrap_or(false)
    {
        return Some((1, false));
    }
    let cs = crate::placement::resolve(doc, dict.get(b"ColorSpace").ok()?);
    match cs {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"G" => Some((1, true)),
            b"DeviceRGB" | b"RGB" => Some((3, true)),
            b"DeviceCMYK" | b"CMYK" => Some((4, false)),
            _ => None,
        },
        Object::Array(a) => {
            let family = a.first().and_then(|f| f.as_name().ok())?;
            match family {
                b"ICCBased" => {
                    let icc = a
                        .get(1)
                        .and_then(|r| crate::placement::resolve_dict(doc, r))?;
                    let n = icc.get(b"N").and_then(Object::as_i64).ok()?;
                    matches!(n, 1 | 3 | 4).then_some((n as u8, n != 4))
                }
                b"CalGray" => Some((1, true)),
                b"CalRGB" => Some((3, true)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn int(d: &Dictionary, key: &[u8]) -> Option<i64> {
    d.get(key).and_then(Object::as_i64).ok()
}

pub fn optimise(job: ImageJob, profile: &Profile) -> Result<ImageResult> {
    let mut notes = Vec::new();
    let outcome = optimise_inner(job, profile, &mut notes)?;
    Ok(ImageResult { notes, outcome })
}

fn kept(reason: impl Into<String>) -> Result<Outcome> {
    Ok(Outcome::Kept(reason.into()))
}

fn optimise_inner(job: ImageJob, profile: &Profile, notes: &mut Vec<String>) -> Result<Outcome> {
    let ImageJob {
        stream,
        components,
        convertible_colorspace,
        is_mask,
        effective_dpi,
    } = job;
    let dict = &stream.dict;
    let original_len = stream.content.len();
    let w = int(dict, b"Width").ok_or_else(|| anyhow!("no /Width"))? as usize;
    let h = int(dict, b"Height").ok_or_else(|| anyhow!("no /Height"))? as usize;
    let image_mask = dict
        .get(b"ImageMask")
        .and_then(Object::as_bool)
        .unwrap_or(false);
    let bpc = if image_mask {
        1
    } else {
        int(dict, b"BitsPerComponent").unwrap_or(8)
    };
    let mut comps = components as usize;
    if w == 0 || h == 0 || w.saturating_mul(h).saturating_mul(comps) > MAX_SAMPLES {
        bail!("unreasonable dimensions {w}×{h}");
    }
    let class = match (bpc, comps) {
        (1, 1) => Class::Bitonal,
        (8, 1) => Class::Gray,
        (8, _) => Class::Color,
        _ => {
            return kept(format!(
                "{bpc}-bit samples with {comps} components are not handled"
            ));
        }
    };

    let filters: Vec<Vec<u8>> = stream
        .filters()
        .map(|f| f.into_iter().map(<[u8]>::to_vec).collect())
        .unwrap_or_default();
    let src_is_jpeg = filters.len() == 1 && filters[0] == b"DCTDecode";
    let mut pixels = if src_is_jpeg {
        if class == Class::Bitonal {
            return kept("1-bit JPEG is not handled");
        }
        decode_jpeg(&stream.content, w, h, comps)?
    } else if filters.iter().all(|f| DECODABLE.contains(&f.as_slice())) {
        let raw = if filters.is_empty() {
            stream.content.clone()
        } else {
            stream.decompressed_content()?
        };
        if class == Class::Bitonal {
            unpack_bits(&raw, w, h)?
        } else {
            if raw.len() < w * h * comps {
                bail!("image data too short ({} < {})", raw.len(), w * h * comps);
            }
            raw[..w * h * comps].to_vec()
        }
    } else {
        let names: Vec<String> = filters
            .iter()
            .map(|f| format!("/{}", String::from_utf8_lossy(f)))
            .collect();
        return kept(format!("can't decode filter {}", names.join(" ")));
    };

    let mut changes = Changes::default();
    let mut new_dict = dict.clone();

    if profile.convert_to_grayscale && class == Class::Color {
        if comps == 3 && convertible_colorspace {
            pixels = rgb_to_gray(&pixels);
            comps = 1;
            new_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
            changes.grayscaled = true;
            notes.push("converted to DeviceGray".into());
        } else {
            notes.push("not converted to gray: colour space isn't plain RGB".into());
        }
    }

    let settings: &ImageClass = match class {
        Class::Color => &profile.color,
        Class::Gray => &profile.grayscale,
        Class::Bitonal => &profile.bitonal,
    };
    let class_name = match class {
        Class::Color => "colour",
        Class::Gray => "grayscale",
        Class::Bitonal => "bitonal",
    };
    let (mut ow, mut oh) = (w, h);
    match effective_dpi {
        None => notes.push("not downsampled: effective resolution unknown (not drawn on a page, or drawn somewhere unmeasurable)".into()),
        Some(dpi) => match settings.downscale_factor(dpi) {
            None if settings.threshold_dpi < 0.0 => notes.push(format!("not downsampled: downsampling off for {class_name} images")),
            None => notes.push(format!(
                "not downsampled: {dpi:.0} dpi is within the {class_name} threshold of {:.0} dpi",
                settings.threshold_dpi
            )),
            Some(f) => {
                let nw = ((w as f32 * f).round() as usize).max(1);
                let nh = ((h as f32 * f).round() as usize).max(1);
                if nw < w && nh < h {
                    pixels = resample_area(&pixels, w, h, comps, nw, nh);
                    (ow, oh) = (nw, nh);
                    changes.downsampled = true;
                    notes.push(format!(
                        "downsampled {w}×{h} → {nw}×{nh} ({dpi:.0} → {:.0} dpi; {class_name} threshold {:.0} dpi)",
                        settings.target_dpi, settings.threshold_dpi
                    ));
                } else {
                    notes.push(format!("not downsampled: scaling to {:.0} dpi would not reduce the pixel count", settings.target_dpi));
                }
            }
        },
    }

    // Decide whether lossy encoding is allowed, and say why not.
    let color_key_mask = matches!(dict.get(b"Mask"), Ok(Object::Array(_)));
    let photographic = src_is_jpeg || looks_photographic(&pixels, comps, ow, oh);
    let no_lossy_reason = if profile.image_quality == 0 {
        Some("profile disables lossy encoding")
    } else if class == Class::Bitonal {
        Some("bitonal image")
    } else if is_mask {
        Some("image is a mask")
    } else if color_key_mask {
        Some("image has a colour-key mask")
    } else if !matches!(comps, 1 | 3) {
        Some("CMYK/other component count")
    } else if ow > 65535 || oh > 65535 {
        Some("too large for JPEG")
    } else if !src_is_jpeg && !profile.lossy_for_lossless_images {
        Some("profile keeps lossless images lossless")
    } else if !photographic {
        Some("few distinct colours (line art / screenshot)")
    } else {
        None
    };
    let lossy_ok = no_lossy_reason.is_none();
    if let Some(r) = no_lossy_reason {
        if src_is_jpeg && !changes.downsampled && !changes.grayscaled {
            return kept(format!(
                "already JPEG and re-encoding not allowed ({r}); lossless would be much larger"
            ));
        }
        notes.push(format!("JPEG not tried: {r}"));
    }

    let jpeg = if lossy_ok {
        Some(encode_jpeg(&pixels, ow, oh, comps, profile.image_quality)?)
    } else {
        None
    };
    if let Some(j) = &jpeg {
        notes.push(format!(
            "candidate JPEG q{}: {}",
            profile.image_quality,
            human(j.len())
        ));
    }
    // Lossless candidate: compared using a quick encoder; the configured
    // (possibly much slower) one only runs if Flate wins.
    let encoder = profile.flate_encoder;
    let estimator = encoder.estimator();
    let lossless_input = if src_is_jpeg && lossy_ok {
        None // Re-inflating a JPEG never pays off.
    } else if class == Class::Bitonal {
        Some(pack_bits(&pixels, ow, oh))
    } else {
        Some(png_predict(&pixels, ow, oh, comps))
    };
    let lossless = lossless_input
        .as_deref()
        .map(|d| estimator.compress(d))
        .transpose()?;
    if let Some(l) = &lossless {
        let what = if class == Class::Bitonal {
            "Flate (1-bit)"
        } else {
            "Flate + PNG predictors"
        };
        notes.push(format!(
            "candidate {what}, {}: {}",
            estimator.describe(),
            human(l.len())
        ));
    }
    let flate_enc = Encoding::Flate {
        predictor_columns: (class != Class::Bitonal).then_some(ow),
    };
    let (data, enc) = match (jpeg, lossless) {
        // Prefer lossless unless JPEG is a clear win.
        (Some(j), Some(l)) if (l.len() as f64) <= j.len() as f64 * 1.25 => {
            notes.push("chose Flate: within 25% of the JPEG size, and lossless".into());
            (l, flate_enc)
        }
        (Some(j), Some(_)) => {
            notes.push("chose JPEG: more than 25% smaller than lossless".into());
            (j, Encoding::Jpeg)
        }
        (Some(j), None) => (j, Encoding::Jpeg),
        (None, Some(l)) => (l, flate_enc),
        (None, None) => return kept("no encoder applies"),
    };
    let mut data = data;
    if let (Encoding::Flate { .. }, Some(input)) = (&enc, &lossless_input)
        && estimator != encoder.effective()
    {
        let final_data = encoder.compress(input)?;
        notes.push(format!(
            "final Flate with {}: {} ({} vs {})",
            encoder.describe(),
            human(final_data.len()),
            crate::report::change(data.len(), final_data.len()),
            estimator.name()
        ));
        data = final_data;
    }

    // Re-encoding a JPEG without shrinking it much just loses quality.
    let jpeg_requality = src_is_jpeg && !changes.downsampled && !changes.grayscaled;
    let gain_needed = if jpeg_requality { 0.9 } else { 1.0 };
    if (data.len() as f64) >= original_len as f64 * gain_needed {
        return kept(if jpeg_requality && matches!(enc, Encoding::Jpeg) {
            format!(
                "re-encoded JPEG {} is not at least 10% smaller than the original {}",
                human(data.len()),
                human(original_len)
            )
        } else {
            format!(
                "best candidate {} is not smaller than the original {}",
                human(data.len()),
                human(original_len)
            )
        });
    }

    new_dict.set("Width", ow as i64);
    new_dict.set("Height", oh as i64);
    if !image_mask {
        new_dict.set(
            "BitsPerComponent",
            if class == Class::Bitonal { 1 } else { 8 },
        );
    }
    new_dict.remove(b"DecodeParms");
    new_dict.remove(b"Length");
    match enc {
        Encoding::Jpeg => new_dict.set("Filter", Object::Name(b"DCTDecode".to_vec())),
        Encoding::Flate { predictor_columns } => {
            new_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            if let Some(cols) = predictor_columns {
                let mut p = Dictionary::new();
                p.set("Predictor", 15);
                p.set("Colors", comps as i64);
                p.set("BitsPerComponent", 8);
                p.set("Columns", cols as i64);
                new_dict.set("DecodeParms", p);
            }
        }
    }
    let mut s = Stream::new(new_dict, data);
    s.allows_compression = false;
    Ok(Outcome::Replaced(Optimised { stream: s, changes }))
}

enum Encoding {
    Jpeg,
    Flate { predictor_columns: Option<usize> },
}

fn decode_jpeg(data: &[u8], w: usize, h: usize, comps: usize) -> Result<Vec<u8>> {
    let img = image::load_from_memory_with_format(data, image::ImageFormat::Jpeg)?;
    if img.width() as usize != w || img.height() as usize != h {
        bail!(
            "JPEG size {}×{} doesn't match /Width /Height {w}×{h}",
            img.width(),
            img.height()
        );
    }
    match (img, comps) {
        (image::DynamicImage::ImageLuma8(g), 1) => Ok(g.into_raw()),
        (image::DynamicImage::ImageRgb8(c), 3) => Ok(c.into_raw()),
        (img, _) => bail!(
            "JPEG colour type {:?} doesn't match {comps} components",
            img.color()
        ),
    }
}

fn encode_jpeg(pixels: &[u8], w: usize, h: usize, comps: usize, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, quality);
    enc.set_progressive(true);
    enc.set_optimized_huffman_tables(true);
    let ct = if comps == 1 {
        jpeg_encoder::ColorType::Luma
    } else {
        jpeg_encoder::ColorType::Rgb
    };
    enc.encode(pixels, w as u16, h as u16, ct)?;
    Ok(out)
}

/// Apply PNG row filters (Predictor 15), choosing per row by the usual
/// minimum-sum-of-absolute-differences heuristic.
fn png_predict(px: &[u8], w: usize, h: usize, comps: usize) -> Vec<u8> {
    let stride = w * comps;
    let mut out = Vec::with_capacity((stride + 1) * h);
    let zero = vec![0u8; stride];
    let mut cand = vec![vec![0u8; stride]; 5];
    for y in 0..h {
        let row = &px[y * stride..(y + 1) * stride];
        let up = if y > 0 {
            &px[(y - 1) * stride..y * stride]
        } else {
            &zero[..]
        };
        for i in 0..stride {
            let a = if i >= comps { row[i - comps] } else { 0 };
            let b = up[i];
            let c = if i >= comps { up[i - comps] } else { 0 };
            cand[0][i] = row[i];
            cand[1][i] = row[i].wrapping_sub(a);
            cand[2][i] = row[i].wrapping_sub(b);
            cand[3][i] = row[i].wrapping_sub(((a as u16 + b as u16) / 2) as u8);
            cand[4][i] = row[i].wrapping_sub(paeth(a, b, c));
        }
        let score = |r: &[u8]| {
            r.iter()
                .map(|&v| (v as i8).unsigned_abs() as u64)
                .sum::<u64>()
        };
        let best = (0..5).min_by_key(|&k| score(&cand[k])).unwrap();
        out.push(best as u8);
        out.extend_from_slice(&cand[best]);
    }
    out
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let (pa, pb, pc) = (
        (p - a as i16).abs(),
        (p - b as i16).abs(),
        (p - c as i16).abs(),
    );
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn rgb_to_gray(px: &[u8]) -> Vec<u8> {
    px.as_chunks::<3>()
        .0
        .iter()
        .map(|p| ((p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29 + 128) >> 8) as u8)
        .collect()
}

/// Expand 1-bit rows (padded to whole bytes) to one byte per pixel (0/255).
fn unpack_bits(raw: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
    let stride = w.div_ceil(8);
    if raw.len() < stride * h {
        bail!("bitonal image data too short");
    }
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let row = &raw[y * stride..];
        out.extend((0..w).map(|x| {
            if row[x / 8] & (0x80 >> (x % 8)) != 0 {
                255
            } else {
                0
            }
        }));
    }
    Ok(out)
}

fn pack_bits(px: &[u8], w: usize, h: usize) -> Vec<u8> {
    let stride = w.div_ceil(8);
    let mut out = vec![0u8; stride * h];
    for y in 0..h {
        for x in 0..w {
            if px[y * w + x] >= 128 {
                out[y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    out
}

/// Few distinct colours (line art, screenshots, charts) compress better
/// losslessly and look bad as JPEG.
fn looks_photographic(px: &[u8], comps: usize, w: usize, h: usize) -> bool {
    if w * h < 64 * 64 {
        return false;
    }
    // Gray images can't have more than 256 levels, so scale the bar.
    let threshold = if comps == 1 { 128 } else { 512 };
    let n = w * h;
    let step = (n / 8192).max(1);
    let mut seen = std::collections::HashSet::new();
    for i in (0..n).step_by(step) {
        let p = &px[i * comps..(i + 1) * comps];
        let key = p.iter().fold(0u32, |k, &v| (k << 8) | v as u32);
        seen.insert(key);
        if seen.len() > threshold {
            return true;
        }
    }
    false
}

/// Area-averaging (box filter with fractional coverage) downsampler for any
/// number of interleaved 8-bit channels. Only valid for shrinking.
pub fn resample_area(px: &[u8], w: usize, h: usize, comps: usize, nw: usize, nh: usize) -> Vec<u8> {
    let tmp = resample_axis(px, w, h, comps, nw, true);
    let out = resample_axis(&tmp, nw, h, comps, nh, false);
    out.into_iter()
        .map(|v| v.round().clamp(0.0, 255.0) as u8)
        .collect()
}

/// Resample along one axis. `horizontal` shrinks width `w` → `n`, otherwise height `h` → `n`.
fn resample_axis<T: Copy + Into<f32>>(
    px: &[T],
    w: usize,
    h: usize,
    comps: usize,
    n: usize,
    horizontal: bool,
) -> Vec<f32> {
    let src_len = if horizontal { w } else { h };
    let scale = src_len as f32 / n as f32;
    // For every output sample, the list of (source index, weight).
    let taps: Vec<Vec<(usize, f32)>> = (0..n)
        .map(|o| {
            let (start, end) = (o as f32 * scale, (o + 1) as f32 * scale);
            let mut t = Vec::new();
            let mut s = start.floor() as usize;
            while (s as f32) < end && s < src_len {
                let cov = (end.min(s as f32 + 1.0) - start.max(s as f32)) / scale;
                if cov > 0.0 {
                    t.push((s, cov));
                }
                s += 1;
            }
            t
        })
        .collect();
    let (ow, oh) = if horizontal { (n, h) } else { (w, n) };
    let mut out = vec![0f32; ow * oh * comps];
    for y in 0..oh {
        for x in 0..ow {
            let taps = &taps[if horizontal { x } else { y }];
            for c in 0..comps {
                let mut acc = 0.0;
                for &(s, wt) in taps {
                    let (sx, sy) = if horizontal { (s, y) } else { (x, s) };
                    acc += px[(sy * w + sx) * comps + c].into() * wt;
                }
                out[(y * ow + x) * comps + c] = acc;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_halves() {
        // 4×2 gray → 2×1: averages of 2×2 blocks.
        let px = [0, 100, 200, 255, 0, 100, 200, 255];
        assert_eq!(resample_area(&px, 4, 2, 1, 2, 1), vec![50, 228]);
    }

    #[test]
    fn resample_fractional_preserves_flat() {
        let px = vec![77u8; 7 * 5 * 3];
        let out = resample_area(&px, 7, 5, 3, 3, 2);
        assert!(out.iter().all(|&v| v == 77));
    }

    #[test]
    fn bits_roundtrip() {
        let raw = [0b1010_0000, 0b0101_1000];
        let px = unpack_bits(&raw, 5, 2).unwrap();
        assert_eq!(pack_bits(&px, 5, 2), raw);
    }

    #[test]
    fn png_predictor_is_invertible() {
        let (w, h, c) = (5, 3, 3);
        let px: Vec<u8> = (0..w * h * c).map(|i| (i * 37 % 251) as u8).collect();
        let enc = png_predict(&px, w, h, c);
        // Decode with lopdf's own predictor implementation via a Flate stream.
        let mut parms = Dictionary::new();
        parms.set("Predictor", 15);
        parms.set("Colors", c as i64);
        parms.set("Columns", w as i64);
        let mut d = Dictionary::new();
        d.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        d.set("DecodeParms", parms);
        let s = Stream::new(
            d,
            crate::deflate::FlateEncoder::VeryFast
                .compress(&enc)
                .unwrap(),
        );
        assert_eq!(s.decompressed_content().unwrap(), px);
    }
}
