//! PDF size optimisation: recompress and downsample images,
//! strip metadata and other optional structures, merge duplicate streams,
//! and rewrite with object streams.
//!
//! The entry point is [`optimise`], which takes the bytes of a PDF and a
//! [`Profile`] and returns the new bytes plus a [`Report`] of every
//! decision made. Nothing here touches the file system, so it builds for
//! `wasm32-unknown-unknown`.

pub mod deflate;
pub mod engine;
pub mod fonts;
pub mod images;
pub mod placement;
pub mod profile;
pub mod report;
pub mod settings;

pub use deflate::FlateEncoder;
pub use engine::{Optimisation, Phase, Progress, optimise, optimise_with_progress};
pub use profile::Profile;
pub use report::Report;
