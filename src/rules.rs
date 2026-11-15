//! 操作ごとに危険かを判定する。
//!
//! 区分(README.ja.md の「判定の考え方」):
//! - A. データの量に関係なく危険 → エラー
//! - B. DB の版で決まる → まだ扱わない(版の設定を入れるときに足す)
//! - C. データの量で決まる → 警告と、確かめ方を示す
//!
//! 規則の ID は、使う人が警告を止めるときに書くので、一度決めたら変えない。

use crate::diff::{Operation, Side};
use crate::models::IgnoredStatus;
use crate::schema::Column;

/// すべての規則の ID。設定ファイルの書き間違いを見つけるのに使う。
pub const RULES: [&str; 9] = [
    "remove-column",
    "rename-column",
    "rename-table",
    "narrow-column",
    "drop-table",
    "change-column-type",
    "add-not-null",
    "add-index",
    "unknown-change",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// 止めるべきもの。終了コードを 1 にする。
    Error,
    /// 状況によっては危険なもの。
    Warning,
    /// 読めなかったので判定できないもの。
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: &'static str,
    pub severity: Severity,
    /// 設定ファイルで止めるときの対象(`users.nickname` など)。`None` なら止められない。
    pub target: Option<String>,
    pub title: String,
    pub help: String,
    pub side: Side,
    pub line: usize,
    /// 変更後のファイルで指す行。PR の差分に注釈を付けるときに使う。`None` ならファイル全体。
    pub new_line: Option<usize>,
}

/// 操作の並びを判定する。
///
/// `ignored_status` は、`(テーブル, カラム)` を受け取り、ignored_columns がデプロイ済みかを返す。
pub fn check(
    operations: &[Operation],
    ignored_status: impl Fn(&str, &str) -> IgnoredStatus,
) -> Vec<Finding> {
    operations
        .iter()
        .filter_map(|operation| check_one(operation, &ignored_status))
        .collect()
}

fn check_one(
    operation: &Operation,
    ignored_status: &impl Fn(&str, &str) -> IgnoredStatus,
) -> Option<Finding> {
    let (side, line) = operation.location();
    let target = operation.target();
    let new_line = operation.new_line();
    let finding = |rule, severity, title: String, help: String| Finding {
        rule,
        severity,
        target: target.clone(),
        title,
        help,
        side,
        line,
        new_line,
    };

    match operation {
        Operation::RemoveColumn { table, column, .. } => {
            let name = &column.name;
            let reason = "動いているアプリは起動時のカラムの一覧を覚えているため、カラムだけが先に消えると INSERT などが失敗します。";
            let help = match ignored_status(table, name) {
                IgnoredStatus::Deployed => return None,
                IgnoredStatus::AddedInThisChange { model } => format!(
                    "{model} の ignored_columns に \"{name}\" を足していますが、まだデプロイされていません。\n\
                     {reason}\nignored_columns の変更だけを先にデプロイし、カラムの削除は別の変更に分けてください。"
                ),
                IgnoredStatus::Missing { model } => format!(
                    "{model} の ignored_columns に \"{name}\" がありません。\n\
                     {reason}\n先に ignored_columns に \"{name}\" を足してデプロイし、その後でカラムを削除してください。"
                ),
                IgnoredStatus::Unreadable { model } => format!(
                    "{model} の ignored_columns を読めなかったので、\"{name}\" がデプロイ済みかを確かめられません。\n\
                     {reason}\nignored_columns に \"{name}\" があり、デプロイ済みであることを確かめてください。"
                ),
                IgnoredStatus::NoModel => format!(
                    "テーブル {table} を使うモデルが見つからなかったので、ignored_columns を確かめられません。\n\
                     {reason}\n先にモデルの ignored_columns に \"{name}\" を足してデプロイし、その後でカラムを削除してください。\n\
                     モデルのクラス名からテーブル名を推測できない場合は、モデルに self.table_name を書くと見つけられます。"
                ),
                IgnoredStatus::NotChecked => format!(
                    "{reason}\n先にモデルの ignored_columns に \"{name}\" を足してデプロイし、その後でカラムを削除してください。"
                ),
            };
            Some(finding("remove-column", Severity::Error, format!("{table}.{name} を削除しています"), help))
        }
        Operation::RenameColumn { table, from, column } => Some(finding(
            "rename-column",
            Severity::Error,
            format!("{table}.{from} を {} に名前を変えています", column.name),
            "動いているアプリは古い名前を使い続けるため、切り替えの間にエラーになります。\n\
             新しいカラムを足してデータを移し、アプリを切り替えてから古いカラムを消す、という段階を踏んでください。"
                .to_string(),
        )),
        Operation::RenameTable { from, to, .. } => Some(finding(
            "rename-table",
            Severity::Error,
            format!("テーブル {from} を {to} に名前を変えています"),
            "動いているアプリは古いテーブル名を使い続けるため、切り替えの間にエラーになります。\n\
             新しいテーブルを作ってデータを移す、ビューを挟むなど、段階を踏んでください。"
                .to_string(),
        )),
        Operation::DropTable { table, .. } => Some(finding(
            "drop-table",
            Severity::Warning,
            format!("テーブル {table} を削除しています"),
            "アプリのコードがこのテーブル(モデル)を参照していないことを、デプロイ済みの状態で確かめてください。".to_string(),
        )),
        Operation::ChangeColumn { table, before, after } => check_change_column(table, before, after, finding),
        Operation::AddIndex { table, index } => Some(finding(
            "add-index",
            Severity::Warning,
            format!("{table} にインデックス({})を足しています", index.columns.join(", ")),
            format!(
                "テーブルが大きいと作成に時間がかかり、レプリカの遅延の原因にもなります。行数の目安を確かめてください:\n\
                 SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}';"
            ),
        )),
        Operation::UnknownChange { unknown, side } => Some(finding(
            "unknown-change",
            Severity::Unknown,
            match side {
                Side::New => "miglint が読めない文が増えています".to_string(),
                Side::Old => "miglint が読めない文が消えています".to_string(),
            },
            format!("中身を判定できないので、人の目で確かめてください: {}", unknown.text),
        )),
        Operation::CreateTable { .. }
        | Operation::AddColumn { .. }
        | Operation::RemoveIndex { .. } => None,
    }
}

