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

/// 省略したときに探すスキーマのファイル。前から順に探す。
const DEFAULT_PATHS: [&str; 3] = ["Schemafile", "db/Schemafile", "db/schema.rb"];

/// Rails のスキーマ変更を、DB に接続せずに検査する。
///
/// 変更後のスキーマ(作業中のファイル)を、git の分岐点の時点のものと比べる。
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// 検査するスキーマのファイル。省略すると Schemafile、db/Schemafile、db/schema.rb の順に探す
    path: Option<PathBuf>,

    /// 比べる相手の git の ref(ブランチ、タグ、commit)。この ref と HEAD の分岐点の時点と比べる。
    /// 省略すると origin の既定のブランチを使う
    #[arg(long, conflicts_with = "old")]
    base: Option<String>,

    /// 比べる相手を、git ではなくファイルで渡す
    #[arg(long)]
    old: Option<PathBuf>,

    /// 設定ファイル。省略すると、git のリポジトリの根(--old のときは今いるディレクトリ)の .miglint.yml を使う。
    /// なければ何も止めない
    #[arg(long)]
    config: Option<PathBuf>,

    /// 結果の出し方。github は GitHub Actions で PR の差分に注釈を付ける
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    /// 端末向け
    Text,
    /// GitHub Actions のワークフローコマンド(注釈)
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

/// 検査して結果を出す。エラーがあれば `true` を返す。
fn run(cli: &Cli) -> Result<bool> {
    let path = match &cli.path {
        Some(path) => path.clone(),
        None => find_default_path()?,
    };
    let new = parse_schema(&read(&path)?, &path.display().to_string())?;
    let new_label = path.display().to_string();

    // git で比べるときだけ、モデルの ignored_columns をデプロイ済みの時点と比べられる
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
            // 分岐点にファイルがなければ、空のスキーマから作ったものとして扱う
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
            // 読めないときは、分岐点にモデルがなかったものとして扱う(=デプロイ済みとは言わない)
            repo.show_relative(commit, relative)
                .ok()
                .flatten()
                .map(|source| parse_models(relative, &source))
                .unwrap_or_default()
        }),
    });

    // 設定ファイルは、git で比べるならリポジトリの根、そうでなければ今いるディレクトリから探す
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
            // 注釈のパスはリポジトリの根から。git を使わないときは渡されたパスのまま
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
            "スキーマのファイルが見つかりません({})。パスを指定してください",
            DEFAULT_PATHS.join("、")
        ),
    }
}

/// 作業中の `app/models` の下のモデルを、すべて読む。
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
    std::fs::read_to_string(path).with_context(|| format!("{} を読めません", path.display()))
}

fn parse_schema(source: &str, label: &str) -> Result<Schema> {
    schema::parse(source).with_context(|| format!("{label} を解釈できません"))
}
