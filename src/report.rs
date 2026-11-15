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
            let _ = writeln!(out, "   = target to ignore: {target}");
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
            let _ = write!(message, "\nTarget to ignore: {target}");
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
        "{}, {}, {} undecidable",
        plural(count(Severity::Error), "error"),
        plural(count(Severity::Warning), "warning"),
        count(Severity::Unknown)
    );
    if suppressed > 0 {
        let _ = write!(out, " ({suppressed} ignored by config)");
    }
    out.push('\n');
    out
}

/// `1 error`、`2 errors` のように、数と名詞をつなぐ。
fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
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
                title: "warn".into(),
                help: "line 1\nline 2".into(),
                side: Side::New,
                line: 5,
                new_line: Some(5),
            },
            Finding {
                rule: "remove-column",
                severity: Severity::Error,
                target: Some("users.nickname".into()),
                title: "fail".into(),
                help: "help".into(),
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
            "error[remove-column]: fail\n  --> a/Schemafile:3\n   = help\n   = target to ignore: users.nickname\n\n\
             warning[add-index]: warn\n  --> b/Schemafile:5\n   = line 1\n   = line 2\n\n\
             1 error, 1 warning, 0 undecidable (2 ignored by config)\n"
        );
    }

    #[test]
    fn renders_github_annotations_on_the_new_file() {
        let out = render_github(&findings(), 0, "db/Schemafile");
        assert_eq!(
            out,
            "::error file=db/Schemafile,line=1,title=miglint remove-column%3A fail::help%0ATarget to ignore: users.nickname\n\
             ::warning file=db/Schemafile,line=5,title=miglint add-index%3A warn::line 1%0Aline 2\n\
             1 error, 1 warning, 0 undecidable\n"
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
    fn pluralizes_the_summary() {
        assert_eq!(summary(&[], 0), "0 errors, 0 warnings, 0 undecidable\n");
    }

    #[test]
    fn escapes_workflow_command_values() {
        assert_eq!(escape_data("100%\r\nok"), "100%25%0D%0Aok");
        assert_eq!(escape_property("a:b,c%"), "a%3Ab%2Cc%25");
    }
}
