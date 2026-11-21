//! Reads the config file (`.miglint.yml`).
//!
//! ```yaml
//! mysql_version: "8.0.30"
//! activerecord_version: "7.1"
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
use crate::version::{MIN_ACTIVERECORD, MIN_MYSQL, Version, Versions};

/// The config file name. Placed at the repository root.
pub const FILE_NAME: &str = ".miglint.yml";

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The MySQL version of the database, such as `"8.0.30"`. Without it, the newest behavior is assumed.
    #[serde(default, deserialize_with = "optional_string")]
    pub mysql_version: Option<String>,
    /// The ActiveRecord (Rails) version, such as `"7.1"`. schema.rb's `ActiveRecord::Schema[x.y]` takes precedence.
    #[serde(default, deserialize_with = "optional_string")]
    pub activerecord_version: Option<String>,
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

/// Like `string_only`, for an optional key. A version must be quoted: YAML reads `8.10` as the number 8.1.
fn optional_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    string_only(deserializer).map(Some)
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
        config.versions()?;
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

    /// The versions set in the config. Ones not set are the newest.
    pub fn versions(&self) -> Result<Versions> {
        let read = |key: &str,
                    value: &Option<String>,
                    min: Version,
                    name: &str|
         -> Result<Version> {
            let Some(text) = value else {
                return Ok(Version::NEWEST);
            };
            let version = Version::parse(text).with_context(|| key.to_string())?;
            if version < min {
                bail!(
                    "{key}: {name} {version} is not supported (miglint supports {name} {min} and later)"
                );
            }
            Ok(version)
        };
        Ok(Versions {
            mysql: read("mysql_version", &self.mysql_version, MIN_MYSQL, "MySQL")?,
            activerecord: read(
                "activerecord_version",
                &self.activerecord_version,
                MIN_ACTIVERECORD,
                "ActiveRecord",
            )?,
        })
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
    fn reads_versions() {
        let config =
            Config::parse("mysql_version: \"8.0.28\"\nactiverecord_version: \"7.1\"\n").unwrap();
        let versions = config.versions().unwrap();
        assert_eq!(versions.mysql, Version::new(8, 0, 28));
        assert!(versions.activerecord.at_least(7, 1, 0));
        assert_eq!(Config::default().versions().unwrap(), Versions::default());

        let error = |source: &str| format!("{:#}", Config::parse(source).unwrap_err());
        // Unquoted, YAML reads 8.10 as 8.1
        assert!(error("mysql_version: 8.4\n").contains("expected a string"));
        assert!(error("mysql_version: \"5.7.44\"\n").contains("MySQL 5.7.44 is not supported"));
        assert!(
            error("activerecord_version: \"6.1\"\n").contains("ActiveRecord 6.1 is not supported")
        );
        assert!(error("mysql_version: \"8.x\"\n").contains("invalid version"));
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
