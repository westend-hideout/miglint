use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;

use miglint::git::Repo;
use miglint::report::{Paths, render};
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
            (parse_schema(&source, &label)?, label)
        }
    };

    let findings = rules::check(&diff::diff(&old, &new));
    print!(
        "{}",
        render(
            &findings,
            &Paths {
                old: &old_label,
                new: &new_label
            }
        )
    );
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

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("{} を読めません", path.display()))
}

fn parse_schema(source: &str, label: &str) -> Result<Schema> {
    schema::parse(source).with_context(|| format!("{label} を解釈できません"))
}
