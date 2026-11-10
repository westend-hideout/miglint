use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;

use miglint::report::{Paths, render};
use miglint::rules::Severity;
use miglint::{diff, rules, schema};

/// Rails のスキーマ変更を、DB に接続せずに検査する。
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// 変更前のスキーマのファイル(Schemafile や schema.rb)
    old: PathBuf,
    /// 変更後のスキーマのファイル
    new: PathBuf,
}

fn main() -> ExitCode {
    match run(&Cli::parse()) {
        Ok(has_error) => {
            if has_error {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("miglint: {error:#}");
            ExitCode::from(2)
        }
    }
}

/// 検査して結果を出す。エラーがあれば `true` を返す。
fn run(cli: &Cli) -> Result<bool> {
    let old = read_schema(&cli.old)?;
    let new = read_schema(&cli.new)?;
    let findings = rules::check(&diff::diff(&old, &new));

    let paths = Paths {
        old: &cli.old.to_string_lossy(),
        new: &cli.new.to_string_lossy(),
    };
    print!("{}", render(&findings, &paths));
    Ok(findings
        .iter()
        .any(|finding| finding.severity == Severity::Error))
}

fn read_schema(path: &PathBuf) -> Result<schema::Schema> {
    let source = std::fs::read_to_string(path)
        .with_context(|| format!("{} を読めません", path.display()))?;
    schema::parse(&source).with_context(|| format!("{} を解釈できません", path.display()))
}
