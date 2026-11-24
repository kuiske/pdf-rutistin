//! Reflection for profile structs, so that front ends (the CLI, a future
//! wasm UI) can list every setting with its doc comment and type without the
//! settings being declared twice.
//!
//! Wrap a struct in [`settings!`](crate::settings!) and it gains a
//! [`Settings::FIELDS`] table.

/// What kind of value a setting holds.
pub enum Kind {
    Bool,
    U8,
    F32,
    /// One of a fixed set of names (a unit-variant enum serialised as a string).
    Choice(&'static [Choice]),
    /// A sub-table of settings (e.g. per-image-class options).
    Nested(&'static [Field]),
    /// Not exposed on the command line.
    Skip,
}

pub struct Field {
    pub key: &'static str,
    /// Raw doc comment lines, newline-separated, each with a leading space.
    pub doc: &'static str,
    pub kind: Kind,
}

pub struct Choice {
    /// The serialised name, e.g. `fast`.
    pub name: &'static str,
    pub doc: &'static str,
    /// Whether this build supports it (e.g. a C library left out of wasm).
    pub available: bool,
}

/// Turn raw doc-comment lines into one line of help text.
pub fn doc_text(doc: &str) -> String {
    doc.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl Field {
    pub fn help(&self) -> String {
        doc_text(self.doc)
    }
}

impl Choice {
    pub fn help(&self) -> String {
        doc_text(self.doc)
    }
}

pub trait Setting {
    const KIND: Kind;
}

pub trait Settings {
    const FIELDS: &'static [Field];
}

impl Setting for bool {
    const KIND: Kind = Kind::Bool;
}
impl Setting for u8 {
    const KIND: Kind = Kind::U8;
}
impl Setting for f32 {
    const KIND: Kind = Kind::F32;
}
impl Setting for String {
    const KIND: Kind = Kind::Skip;
}

/// Define a settings struct. Emits the struct as written, plus a
/// `Settings` impl listing its fields. Fields may carry doc comments only.
#[macro_export]
macro_rules! settings {
    (
        $(#[$smeta:meta])*
        pub struct $name:ident {
            $( $(#[doc = $doc:literal])* pub $field:ident : $ty:ty, )*
        }
    ) => {
        $(#[$smeta])*
        pub struct $name {
            $( $(#[doc = $doc])* pub $field: $ty, )*
        }

        impl $crate::settings::Settings for $name {
            const FIELDS: &'static [$crate::settings::Field] = &[
                $( $crate::settings::Field {
                    key: stringify!($field),
                    doc: concat!($($doc, "\n",)* ""),
                    kind: <$ty as $crate::settings::Setting>::KIND,
                }, )*
            ];
        }
    };
}

/// Define a unit-variant enum used as a [`Kind::Choice`] setting. Each
/// variant gets a serialised name, an optional availability condition, and
/// its doc comment as help:
///
/// ```ignore
/// choices! {
///     #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
///     pub enum Speed {
///         /// Quick.
///         Quick = "quick",
///         /// Needs the C library.
///         Native = "native" if NATIVE_AVAILABLE,
///     }
/// }
/// ```
#[macro_export]
macro_rules! choices {
    (
        $(#[$emeta:meta])*
        pub enum $name:ident {
            $( $(#[doc = $doc:literal])* $variant:ident = $str:literal $(if $avail:expr)? ),* $(,)?
        }
    ) => {
        $(#[$emeta])*
        pub enum $name {
            $( $(#[doc = $doc])* #[serde(rename = $str)] $variant, )*
        }

        impl $name {
            /// The serialised name.
            pub const fn name(self) -> &'static str {
                match self { $( Self::$variant => $str, )* }
            }
        }

        impl $crate::settings::Setting for $name {
            const KIND: $crate::settings::Kind = $crate::settings::Kind::Choice(&[
                $( $crate::settings::Choice {
                    name: $str,
                    doc: concat!($($doc, "\n",)* ""),
                    available: true $(&& $avail)?,
                }, )*
            ]);
        }
    };
}
