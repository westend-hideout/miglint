//! 判定の結果を文字列にする。端末向け(`text`)と、GitHub Actions の注釈(`github`)がある。

use std::fmt::Write as _;

use crate::diff::Side;
use crate::rules::{Finding, Severity};

/// 結果を出すときに、前後のファイルをどう呼ぶか。
pub struct Paths<'a> {
    pub old: &'a str,
    pub new: &'a str,
}

/// 結果を rustc に似た形の文字列にする。`suppressed` は設定ファイルで止めた件数。
pub fn render(findings: &[Finding], suppressed: usize, paths: &Paths<'_>) -> String {
    let mut out = String::new();
    for finding in sorted(findings) {
        let label = match finding.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Unknown => "unknown",
        };
        let path = match finding.side {
            Side::Old => paths.old,
            Side::New => paths.new,
        };
        let _ = writeln!(out, "{label}[{}]: {}", finding.rule, finding.title);
        let _ = writeln!(out, "  --> {path}:{}", finding.line);
        for line in finding.help.lines() {
            let _ = writeln!(out, "   = {line}");
        }
        if let Some(target) = &finding.target {
            let _ = writeln!(out, "   = 止めるときの target: {target}");
        }
        out.push('\n');
    }
    out.push_str(&summary(findings, suppressed));
    out
}

/// GitHub Actions のワークフローコマンドで、PR の差分に注釈を付ける形にする。
///
/// `new_path` はリポジトリの根からの変更後のファイルのパス。注釈は変更後のファイルにしか付けられないので、
/// 変更前の行を指す結果は `Finding::new_line` に付け替える。最後に、端末向けと同じまとめの行を出す。
pub fn render_github(findings: &[Finding], suppressed: usize, new_path: &str) -> String {
    let mut out = String::new();
    for finding in sorted(findings) {
        let command = match finding.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Unknown => "notice",
        };
        let mut properties = format!("file={}", escape_property(new_path));
        if let Some(line) = finding.new_line {
            let _ = write!(properties, ",line={line}");
        }
        let title = format!("miglint {}: {}", finding.rule, finding.title);
        let _ = write!(properties, ",title={}", escape_property(&title));

        let mut message = finding.help.clone();
        if let Some(target) = &finding.target {
            let _ = write!(message, "\n止めるときの target: {target}");
        }
        let _ = writeln!(out, "::{command} {properties}::{}", escape_data(&message));
    }
    out.push_str(&summary(findings, suppressed));
    out
}

/// エラーを先に並べる。
fn sorted(findings: &[Finding]) -> Vec<&Finding> {
    let mut sorted: Vec<_> = findings.iter().collect();
    sorted.sort_by_key(|finding| finding.severity);
    sorted
}

fn summary(findings: &[Finding], suppressed: usize) -> String {
    let count = |severity| {
        findings
            .iter()
            .filter(|finding| finding.severity == severity)
            .count()
    };
    let mut out = format!(
        "エラー {} 件、警告 {} 件、判定できない {} 件",
        count(Severity::Error),
        count(Severity::Warning),
        count(Severity::Unknown)
    );
    if suppressed > 0 {
        let _ = write!(out, "(設定で止めた {suppressed} 件)");
    }
    out.push('\n');
    out
}

/// ワークフローコマンドの本文のエスケープ。
fn escape_data(text: &str) -> String {
    text.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// ワークフローコマンドの `file=` や `title=` のエスケープ。本文のエスケープに `:` と `,` が加わる。
fn escape_property(text: &str) -> String {
    escape_data(text).replace(':', "%3A").replace(',', "%2C")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findings() -> [Finding; 2] {
        [
            Finding {
                rule: "add-index",
                severity: Severity::Warning,
                target: None,
                title: "警告".into(),
                help: "1 行目\n2 行目".into(),
                side: Side::New,
                line: 5,
                new_line: Some(5),
            },
            Finding {
                rule: "remove-column",
                severity: Severity::Error,
                target: Some("users.nickname".into()),
                title: "エラー".into(),
                help: "説明".into(),
                side: Side::Old,
                line: 3,
                new_line: Some(1),
            },
        ]
    }

    #[test]
    fn renders_errors_first_with_location() {
        let out = render(
            &findings(),
            2,
            &Paths {
                old: "a/Schemafile",
                new: "b/Schemafile",
            },
        );
        assert_eq!(
            out,
            "error[remove-column]: エラー\n  --> a/Schemafile:3\n   = 説明\n   = 止めるときの target: users.nickname\n\n\
             warning[add-index]: 警告\n  --> b/Schemafile:5\n   = 1 行目\n   = 2 行目\n\n\
             エラー 1 件、警告 1 件、判定できない 0 件(設定で止めた 2 件)\n"
        );
    }

    #[test]
    fn renders_github_annotations_on_the_new_file() {
        let out = render_github(&findings(), 0, "db/Schemafile");
        assert_eq!(
            out,
            "::error file=db/Schemafile,line=1,title=miglint remove-column%3A エラー::説明%0A止めるときの target: users.nickname\n\
             ::warning file=db/Schemafile,line=5,title=miglint add-index%3A 警告::1 行目%0A2 行目\n\
             エラー 1 件、警告 1 件、判定できない 0 件\n"
        );
    }

    #[test]
    fn annotates_the_whole_file_when_there_is_no_line() {
        let mut finding = findings()[1].clone();
        finding.new_line = None;
        let out = render_github(&[finding], 0, "db/Schemafile");
        assert!(
            out.starts_with("::error file=db/Schemafile,title="),
            "{out}"
        );
    }

    #[test]
    fn escapes_workflow_command_values() {
        assert_eq!(escape_data("100%\r\nok"), "100%25%0D%0Aok");
        assert_eq!(escape_property("a:b,c%"), "a%3Ab%2Cc%25");
    }
}
