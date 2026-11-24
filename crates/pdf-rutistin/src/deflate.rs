//! Flate (zlib-wrapped DEFLATE) encoders. PDF readers don't care which
//! encoder produced a stream, so this is purely a size/time trade-off.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::Write;

/// Whether the libdeflate encoder is compiled in (it's C, so not on wasm).
pub const LIBDEFLATE_AVAILABLE: bool =
    cfg!(all(feature = "libdeflate", not(target_arch = "wasm32")));

/// zopfli iterations for `slow`. On real PDFs, 1 → 5 iterations gains about
/// 0.7% for 1.5× the time; beyond 5 it's ~0.1% for another 1.5×.
const ZOPFLI_ITERATIONS: u64 = 5;

crate::choices! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub enum FlateEncoder {
        /// miniz (pure Rust) at level 9.
        VeryFast = "very-fast",
        /// libdeflate at level 12: ~4-7% smaller than very-fast, ~5-20× slower.
        Fast = "fast" if LIBDEFLATE_AVAILABLE,
        /// zopfli (pure Rust): another ~0.3-3% smaller than fast, ~25-50× slower than it.
        Slow = "slow",
    }
}

impl FlateEncoder {
    /// `Fast` where libdeflate is available, otherwise `VeryFast`.
    pub const fn default_for_build() -> Self {
        if LIBDEFLATE_AVAILABLE {
            Self::Fast
        } else {
            Self::VeryFast
        }
    }

    /// The encoder that will actually run: `Fast` falls back to `VeryFast`
    /// when libdeflate isn't compiled in.
    pub const fn effective(self) -> Self {
        match self {
            Self::Fast if !LIBDEFLATE_AVAILABLE => Self::VeryFast,
            other => other,
        }
    }

    /// A quicker encoder good enough to compare candidate encodings with,
    /// before spending the real effort on the winner.
    pub const fn estimator(self) -> Self {
        match self.effective() {
            Self::Slow => Self::default_for_build(),
            other => other,
        }
    }

    /// e.g. "fast (libdeflate L12)"
    pub fn describe(self) -> String {
        let e = self.effective();
        let lib = match e {
            Self::VeryFast => "miniz L9".to_string(),
            Self::Fast => "libdeflate L12".to_string(),
            Self::Slow => format!("zopfli ×{ZOPFLI_ITERATIONS}"),
        };
        if e == self {
            format!("{} ({lib})", self.name())
        } else {
            format!("{} unavailable → {} ({lib})", self.name(), e.name())
        }
    }

    /// Compress `data` into a zlib stream.
    pub fn compress(self, data: &[u8]) -> Result<Vec<u8>> {
        match self.effective() {
            Self::VeryFast => {
                let mut e = flate2::write::ZlibEncoder::new(
                    Vec::with_capacity(data.len() / 2),
                    flate2::Compression::best(),
                );
                e.write_all(data)?;
                Ok(e.finish()?)
            }
            #[cfg(all(feature = "libdeflate", not(target_arch = "wasm32")))]
            Self::Fast => {
                let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::best());
                let mut out = vec![0; c.zlib_compress_bound(data.len())];
                let n = c
                    .zlib_compress(data, &mut out)
                    .map_err(|e| anyhow::anyhow!("libdeflate: {e:?}"))?;
                out.truncate(n);
                Ok(out)
            }
            #[cfg(not(all(feature = "libdeflate", not(target_arch = "wasm32"))))]
            Self::Fast => unreachable!("effective() never returns Fast without libdeflate"),
            Self::Slow => {
                let mut out = Vec::with_capacity(data.len() / 2);
                let options = zopfli::Options {
                    iteration_count: std::num::NonZeroU64::new(ZOPFLI_ITERATIONS)
                        .expect("non-zero"),
                    ..Default::default()
                };
                zopfli::compress(options, zopfli::Format::Zlib, data, &mut out)?;
                Ok(out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Kind, Setting};
    use std::io::Read;

    #[test]
    fn all_encoders_roundtrip() {
        let data: Vec<u8> = (0..20_000u32)
            .map(|i| (i % 251) as u8 ^ (i / 97) as u8)
            .collect();
        let mut sizes = Vec::new();
        for enc in [
            FlateEncoder::VeryFast,
            FlateEncoder::Fast,
            FlateEncoder::Slow,
        ] {
            let z = enc.compress(&data).unwrap();
            let mut back = Vec::new();
            flate2::read::ZlibDecoder::new(&z[..])
                .read_to_end(&mut back)
                .unwrap();
            assert_eq!(back, data, "{enc:?}");
            sizes.push(z.len());
        }
        assert!(
            sizes[2] <= sizes[0],
            "zopfli should not lose to miniz: {sizes:?}"
        );
    }

    #[test]
    fn serialised_names_match_choices() {
        let Kind::Choice(choices) = FlateEncoder::KIND else {
            panic!()
        };
        for (c, e) in choices.iter().zip([
            FlateEncoder::VeryFast,
            FlateEncoder::Fast,
            FlateEncoder::Slow,
        ]) {
            assert_eq!(c.name, e.name());
            assert_eq!(toml::Value::try_from(e).unwrap().as_str(), Some(c.name));
        }
    }
}
