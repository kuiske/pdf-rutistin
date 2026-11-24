//! WebAssembly bindings: a settings schema (generated from the same
//! reflection the CLI uses), built-in profiles, and `optimise`.

use pdf_rutistin::settings::{Field, Kind, Settings};
use pdf_rutistin::{Profile, Progress};
use serde::Serialize;
use wasm_bindgen::prelude::*;

#[wasm_bindgen(start)]
fn start() {
    console_error_panic_hook::set_once();
}

#[derive(Serialize)]
struct SchemaChoice {
    name: &'static str,
    help: String,
    available: bool,
}

#[derive(Serialize)]
struct SchemaField {
    key: &'static str,
    help: String,
    /// "bool" | "u8" | "f32" | "choice" | "group"
    kind: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    choices: Vec<SchemaChoice>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    fields: Vec<SchemaField>,
}

fn schema_fields(fields: &'static [Field]) -> Vec<SchemaField> {
    fields
        .iter()
        .filter_map(|f| {
            let mut out = SchemaField {
                key: f.key,
                help: f.help(),
                kind: "",
                choices: vec![],
                fields: vec![],
            };
            out.kind = match &f.kind {
                Kind::Bool => "bool",
                Kind::U8 => "u8",
                Kind::F32 => "f32",
                Kind::Choice(choices) => {
                    out.choices = choices
                        .iter()
                        .map(|c| SchemaChoice {
                            name: c.name,
                            help: c.help(),
                            available: c.available,
                        })
                        .collect();
                    "choice"
                }
                Kind::Nested(sub) => {
                    out.fields = schema_fields(sub);
                    "group"
                }
                Kind::Skip => return None,
            };
            Some(out)
        })
        .collect()
}

#[derive(Serialize)]
struct Schema {
    fields: Vec<SchemaField>,
    builtins: &'static [&'static str],
    default_profile: &'static str,
}

/// JSON description of every profile setting: key, help text (from the doc
/// comments), kind, and for choices which options this build supports.
#[wasm_bindgen]
pub fn schema() -> String {
    let s = Schema {
        fields: schema_fields(Profile::FIELDS),
        builtins: Profile::BUILTIN,
        default_profile: "web",
    };
    serde_json::to_string(&s).expect("schema serialises")
}

/// A built-in profile ("web", "screen", …) as JSON.
#[wasm_bindgen(js_name = builtinProfile)]
pub fn builtin_profile(name: &str) -> Result<String, JsError> {
    let p = Profile::builtin(name)
        .ok_or_else(|| JsError::new(&format!("no built-in profile {name:?}")))?;
    Ok(serde_json::to_string(&p)?)
}

/// The engine wants a `Sync` callback because it may report from worker
/// threads. On wasm32 without atomics there is exactly one thread, so a JS
/// function can't be called concurrently.
struct JsProgress(js_sys::Function);
// SAFETY: wasm32-unknown-unknown (as built here, without the atomics
// feature) is single-threaded; rayon runs everything on the calling thread.
unsafe impl Sync for JsProgress {}

#[wasm_bindgen]
pub struct Squeezed {
    output: Vec<u8>,
    report: String,
}

#[wasm_bindgen]
impl Squeezed {
    /// The optimised PDF.
    #[wasm_bindgen(getter)]
    pub fn output(&self) -> Vec<u8> {
        self.output.clone()
    }

    /// The full report, one line per entry.
    #[wasm_bindgen(getter)]
    pub fn report(&self) -> String {
        self.report.clone()
    }
}

/// Optimise a PDF with a profile given as JSON (missing keys take the
/// `web` profile's values).
///
/// `on_progress(phase, done, total)` is called as work proceeds.
#[wasm_bindgen]
pub fn optimise(
    input: &[u8],
    profile_json: &str,
    password: Option<String>,
    on_progress: Option<js_sys::Function>,
) -> Result<Squeezed, JsError> {
    let profile: Profile = serde_json::from_str(profile_json)?;
    profile
        .validate()
        .map_err(|e| JsError::new(&format!("{e:#}")))?;
    let mut report = format!("── Profile: {}\n", profile.name);
    for line in profile.describe() {
        report.push_str(&format!("   · {line}\n"));
    }
    let callback = on_progress.map(JsProgress);
    let notify = |p: Progress| {
        if let Some(cb) = &callback {
            let _ = cb.0.call3(
                &JsValue::NULL,
                &p.phase.label().into(),
                &(p.done as u32).into(),
                &(p.total as u32).into(),
            );
        }
    };
    let result =
        pdf_rutistin::optimise_with_progress(input, &profile, password.as_deref(), &notify)
            .map_err(|e| JsError::new(&format!("{e:#}")))?;
    for line in result.report.into_lines() {
        report.push_str(&line);
        report.push('\n');
    }
    Ok(Squeezed {
        output: result.output,
        report,
    })
}

/// Render a profile (JSON) as TOML that the CLI's `--profile` accepts.
#[wasm_bindgen(js_name = profileToml)]
pub fn profile_toml(profile_json: &str) -> Result<String, JsError> {
    let profile: Profile = serde_json::from_str(profile_json)?;
    Ok(profile.to_toml())
}

/// Plain-language description of a profile (JSON), one point per entry,
/// as a JSON array of strings.
#[wasm_bindgen(js_name = describeProfile)]
pub fn describe_profile(profile_json: &str) -> Result<String, JsError> {
    let profile: Profile = serde_json::from_str(profile_json)?;
    Ok(serde_json::to_string(&profile.describe())?)
}
