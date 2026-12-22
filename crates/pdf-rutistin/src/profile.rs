//! Compression profiles: what to do to images, structure and metadata.
//!
//! Profiles are TOML files and can extend a built-in one with `base = "…"`.

use crate::deflate::FlateEncoder;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

crate::settings! {
    /// Settings for one image class (colour, grayscale or bitonal).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct ImageClass {
        /// Resolution that images are downsampled to.
        pub target_dpi: f32,
        /// Only downsample images whose effective resolution is above this.
        /// A negative value turns downsampling off.
        pub threshold_dpi: f32,
    }
}

impl crate::settings::Setting for ImageClass {
    const KIND: crate::settings::Kind =
        crate::settings::Kind::Nested(<Self as crate::settings::Settings>::FIELDS);
}

impl Default for ImageClass {
    fn default() -> Self {
        Self {
            target_dpi: 150.0,
            threshold_dpi: 225.0,
        }
    }
}

impl ImageClass {
    const fn new(target_dpi: f32, threshold_dpi: f32) -> Self {
        Self {
            target_dpi,
            threshold_dpi,
        }
    }

    const fn off() -> Self {
        Self {
            target_dpi: 0.0,
            threshold_dpi: -1.0,
        }
    }

    /// Scale factor (<1.0) to apply for an image at `effective_dpi`, if any.
    pub fn downscale_factor(&self, effective_dpi: f32) -> Option<f32> {
        if self.threshold_dpi < 0.0 || self.target_dpi <= 0.0 || effective_dpi <= self.threshold_dpi
        {
            return None;
        }
        let f = self.target_dpi / effective_dpi;
        (f < 1.0).then_some(f)
    }
}

crate::settings! {
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct Profile {
        pub name: String,

        // ---- Images ----
        /// Colour images
        pub color: ImageClass,
        /// Grayscale images
        pub grayscale: ImageClass,
        /// 1-bit images
        pub bitonal: ImageClass,
        /// JPEG quality, 1-100; 0 disables lossy (re-)encoding entirely.
        pub image_quality: u8,
        /// Allow converting losslessly compressed photographic images to JPEG.
        pub lossy_for_lossless_images: bool,
        /// Convert RGB images to grayscale.
        pub convert_to_grayscale: bool,
        /// Drop all image XObjects (leaves blank areas).
        pub remove_all_images: bool,
        /// Drop `/Alternates` image variants.
        pub strip_alternate_images: bool,

        // ---- Structure / cleanup ----
        /// Remove XMP metadata streams and the document information dictionary
        /// (except the title).
        pub strip_metadata: bool,
        /// Remove page thumbnails (`/Thumb`).
        pub remove_thumbnails: bool,
        /// Remove application private data (`/PieceInfo`).
        pub remove_piece_info: bool,
        /// Remove the logical structure tree (hurts accessibility).
        pub remove_structure_tree: bool,
        /// Remove link annotations.
        pub remove_links: bool,
        /// Merge byte-identical streams (fonts, images, ICC profiles…).
        pub deduplicate_streams: bool,
        /// Drop tables that PDF viewers don't use (text shaping, kerning, names…)
        /// from embedded TrueType and OpenType fonts. Text looks the same.
        pub strip_font_tables: bool,
        /// Recompress Flate streams at maximum compression.
        pub recompress_flate: bool,
        /// Flate encoder for everything this tool compresses.
        pub flate_encoder: FlateEncoder,
        /// Write the output with object streams and a cross-reference stream.
        pub object_streams: bool,
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self::web()
    }
}

impl Profile {
    /// Balanced default: 150 dpi images, JPEG quality 70.
    pub fn web() -> Self {
        Self {
            name: "web".into(),
            color: ImageClass::new(150.0, 225.0),
            grayscale: ImageClass::new(150.0, 225.0),
            bitonal: ImageClass::new(300.0, 450.0),
            image_quality: 70,
            lossy_for_lossless_images: true,
            convert_to_grayscale: false,
            remove_all_images: false,
            strip_alternate_images: true,
            strip_metadata: true,
            remove_thumbnails: true,
            remove_piece_info: true,
            remove_structure_tree: false,
            remove_links: false,
            deduplicate_streams: true,
            strip_font_tables: true,
            recompress_flate: true,
            flate_encoder: FlateEncoder::default_for_build(),
            object_streams: true,
        }
    }

    /// Smallest output: 96 dpi images, JPEG quality 50.
    pub fn screen() -> Self {
        Self {
            name: "screen".into(),
            color: ImageClass::new(96.0, 120.0),
            grayscale: ImageClass::new(96.0, 120.0),
            bitonal: ImageClass::new(200.0, 300.0),
            image_quality: 50,
            ..Self::web()
        }
    }

    /// High quality for printing: 300 dpi images, JPEG quality 85.
    pub fn print() -> Self {
        Self {
            name: "print".into(),
            color: ImageClass::new(300.0, 450.0),
            grayscale: ImageClass::new(300.0, 450.0),
            bitonal: ImageClass::new(600.0, 900.0),
            image_quality: 85,
            lossy_for_lossless_images: false,
            strip_metadata: false,
            ..Self::web()
        }
    }

    /// No quality loss at all: only structural optimisation.
    pub fn lossless() -> Self {
        Self {
            name: "lossless".into(),
            color: ImageClass::off(),
            grayscale: ImageClass::off(),
            bitonal: ImageClass::off(),
            image_quality: 0,
            lossy_for_lossless_images: false,
            strip_alternate_images: false,
            strip_metadata: false,
            ..Self::web()
        }
    }

    pub const BUILTIN: &[&str] = &["web", "screen", "print", "lossless"];

