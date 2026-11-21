use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};

use miglint::config::{self, Config};
use miglint::git::{Repo, TreeEntry};
use miglint::models::{IgnoredStatus, Models, ignored_status};
use miglint::report::{Paths, render, render_github};
use miglint::rules::Severity;
use miglint::schema::{Schema, join_path};
use miglint::version::Version;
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
    let mut repo = match cli.old {
        Some(_) => None,
        None => Some(Repo::discover(dir_of(&path))?),
    };
    // The config is read first, because the versions in it change how schema files are read.
    // It is looked up at the repository root when using git, otherwise in the current directory
    let config_path = match (&cli.config, &repo) {
        (Some(path), _) => path.clone(),
        (None, Some(repo)) => repo.root().join(config::FILE_NAME),
        (None, None) => PathBuf::from(config::FILE_NAME),
    };
    let config = Config::load(&config_path, cli.config.is_some())?;
    let versions = config.versions()?;

    let new_label = path.display().to_string();
    let new = parse_schema(
        &read(&path)?,
        &new_label,
        &fs_loader(dir_of(&path)),
        versions.activerecord,
    )?;

    let mut notices = Vec::new();
    // Only when comparing with git can models' ignored_columns be compared with the deployed state
    let mut git_base = None;
    let (old, old_label) = match &cli.old {
        Some(old_path) => {
            let label = old_path.display().to_string();
            let source = read(old_path)?;
            (
                parse_schema(
                    &source,
                    &label,
                    &fs_loader(dir_of(old_path)),
                    versions.activerecord,
                )?,
                label,
            )
        }
        None => {
            let repo = repo.take().context("no git repository")?;
            let base = repo.merge_base(cli.base.as_deref())?;
            let relative = repo.relative(&path)?;
            let label = format!("{}:{relative}", base.name);
            let schema_dir = parent_dir(&relative);
            let old = match repo.show(&base.commit, &path)? {
                Some(source) => {
                    let load = |required: &str| -> Result<Option<String>> {
                        if required.starts_with('/') {
                            return Ok(None);
                        }
                        repo.show_relative(&base.commit, &join_path(&schema_dir, required))?
                            .map(|bytes| String::from_utf8(bytes).context("not UTF-8"))
                            .transpose()
                    };
                    parse_schema(&source, &label, &load, versions.activerecord)?
                }
                // Treated as created from an empty schema, which is reported so that it is never silent
                None => {
                    let mut found_instead = None;
                    for candidate in DEFAULT_PATHS {
                        if candidate != relative
                            && repo.show_relative(&base.commit, candidate)?.is_some()
                        {
                            found_instead = Some(candidate);
                            break;
                        }
                    }
                    notices.push(rules::missing_base_schema(
                        &base.name,
                        &relative,
                        found_instead,
                    ));
                    Schema::default()
                }
            };
            git_base = Some((repo, base.commit, relative));
            (old, label)
        }
    };

    let operations = diff::diff(&old, &new);
    let removes_columns = operations
        .iter()
        .any(|operation| matches!(operation, diff::Operation::RemoveColumn { .. }));
    let (base_models, head_models, models_dir) = match &git_base {
        Some((repo, commit, relative)) if removes_columns => {
            let models_dir = models_dir_for(relative);
            (
                read_base_models(repo, commit, &models_dir)?,
                read_head_models(repo.root(), &models_dir)?,
                models_dir,
            )
        }
        _ => (Models::default(), Models::default(), String::new()),
    };
    let mut findings = notices;
    findings.extend(rules::check(
        &operations,
        versions.mysql,
        |table, column| match &git_base {
            None => IgnoredStatus::NotChecked,
            Some(_) => ignored_status(table, column, &base_models, &head_models, &models_dir),
        },
    ));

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
                Some((_, _, relative)) => relative.clone(),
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

/// Looks for a schema file in the current directory, then at the git repository root.
fn find_default_path() -> Result<PathBuf> {
    let mut directories = vec![PathBuf::from(".")];
    if let Ok(repo) = Repo::discover(Path::new(".")) {
        directories.push(repo.root().to_path_buf());
    }
    for directory in &directories {
        for candidate in DEFAULT_PATHS {
            let path = directory.join(candidate);
            if path.is_file() {
                return Ok(path
                    .strip_prefix(".")
                    .map(Path::to_path_buf)
                    .unwrap_or(path));
            }
        }
    }
    bail!(
        "no schema file found (looked for {}); pass a path",
        DEFAULT_PATHS.join(", ")
    )
}

fn dir_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn parent_dir(relative: &str) -> String {
    relative
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default()
}

