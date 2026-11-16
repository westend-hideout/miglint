//! Formats findings, either for the terminal (`text`) or as GitHub Actions annotations (`github`).

use std::fmt::Write as _;

use crate::diff::Side;
use crate::rules::{Finding, Severity};

/// How to name the old and new files in the output.
pub struct Paths<'a> {
    pub old: &'a str,
    pub new: &'a str,
}

/// Formats findings in a rustc-like style. `suppressed` is the number ignored by the config file.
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

/// Formats findings as GitHub Actions workflow commands that annotate the PR diff.
///
/// `new_path` is the new file's path from the repository root. Annotations can only be placed on the new file,
/// so findings pointing to old lines are moved to `Finding::new_line`. Ends with the same summary line as the terminal format.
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

/// Sorts errors first.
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

/// Joins a count and a noun, like `1 error` or `2 errors`.
fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Escapes the message of a workflow command.
fn escape_data(text: &str) -> String {
    text.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Escapes `file=` and `title=` in a workflow command. Same as the message escaping, plus `:` and `,`.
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
