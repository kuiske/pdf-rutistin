//! Turn the library's settings reflection into clap arguments, one per
//! profile setting, and write parsed values back into a [`Profile`].

use anyhow::{Context, Result};
use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use pdf_rutistin::Profile;
use pdf_rutistin::settings::{Field, Kind, Settings};

/// A flattened, CLI-facing view of one setting.
struct Flag {
    /// Dotted path into the profile's TOML form, e.g. `color.target_dpi`.
    path: Vec<&'static str>,
    /// `color-target-dpi`
    long: String,
    help: String,
    kind: &'static Kind,
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

fn flags() -> Vec<Flag> {
    fn walk(
        fields: &'static [Field],
        prefix: &[&'static str],
        context: Option<&str>,
        out: &mut Vec<Flag>,
    ) {
        for f in fields {
            let mut path = prefix.to_vec();
            path.push(f.key);
            let doc = f.help();
            match &f.kind {
                Kind::Skip => {}
                Kind::Nested(sub) => walk(sub, &path, Some(&doc), out),
                kind => out.push(Flag {
                    long: path.join("-").replace('_', "-"),
                    help: match context {
                        Some(c) if !c.is_empty() => format!("{c}: {}", lower_first(&doc)),
                        _ => doc,
                    },
                    path,
                    kind,
                }),
            }
        }
    }
    let mut out = Vec::new();
    walk(Profile::FIELDS, &[], None, &mut out);
    out
}

fn lookup<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (last, parents) = path.split_last()?;
    let mut t = table;
    for p in parents {
        t = t.get(*p)?.as_table()?;
    }
    t.get(*last)
}

/// "[web: 150, screen: 96, print: 300, lossless: -1]" for a setting.
fn defaults(path: &[&str]) -> String {
    let values: Vec<(&str, String)> = Profile::BUILTIN
        .iter()
        .filter_map(|name| {
            let table = toml::Table::try_from(Profile::builtin(name)?).ok()?;
            let v = match lookup(&table, path)? {
                toml::Value::Boolean(true) => "on".to_string(),
                toml::Value::Boolean(false) => "off".to_string(),
                toml::Value::Float(f) => f.to_string(),
                toml::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            Some((*name, v))
        })
        .collect();
    if values.windows(2).all(|w| w[0].1 == w[1].1)
        && let Some((_, v)) = values.first()
    {
        return format!("[all built-ins: {v}]");
    }
    let parts: Vec<String> = values.iter().map(|(n, v)| format!("{n}: {v}")).collect();
    format!("[{}]", parts.join(", "))
}

pub const HEADING: &str =
    "Profile overrides (applied on top of --profile; defaults per built-in profile in brackets)";

/// Add one argument per profile setting to `cmd`.
pub fn augment(mut cmd: Command) -> Command {
    for flag in flags() {
        let help = format!("{} {}", flag.help, defaults(&flag.path));
        let value_name = if flag.long.contains("dpi") {
            "DPI"
        } else {
            "N"
        };
        let arg = Arg::new(flag.long.clone())
            .long(flag.long.clone())
            .help(help)
            .help_heading(HEADING);
        cmd = match flag.kind {
            Kind::Bool => {
                // `--x`, `--x=false`; `require_equals` keeps `--x file.pdf` from
                // eating the file name as the value.
                let neg = format!("no-{}", flag.long);
                cmd.arg(
                    arg.value_name("BOOL")
                        .num_args(0..=1)
                        .require_equals(true)
                        .default_missing_value("true")
                        .value_parser(clap::builder::BoolishValueParser::new())
                        .hide_possible_values(true)
                        .conflicts_with(neg.clone()),
                )
                .arg(
                    Arg::new(neg.clone())
                        .long(neg)
                        .action(ArgAction::SetTrue)
                        .hide(true),
                )
            }
            Kind::U8 => cmd.arg(arg.value_name(value_name).value_parser(value_parser!(u8))),
            Kind::F32 => cmd.arg(
                arg.value_name(value_name)
                    .value_parser(value_parser!(f32))
                    .allow_negative_numbers(true),
            ),
            Kind::Choice(choices) => {
                // Only offer what this build supports.
                let values = choices
                    .iter()
                    .filter(|c| c.available)
                    .map(|c| PossibleValue::new(c.name).help(c.help()));
                cmd.arg(
                    arg.value_name("NAME")
                        .value_parser(PossibleValuesParser::new(values)),
                )
            }
            Kind::Nested(_) | Kind::Skip => unreachable!("flattened away"),
        };
    }
    cmd.after_help("Switches take --name, --name=false or --no-name.")
}

/// Apply any overrides given on the command line. Returns the `key=value`
/// pairs that were applied, for display.
pub fn apply(matches: &ArgMatches, profile: &mut Profile) -> Result<Vec<String>> {
    let mut table = toml::Table::try_from(&*profile)?;
    let mut applied = Vec::new();
    for flag in flags() {
        let id = flag.long.as_str();
        let value = match flag.kind {
            Kind::Bool => {
                let neg = format!("no-{id}");
                if matches.get_flag(&neg) {
                    Some(toml::Value::Boolean(false))
                } else {
                    matches
                        .get_one::<bool>(id)
                        .map(|b| toml::Value::Boolean(*b))
                }
            }
            Kind::U8 => matches
                .get_one::<u8>(id)
                .map(|v| toml::Value::Integer(*v as i64)),
            Kind::F32 => matches
                .get_one::<f32>(id)
                .map(|v| toml::Value::Float(*v as f64)),
            Kind::Choice(_) => matches
                .get_one::<String>(id)
                .map(|v| toml::Value::String(v.clone())),
            Kind::Nested(_) | Kind::Skip => None,
        };
        let Some(value) = value else { continue };
        let shown = match &value {
            toml::Value::String(v) => v.clone(),
            other => other.to_string(),
        };
        applied.push(format!("{}={shown}", flag.path.join(".")));
        let (last, parents) = flag.path.split_last().expect("non-empty path");
        let mut t = &mut table;
        for p in parents {
            t = t
                .get_mut(*p)
                .and_then(toml::Value::as_table_mut)
                .context("profile table missing")?;
        }
        t.insert(last.to_string(), value);
    }
    if !applied.is_empty() {
        let name = profile.name.clone();
        *profile = toml::Value::Table(table)
            .try_into()
            .context("applying profile overrides")?;
        profile.validate()?;
        profile.name = format!("{name} + {}", applied.join(", "));
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd() -> Command {
        augment(Command::new("t").arg(Arg::new("inputs").num_args(0..)))
    }

    #[test]
    fn every_leaf_setting_has_a_flag() {
        let longs: Vec<String> = flags().into_iter().map(|f| f.long).collect();
        assert!(longs.contains(&"image-quality".to_string()));
        assert!(longs.contains(&"color-target-dpi".to_string()));
        assert!(longs.contains(&"bitonal-threshold-dpi".to_string()));
        assert!(!longs.contains(&"name".to_string()));
        cmd().debug_assert();
    }

    #[test]
    fn overrides_apply() {
        let m = cmd()
            .try_get_matches_from([
                "t",
                "--image-quality",
                "55",
                "--color-threshold-dpi",
                "-1",
                "--no-strip-metadata",
                "--convert-to-grayscale",
                "in.pdf",
            ])
            .unwrap();
        let mut p = Profile::web();
        let applied = apply(&m, &mut p).unwrap();
        assert_eq!(applied.len(), 4);
        assert_eq!(p.image_quality, 55);
        assert_eq!(p.color.threshold_dpi, -1.0);
        assert_eq!(p.color.target_dpi, 150.0);
        assert!(!p.strip_metadata);
        assert!(p.convert_to_grayscale);
        assert_eq!(
            m.get_many::<String>("inputs").unwrap().collect::<Vec<_>>(),
            ["in.pdf"]
        );
    }

    #[test]
    fn bool_with_value_and_conflict() {
        let m = cmd()
            .try_get_matches_from(["t", "--object-streams=no"])
            .unwrap();
        let mut p = Profile::web();
        apply(&m, &mut p).unwrap();
        assert!(!p.object_streams);
        assert!(
            cmd()
                .try_get_matches_from(["t", "--object-streams", "--no-object-streams"])
                .is_err()
        );
    }

    #[test]
    fn quality_range_checked() {
        let m = cmd()
            .try_get_matches_from(["t", "--image-quality", "150"])
            .unwrap();
        assert!(apply(&m, &mut Profile::web()).is_err());
    }
}
