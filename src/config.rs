//! Reads the config file (`.miglint.yml`).
//!
//! ```yaml
//! ignore:
//!   - rule: remove-column
//!     target: users.nickname
//!     reason: Only used in the admin panel; errors during deploy are acceptable
//! ```

use std::path::Path;

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer};

use crate::rules::{Finding, RULES};

/// The config file name. Placed at the repository root.
pub const FILE_NAME: &str = ".miglint.yml";

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The results to ignore.
    #[serde(default)]
    pub ignore: Vec<Ignore>,
}

/// One entry that ignores a result.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Ignore {
    /// The rule ID (such as `remove-column`).
    #[serde(deserialize_with = "string_only")]
    pub rule: String,
    /// The target: `table.column` for columns, `table` for tables, `table.index_key` for indexes.
    #[serde(deserialize_with = "string_only")]
    pub target: String,
    /// Why it is ignored. Required so that reviewers can see it.
    #[serde(deserialize_with = "string_only")]
    pub reason: String,
}

/// Accepts only a YAML string, so that `reason: null`, `reason: ~` or `reason: 123` isn't taken as text.
fn string_only<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    match yaml_serde::Value::deserialize(deserializer)? {
        yaml_serde::Value::String(value) => Ok(value),
        other => Err(serde::de::Error::custom(format!(
            "expected a string, found {}",
            yaml_serde::to_string(&other).unwrap_or_default().trim()
        ))),
    }
}

impl Config {
    /// Reads the config file. Without a file, returns the default (ignores nothing),
    /// unless the file was given explicitly (`required`), in which case a missing file is an error.
    pub fn load(path: &Path, required: bool) -> Result<Self> {
        if !path.exists() {
            if required {
                bail!("config file not found: {}", path.display());
            }
            return Ok(Self::default());
        }
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&source).with_context(|| format!("invalid config in {}", path.display()))
    }

    pub fn parse(source: &str) -> Result<Self> {
        if source.trim().is_empty() {
            return Ok(Self::default());
        }
        let config: Self = yaml_serde::from_str(source).context("cannot parse config")?;
        let mut seen = BTreeSet::new();
        for (index, entry) in config.ignore.iter().enumerate() {
            let position = format!("ignore entry #{}", index + 1);
            if entry.rule == "unknown-change" {
                bail!(
                    "{position}: unknown-change cannot be ignored; check unparseable statements by eye"
                );
            }
            if !RULES.contains(&entry.rule.as_str()) {
                bail!(
                    "{position}: no such rule: {} (rules: {})",
                    entry.rule,
                    RULES.join(", ")
                );
            }
            if entry.target.trim().is_empty() {
                bail!("{position}: target is empty");
            }
            if entry.reason.trim().is_empty() {
                bail!("{position}: reason is empty; write why this is ignored");
            }
            if !seen.insert((entry.rule.as_str(), entry.target.as_str())) {
                bail!(
                    "{position}: {} {} is already ignored by another entry",
                    entry.rule,
                    entry.target
                );
            }
        }
        Ok(config)
    }

    /// Whether this finding is ignored.
    pub fn ignores(&self, finding: &Finding) -> bool {
        let Some(target) = finding.target.as_deref() else {
            return false;
        };
        self.ignore
            .iter()
            .any(|entry| entry.rule == finding.rule && entry.target == target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::Side;
    use crate::rules::Severity;

    fn finding(rule: &'static str, target: Option<&str>) -> Finding {
        Finding {
            rule,
            severity: Severity::Error,
            target: target.map(String::from),
            title: String::new(),
            help: String::new(),
            side: Side::New,
            line: 1,
            new_line: None,
        }
    }

    #[test]
    fn ignores_matching_rule_and_target_only() {
        let config = Config::parse(
            "ignore:\n  - rule: remove-column\n    target: users.nickname\n    reason: small table\n",
        )
        .unwrap();

        assert!(config.ignores(&finding("remove-column", Some("users.nickname"))));
        assert!(!config.ignores(&finding("remove-column", Some("users.name"))));
        assert!(!config.ignores(&finding("rename-column", Some("users.nickname"))));
        assert!(!config.ignores(&finding("unknown-change", None)));
    }

    #[test]
    fn empty_file_means_default() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        assert_eq!(Config::parse("ignore: []\n").unwrap(), Config::default());
    }

    #[test]
    fn rejects_mistakes() {
        let error = |source: &str| format!("{:#}", Config::parse(source).unwrap_err());

        assert!(
            error("ignore:\n  - rule: remove-colum\n    target: a.b\n    reason: x\n")
                .contains("no such rule: remove-colum")
        );
        assert!(
            error("ignore:\n  - rule: remove-column\n    target: a.b\n    reason: \"  \"\n")
                .contains("reason is empty")
        );
        assert!(error("ignore:\n  - rule: remove-column\n    target: a.b\n").contains("reason"));
        assert!(
            error("ignore:\n  - rule: unknown-change\n    target: a\n    reason: x\n")
                .contains("unknown-change cannot be ignored")
        );
        assert!(error("ignores: []\n").contains("ignores"));
        for reason in ["null", "~", "123"] {
            assert!(
                error(&format!(
                    "ignore:\n  - rule: remove-column\n    target: a.b\n    reason: {reason}\n"
                ))
                .contains("expected a string"),
                "{reason}"
            );
        }
        let entry = "  - rule: remove-column\n    target: a.b\n    reason: x\n";
        assert!(error(&format!("ignore:\n{entry}{entry}")).contains("already ignored"));
        assert!(
            format!(
                "{:#}",
                Config::load(Path::new("no/such/.miglint.yml"), true).unwrap_err()
            )
            .contains("not found")
        );
        assert_eq!(
            Config::load(Path::new("no/such/.miglint.yml"), false).unwrap(),
            Config::default()
        );
    }
}
