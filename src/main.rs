use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};

use miglint::config::{self, Config};
use miglint::git::Repo;
use miglint::models::{IgnoredStatus, Model, ignored_status, parse_models};
use miglint::report::{Paths, render, render_github};
use miglint::rules::Severity;
use miglint::schema::Schema;
use miglint::{diff, rules, schema};

/// Schema files to look for when no path is given, in order.
const DEFAULT_PATHS: [&str; 3] = ["Schemafile", "db/Schemafile", "db/schema.rb"];

/// Statically checks Rails schema changes without connecting to a database.
///
/// Compares the changed schema (the working file) with the one at the git merge base.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Schema file to check. If omitted, looks for Schemafile, db/Schemafile, then db/schema.rb
    path: Option<PathBuf>,

    /// Git ref (branch, tag, or commit) to compare against. Compares with the merge base of this ref and HEAD.
    /// Defaults to origin's default branch
    #[arg(long, conflicts_with = "old")]
    base: Option<String>,

    /// Old schema file to compare against, instead of using git
    #[arg(long)]
    old: Option<PathBuf>,

    /// Config file. Defaults to .miglint.yml at the git repository root (the current directory with --old).
    /// If it doesn't exist, nothing is ignored
    #[arg(long)]
    config: Option<PathBuf>,

    /// Output format. github annotates the PR diff in GitHub Actions
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    /// For terminals
    Text,
    /// GitHub Actions workflow commands (annotations)
    Github,
}

fn main() -> ExitCode {
    match run(&Cli::parse()) {
        Ok(true) => ExitCode::from(1),
        Ok(false) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("miglint: {error:#}");
            ExitCode::from(2)
        }
    }
}

/// Runs the checks and prints the results. Returns `true` if there are errors.
fn run(cli: &Cli) -> Result<bool> {
    let path = match &cli.path {
        Some(path) => path.clone(),
        None => find_default_path()?,
    };
    let new = parse_schema(&read(&path)?, &path.display().to_string())?;
    let new_label = path.display().to_string();

    // Only when comparing with git can models' ignored_columns be compared with the deployed state
    let mut git_base = None;
    let (old, old_label) = match &cli.old {
        Some(old_path) => {
            let label = old_path.display().to_string();
            (parse_schema(&read(old_path)?, &label)?, label)
        }
        None => {
            let repo = Repo::discover(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?;
            let base = repo.merge_base(cli.base.as_deref())?;
            let label = format!("{}:{}", base.name, repo.relative(&path)?);
            // If the file doesn't exist at the merge base, treat it as created from an empty schema
            let source = repo.show(&base.commit, &path)?.unwrap_or_default();
            git_base = Some((repo, base.commit));
            (parse_schema(&source, &label)?, label)
        }
    };

    let operations = diff::diff(&old, &new);
    let removes_columns = operations
        .iter()
        .any(|operation| matches!(operation, diff::Operation::RemoveColumn { .. }));
    let new_models = match &git_base {
        Some((repo, _)) if removes_columns => read_models(repo.root())?,
        _ => Vec::new(),
    };
    let findings = rules::check(&operations, |table, column| match &git_base {
        None => IgnoredStatus::NotChecked,
        Some((repo, commit)) => ignored_status(table, column, &new_models, |relative| {
            // If it can't be read, treat the model as absent at the merge base (i.e. not deployed)
            repo.show_relative(commit, relative)
                .ok()
                .flatten()
                .map(|source| parse_models(relative, &source))
                .unwrap_or_default()
        }),
    });

    // Look for the config file at the repository root when using git, otherwise in the current directory
    let config_path = match (&cli.config, &git_base) {
        (Some(path), _) => path.clone(),
        (None, Some((repo, _))) => repo.root().join(config::FILE_NAME),
        (None, None) => PathBuf::from(config::FILE_NAME),
    };
    let config = Config::load(&config_path)?;
    let (suppressed, findings): (Vec<_>, Vec<_>) = findings
        .into_iter()
        .partition(|finding| config.ignores(finding));

    let output = match cli.format {
        Format::Text => render(
            &findings,
            suppressed.len(),
            &Paths {
                old: &old_label,
                new: &new_label,
            },
        ),
        Format::Github => {
            // Annotation paths are relative to the repository root. Without git, use the given path as is
            let new_path = match &git_base {
                Some((repo, _)) => repo.relative(&path)?,
                None => new_label.clone(),
            };
            render_github(&findings, suppressed.len(), &new_path)
        }
    };
    print!("{output}");
    Ok(findings
        .iter()
        .any(|finding| finding.severity == Severity::Error))
}

fn find_default_path() -> Result<PathBuf> {
    match DEFAULT_PATHS
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
    {
        Some(path) => Ok(path),
        None => bail!(
            "no schema file found (looked for {}); pass a path",
            DEFAULT_PATHS.join(", ")
        ),
    }
}

/// Reads all models under `app/models` in the working tree.
fn read_models(root: &Path) -> Result<Vec<Model>> {
    let mut models = Vec::new();
    let mut directories = vec![root.join("app/models")];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rb") {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                let relative: Vec<_> = relative
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect();
                models.extend(parse_models(&relative.join("/"), &read(&path)?));
            }
        }
    }
    Ok(models)
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

fn parse_schema(source: &str, label: &str) -> Result<Schema> {
    schema::parse(source).with_context(|| format!("cannot parse {label}"))
}
