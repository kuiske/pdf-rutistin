/// Like `println!`, but ignores write errors: a closed pipe (`| head`)
/// must not abort compressing the remaining files.
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

mod overrides;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser};
use pdf_rutistin::Profile;
use pdf_rutistin::engine;
use pdf_rutistin::report::human;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Shrink PDF files: recompress and downsample images, drop metadata and
/// cruft, merge duplicate streams and rewrite with object streams.
#[derive(Parser, Debug)]
#[command(version)]
struct Cli {
    /// PDF files or folders to compress.
    #[arg(required_unless_present = "dump_profile")]
    inputs: Vec<PathBuf>,

    /// Output folder, or one output file per input file.
    /// Without this, writes `<name>-compressed.pdf` next to each input.
    #[arg(short, long, num_args = 1.., conflicts_with = "replace")]
    output: Vec<PathBuf>,

    /// Replace the originals (they're moved to the Trash).
    #[arg(long)]
    replace: bool,

    /// Built-in profile (web, screen, print, lossless) or a TOML profile file.
    #[arg(short, long, default_value = "web")]
    profile: String,

    /// Recurse into subfolders of folder inputs.
    #[arg(short = 's', long)]
    subfolders: bool,

    /// Password for encrypted PDFs. The output is written unencrypted.
    #[arg(long)]
    password: Option<String>,

    /// Write the output even if it is not smaller than the input.
    #[arg(long)]
    force: bool,

    /// Print the given profile (with any overrides) as TOML and exit.
    #[arg(long, value_name = "PROFILE", num_args = 0..=1, default_missing_value = "web")]
    dump_profile: Option<String>,

    /// Only print one line per file instead of the full report of what
    /// was removed, recompressed or kept, and why.
    #[arg(short, long)]
    quiet: bool,
}

struct Task {
    input: PathBuf,
    output: PathBuf,
}

fn main() -> ExitCode {
    // The derived CLI, plus one flag per profile setting generated from the
    // profile structs themselves.
    let matches = overrides::augment(Cli::command()).get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    match run(&cli, &matches) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: &Cli, matches: &clap::ArgMatches) -> Result<bool> {
    if let Some(spec) = &cli.dump_profile {
        let mut profile = Profile::load(spec)?;
        overrides::apply(matches, &mut profile)?;
        print!("{}", profile.to_toml());
        return Ok(true);
    }
    let mut profile = Profile::load(&cli.profile)?;
    overrides::apply(matches, &mut profile)?;
    if !cli.quiet {
        say!("Profile: {}", profile.name);
        for line in profile.describe() {
            say!("  · {line}");
        }
    }
    let tasks = plan(cli)?;
    if tasks.is_empty() {
        bail!("no PDF files found");
    }

    let mut ok = true;
    let (mut total_in, mut total_out) = (0u64, 0u64);
    for task in &tasks {
        match compress_one(task, &profile, cli) {
            Ok((before, after)) => {
                total_in += before;
                total_out += after;
            }
            Err(e) => {
                ok = false;
                eprintln!("{}: {e:#}", task.input.display());
            }
        }
    }
    if tasks.len() > 1 {
        say!(
            "Total: {} → {} ({})",
            human(total_in),
            human(total_out),
            percent(total_in, total_out)
        );
    }
    Ok(ok)
}