fn check_change_column(
    table: &str,
    before: &Column,
    after: &Column,
    finding: impl Fn(&'static str, Severity, String, String) -> Finding,
) -> Option<Finding> {
    let column = format!("{table}.{}", after.name);

    if before.type_name != after.type_name {
        return Some(finding(
            "change-column-type",
            Severity::Warning,
            format!("{column} の型を {} から {} に変えています", before.type_name, after.type_name),
            "MySQL では型の変更はテーブルのコピーになり、その間は書き込みが止まります。\n\
             テーブルの大きさと、データが切り詰められたり変換に失敗したりしないかを確かめてください。"
                .to_string(),
        ));
    }

    if let (Some(old_limit), Some(new_limit)) = (limit(before), limit(after))
        && new_limit < old_limit
    {
        return Some(finding(
            "narrow-column",
            Severity::Error,
            format!("{column} の limit を {old_limit} から {new_limit} に縮めています"),
            "既存のデータが入りきらないと、変更が失敗するか、データが切り詰められます。\n\
             縮める前に、入りきらない行がないことを確かめてください。"
                .to_string(),
        ));
    }

    if before.nullable() && !after.nullable() {
        return Some(finding(
            "add-not-null",
            Severity::Warning,
            format!("{column} に NOT NULL を付けています"),
            format!(
                "既存の行に NULL があると変更が失敗します。テーブルの作り直しも起きるので、大きいテーブルでは時間がかかります。\n\
                 先に NULL の行がないことを確かめてください: SELECT COUNT(*) FROM {table} WHERE {} IS NULL;",
                after.name
            ),
        ));
    }

    None
}

fn limit(column: &Column) -> Option<u64> {
    column.option("limit")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::diff;
    use crate::schema::parse;

    fn check_sources(old: &str, new: &str) -> Vec<(&'static str, Severity)> {
        check(&diff(&parse(old).unwrap(), &parse(new).unwrap()), |_, _| {
            IgnoredStatus::NotChecked
        })
        .into_iter()
        .map(|finding| (finding.rule, finding.severity))
        .collect()
    }

    fn users(body: &str) -> String {
        format!("create_table \"users\" do |t|\n{body}\nend\n")
    }

    #[test]
    fn removing_a_column_is_an_error() {
        let found = check_sources(
            &users(
                r#"t.string "name"
t.string "nickname""#,
            ),
            &users(r#"t.string "name""#),
        );
        assert_eq!(found, [("remove-column", Severity::Error)]);
    }

    #[test]
    fn renaming_is_an_error() {
        let found = check_sources(
            &users(r#"t.string "nickname""#),
            r#"create_table "members", renamed_from: "users" do |t|
  t.string "display_name", renamed_from: "nickname"
end"#,
        );
        assert_eq!(
            found,
            [
                ("rename-table", Severity::Error),
                ("rename-column", Severity::Error)
            ]
        );
    }

    #[test]
    fn changing_a_column() {
        assert_eq!(
            check_sources(&users(r#"t.string "age""#), &users(r#"t.integer "age""#)),
            [("change-column-type", Severity::Warning)]
        );
        assert_eq!(
            check_sources(
                &users(r#"t.string "name", limit: 191"#),
                &users(r#"t.string "name", limit: 50"#)
            ),
            [("narrow-column", Severity::Error)]
        );
        assert_eq!(
            check_sources(
                &users(r#"t.string "name", limit: 50"#),
                &users(r#"t.string "name", limit: 191"#)
            ),
            []
        );
        assert_eq!(
            check_sources(
                &users(r#"t.string "name""#),
                &users(r#"t.string "name", null: false"#)
            ),
            [("add-not-null", Severity::Warning)]
        );
    }

    #[test]
    fn adding_an_index_is_a_warning_but_not_on_a_new_table() {
        let before = users(r#"t.string "email""#);
        let after = users(
            r#"t.string "email"
t.index ["email"]"#,
        );
        assert_eq!(
            check_sources(&before, &after),
            [("add-index", Severity::Warning)]
        );
        assert_eq!(check_sources("", &after), []);
    }

    #[test]
    fn adding_a_nullable_column_is_fine() {
        assert_eq!(
            check_sources(
                &users(r#"t.string "name""#),
                &users(
                    r#"t.string "name"
t.string "bio""#
                )
            ),
            []
        );
    }

    #[test]
    fn unreadable_changes_are_reported_as_unknown() {
        assert_eq!(
            check_sources("", "require \"other\""),
            [("unknown-change", Severity::Unknown)]
        );
    }
}
