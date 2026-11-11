//! 判定の結果を、端末向けの文字列にする。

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
    let mut sorted: Vec<_> = findings.iter().collect();
    sorted.sort_by_key(|finding| finding.severity);

    for finding in sorted {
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

    let count = |severity| {
        findings
            .iter()
            .filter(|finding| finding.severity == severity)
            .count()
    };
    let _ = write!(
        out,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_errors_first_with_location() {
        let findings = [
            Finding {
                rule: "add-index",
                severity: Severity::Warning,
                target: None,
                title: "警告".into(),
                help: "1 行目\n2 行目".into(),
                side: Side::New,
                line: 5,
            },
            Finding {
                rule: "remove-column",
                severity: Severity::Error,
                target: Some("users.nickname".into()),
                title: "エラー".into(),
                help: "説明".into(),
                side: Side::Old,
                line: 3,
            },
        ];
        let out = render(
            &findings,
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
}