fn compress_one(task: &Task, profile: &Profile, cli: &Cli) -> Result<(u64, u64)> {
    let input = std::fs::read(&task.input).context("reading input")?;
    if !cli.quiet {
        say!("\n━━ {}", task.input.display());
    }
    let engine::Optimisation { output, report, .. } =
        engine::optimise(&input, profile, cli.password.as_deref())?;
    if !cli.quiet {
        use std::io::Write;
        // Write errors (e.g. a closed pipe from `| head`) must not stop the
        // actual work, so they're ignored here.
        let mut out = std::io::stdout().lock();
        for line in report.into_lines() {
            if writeln!(out, "{line}").is_err() {
                break;
            }
        }
        let _ = writeln!(out);
    }

    let (before, after) = (input.len() as u64, output.len() as u64);
    let kept_original = after >= before && !cli.force;
    let bytes = if kept_original { &input } else { &output };

    if cli.replace {
        if kept_original {
            say!(
                "Could not make {} smaller; left it unchanged",
                task.input.display()
            );
            return Ok((before, before));
        }
        // Write next to the original first so a failure leaves it intact.
        let tmp = sibling_temp(&task.output);
        std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        if let Err(e) = move_to_trash(&task.input) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).context("moving original to the Trash");
        }
        std::fs::rename(&tmp, &task.output).context("moving output into place")?;
    } else {
        if let Some(dir) = task.output.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = sibling_temp(&task.output);
        std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &task.output).context("moving output into place")?;
    }

    let after = bytes.len() as u64;
    if kept_original {
        say!(
            "Could not make {} smaller; copied it unchanged to {}",
            task.input.display(),
            task.output.display()
        );
    } else {
        say!(
            "Compressed {} by {} ({} → {}) → {}",
            task.input.display(),
            percent(before, after),
            human(before),
            human(after),
            task.output.display()
        );
    }
    Ok((before, after))
}

fn move_to_trash(path: &Path) -> Result<(), trash::Error> {
    #[allow(unused_mut)]
    let mut ctx = trash::TrashContext::default();
    // The default Finder method needs Automation permission for Finder.
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        ctx.set_delete_method(DeleteMethod::NsFileManager);
    }
    ctx.delete(path)
}

fn sibling_temp(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.tmp", std::process::id()))
}

fn is_pdf(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// Expand inputs to (file, path relative to the input root) pairs.
fn collect_inputs(cli: &Cli) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut out = Vec::new();
    for input in &cli.inputs {
        if input.is_dir() {
            let depth = if cli.subfolders { usize::MAX } else { 1 };
            let mut found: Vec<_> = walkdir::WalkDir::new(input)
                .max_depth(depth)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file() && is_pdf(e.path()))
                // Don't re-compress our own outputs.
                .filter(|e| !e.file_name().to_string_lossy().ends_with("-compressed.pdf"))
                .map(|e| {
                    let rel = e
                        .path()
                        .strip_prefix(input)
                        .unwrap_or(e.path())
                        .to_path_buf();
                    (e.into_path(), rel)
                })
                .collect();
            found.sort();
            out.extend(found);
        } else if input.is_file() {
            let name = PathBuf::from(input.file_name().context("input has no file name")?);
            out.push((input.clone(), name));
        } else {
            bail!("{}: no such file or folder", input.display());
        }
    }
    Ok(out)
}

fn plan(cli: &Cli) -> Result<Vec<Task>> {
    let inputs = collect_inputs(cli)?;
    if cli.replace {
        return Ok(inputs
            .into_iter()
            .map(|(i, _)| Task {
                output: i.clone(),
                input: i,
            })
            .collect());
    }
    match cli.output.as_slice() {
        [] => Ok(inputs
            .into_iter()
            .map(|(i, _)| {
                let stem = i
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                Task {
                    output: i.with_file_name(format!("{stem}-compressed.pdf")),
                    input: i,
                }
            })
            .collect()),
        [single] if single.is_dir() || !is_pdf(single) => Ok(inputs
            .into_iter()
            .map(|(i, rel)| Task {
                output: single.join(rel),
                input: i,
            })
            .collect()),
        outputs => {
            if outputs.len() != inputs.len() {
                bail!(
                    "got {} output files for {} input files",
                    outputs.len(),
                    inputs.len()
                );
            }
            Ok(inputs
                .into_iter()
                .zip(outputs)
                .map(|((i, _), o)| Task {
                    input: i,
                    output: o.clone(),
                })
                .collect())
        }
    }
    .and_then(|tasks: Vec<Task>| {
        for t in &tasks {
            if !cli.replace && same_file(&t.input, &t.output) {
                bail!(
                    "{}: output would overwrite the input (use --replace)",
                    t.input.display()
                );
            }
        }
        Ok(tasks)
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn percent(before: u64, after: u64) -> String {
    if before == 0 {
        return "0%".into();
    }
    format!("{:.1}%", (1.0 - after as f64 / before as f64) * 100.0)
}
