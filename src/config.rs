//! 設定ファイル(`.miglint.yml`)を読む。
//!
//! ```yaml
//! ignore:
//!   - rule: remove-column
//!     target: users.nickname
//!     reason: 管理画面でしか使っておらず、デプロイ中のエラーを許容する
//! ```

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::rules::{Finding, RULES};

/// 設定ファイルの名前。リポジトリの根に置く。
pub const FILE_NAME: &str = ".miglint.yml";

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// 止める結果の一覧。
    #[serde(default)]
    pub ignore: Vec<Ignore>,
}

/// 結果を 1 つ止める指定。
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Ignore {
    /// 規則の ID(`remove-column` など)。
    pub rule: String,
    /// 対象。カラムなら `テーブル.カラム`、テーブルなら `テーブル`、インデックスなら `テーブル.インデックスの鍵`。
    pub target: String,
    /// なぜ止めるのか。レビューで見えるように必須にしている。
    pub reason: String,
}

impl Config {
    /// 設定ファイルを読む。ファイルがなければ既定の設定(何も止めない)。
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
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
        }
        Ok(config)
    }

    /// この結果を止めるか。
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
    }
}