/// The Rails app's `app/models`, relative to the repository root. The app root is the directory that
/// contains the `db/` the schema file is in (also deeper, like `db/schemata/Schemafile`), or the schema
/// file's directory if it isn't in a `db/` (so a Rails app in a subdirectory of a monorepo works).
fn models_dir_for(schema: &str) -> String {
    let dir = parent_dir(schema);
    let parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    let root = match parts.iter().rposition(|part| *part == "db") {
        Some(db) => parts[..db].join("/"),
        None => dir.clone(),
    };
    join_path(&root, "app/models")
}

/// Reads a file that the schema `require`s, relative to the schema file's directory.
fn fs_loader(dir: &Path) -> impl Fn(&str) -> Result<Option<String>> + '_ {
    move |required: &str| {
        let path = if required.starts_with('/') {
            PathBuf::from(required)
        } else {
            dir.join(required)
        };
        if path.is_file() {
            read(&path).map(Some)
        } else {
            Ok(None)
        }
    }
}

/// Reads the models under `models_dir` at the merge base. Symbolic links are followed within the
/// commit, as Rails loads the file a link points to: a model is reported at the link's path.
fn read_base_models(repo: &Repo, commit: &str, models_dir: &str) -> Result<Models> {
    let mut models = Models::default();
    // (path under models_dir, path of the file in the commit)
    let mut files = Vec::new();
    for entry in repo.list_entries(commit, models_dir, true)? {
        let label = entry.path.clone();
        collect_base_entry(repo, commit, entry, &label, &mut files, &mut models, 0)?;
    }
    // Sorted like the working tree, so that reopened classes are merged in the same order on both sides
    files.sort();
    let paths: Vec<String> = files.iter().map(|(_, path)| path.clone()).collect();
    for ((label, _), (_, source)) in files.iter().zip(repo.read_files(commit, &paths)?) {
        models.add_file(label, &source);
    }
    Ok(models)
}

const MAX_LINK_DEPTH: usize = 8;

/// Adds a model file found at `label`. A symbolic link is followed to its target in the same commit;
/// a link that can't be followed makes the file unreadable (if it is a `.rb` file Rails would load).
fn collect_base_entry(
    repo: &Repo,
    commit: &str,
    entry: TreeEntry,
    label: &str,
    files: &mut Vec<(String, String)>,
    models: &mut Models,
    depth: usize,
) -> Result<()> {
    if entry.is_file() {
        if label.ends_with(".rb") {
            files.push((label.to_string(), entry.path));
        }
        return Ok(());
    }
    // Directories are listed recursively, and submodules aren't read
    if !entry.is_symlink() {
        return Ok(());
    }
    let mut unreadable = |reason: &str| {
        if label.ends_with(".rb") {
            models.add_unreadable(label, reason);
        }
    };
    if depth >= MAX_LINK_DEPTH {
        unreadable("too many levels of symbolic links");
        return Ok(());
    }
    let target = String::from_utf8_lossy(&repo.read_blob(&entry.object)?).into_owned();
    let resolved = join_path(&parent_dir(&entry.path), &target);
    if target.starts_with('/') || resolved.split('/').next() == Some("..") {
        unreadable("a symbolic link outside the repository");
        return Ok(());
    }
    let Some(found) = repo
        .list_entries(commit, &resolved, false)?
        .into_iter()
        .find(|found| found.path == resolved)
    else {
        unreadable("a symbolic link to a missing file");
        return Ok(());
    };
    if found.is_dir() {
        for inner in repo.list_entries(commit, &resolved, true)? {
            let suffix = inner.path.strip_prefix(&resolved).unwrap_or(&inner.path);
            let inner_label = format!("{label}{suffix}");
            collect_base_entry(repo, commit, inner, &inner_label, files, models, depth + 1)?;
        }
        Ok(())
    } else {
        collect_base_entry(repo, commit, found, label, files, models, depth + 1)
    }
}

/// Reads the models under `models_dir` in the working tree, following symbolic links.
fn read_head_models(root: &Path, models_dir: &str) -> Result<Models> {
    let mut files = Vec::new();
    let mut directories = vec![root.join(models_dir)];
    let mut visited = BTreeSet::new();
    while let Some(directory) = directories.pop() {
        // A linked directory may point back to a directory above it
        let Ok(canonical) = directory.canonicalize() else {
            continue;
        };
        if !visited.insert(canonical) {
            continue;
        }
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
                files.push((relative.join("/"), path));
            }
        }
    }
    // Sorted like `git ls-tree`, so that reopened classes are merged in the same order on both sides
    files.sort();
    let mut models = Models::default();
    for (relative, path) in files {
        match std::fs::read(&path) {
            Ok(source) => models.add_file(&relative, &source),
            Err(_) if path.is_symlink() && !path.exists() => {
                models.add_unreadable(&relative, "a symbolic link to a missing file");
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        }
    }
    Ok(models)
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

fn parse_schema(
    source: &str,
    label: &str,
    load: &schema::Loader<'_>,
    activerecord: Version,
) -> Result<Schema> {
    schema::parse_with(source, load, activerecord).with_context(|| format!("cannot parse {label}"))
}