    pub fn builtin(name: &str) -> Option<Self> {
        match name {
            "web" => Some(Self::web()),
            "screen" => Some(Self::screen()),
            "print" => Some(Self::print()),
            "lossless" => Some(Self::lossless()),
            _ => None,
        }
    }

    /// Resolve a `--profile` argument: a built-in name or a TOML file.
    /// A TOML file may set `base = "<builtin>"` to start from a preset.
    pub fn load(spec: &str) -> Result<Self> {
        if let Some(p) = Self::builtin(spec) {
            return Ok(p);
        }
        let path = Path::new(spec);
        if !path.exists() {
            bail!(
                "unknown profile {spec:?}: not a file, and not one of the built-in profiles ({})",
                Self::BUILTIN.join(", ")
            );
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading profile {}", path.display()))?;
        Self::from_toml(&text).with_context(|| format!("parsing profile {}", path.display()))
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let mut table: toml::Table = toml::from_str(text)?;
        let base = match table.remove("base") {
            Some(toml::Value::String(b)) => {
                Self::builtin(&b).with_context(|| format!("unknown base profile {b:?}"))?
            }
            Some(_) => bail!("`base` must be a string"),
            None => Self::web(),
        };
        // Overlay the file's keys on the base profile.
        let mut merged = toml::Table::try_from(&base)?;
        merge(&mut merged, table);
        let profile: Profile = merged.try_into()?;
        profile.validate()?;
        Ok(profile)
    }

    /// Check value ranges that the types alone don't enforce.
    pub fn validate(&self) -> Result<()> {
        if self.image_quality > 100 {
            bail!("image_quality must be 0-100, got {}", self.image_quality);
        }
        Ok(())
    }

    /// Plain-language description of what this profile does, one point
    /// per line. Used for the CLI's profile line and the web page summary.
    pub fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (what, c) in [
            ("Colour images", &self.color),
            ("Grayscale images", &self.grayscale),
            ("1-bit images", &self.bitonal),
        ] {
            out.push(if c.threshold_dpi < 0.0 || c.target_dpi <= 0.0 {
                format!("{what} keep their resolution")
            } else {
                format!(
                    "{what} above {:.0} dpi are downsampled to {:.0} dpi",
                    c.threshold_dpi, c.target_dpi
                )
            });
        }
        out.push(match (self.image_quality, self.lossy_for_lossless_images) {
            (0, _) => "No lossy re-encoding: image quality is preserved".to_string(),
            (q, true) => format!(
                "Photos are (re-)encoded as JPEG at quality {q}, including losslessly stored ones"
            ),
            (q, false) => {
                format!("JPEGs are re-encoded at quality {q}; lossless images stay lossless")
            }
        });
        if self.convert_to_grayscale {
            out.push("Colour images are converted to grayscale".into());
        }
        if self.remove_all_images {
            out.push("All images are removed".into());
        }
        let removed: Vec<&str> = [
            (self.strip_metadata, "metadata"),
            (self.remove_thumbnails, "page thumbnails"),
            (self.remove_piece_info, "application data"),
            (self.strip_alternate_images, "alternate images"),
            (self.remove_structure_tree, "accessibility tags"),
            (self.remove_links, "links"),
        ]
        .into_iter()
        .filter_map(|(on, what)| on.then_some(what))
        .collect();
        if !removed.is_empty() {
            out.push(format!("Removes {}", join_words(&removed)));
        }
        let mut structure = Vec::new();
        if self.deduplicate_streams {
            structure.push("merges duplicate data");
        }
        if self.strip_font_tables {
            structure.push("trims unused tables from fonts");
        }
        if self.recompress_flate {
            structure.push("recompresses everything else");
        }
        if self.object_streams {
            structure.push("packs objects into compressed object streams");
        }
        if !structure.is_empty() {
            let s = join_words(&structure);
            out.push(format!("{}{}", s[..1].to_uppercase(), &s[1..]));
        }
        out.push(format!(
            "Compression effort: {}",
            self.flate_encoder.describe()
        ));
        out
    }

    /// One-line description: the name plus [`Profile::describe`].
    pub fn summary(&self) -> String {
        format!("{}: {}", self.name, self.describe().join("; "))
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).expect("profile serialises")
    }
}

fn join_words(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn merge(dst: &mut toml::Table, src: toml::Table) {
    for (k, v) in src {
        match (dst.get_mut(&k), v) {
            (Some(toml::Value::Table(d)), toml::Value::Table(s)) => merge(d, s),
            (_, v) => {
                dst.insert(k, v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_overlay_on_base() {
        let p = Profile::from_toml(
            "base = \"print\"\nimage_quality = 60\n[color]\ntarget_dpi = 200.0\n",
        )
        .unwrap();
        assert_eq!(p.image_quality, 60);
        assert_eq!(p.color.target_dpi, 200.0);
        assert_eq!(p.color.threshold_dpi, 450.0);
        assert!(!p.strip_metadata);
    }

    #[test]
    fn roundtrip() {
        let p = Profile::screen();
        let q = Profile::from_toml(&p.to_toml()).unwrap();
        assert_eq!(q.image_quality, p.image_quality);
    }

    #[test]
    fn unknown_key_rejected() {
        assert!(Profile::from_toml("bogus = 1").is_err());
    }

    #[test]
    fn downscale() {
        let c = ImageClass::new(150.0, 225.0);
        assert_eq!(c.downscale_factor(200.0), None);
        assert_eq!(c.downscale_factor(300.0), Some(0.5));
        assert_eq!(ImageClass::off().downscale_factor(10000.0), None);
    }
}
