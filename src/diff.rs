//! 前後 2 つのスキーマを比べて、共通の操作(`Operation`)の並びにする。
//!
//! 規則はこの操作だけを見る。入力の種類(Schemafile、マイグレーションなど)を増やしても、
//! 規則は書き直さずに済むようにするため。

use std::collections::BTreeSet;

use crate::schema::{CheckConstraint, Column, ForeignKey, Index, Schema, Table, Unknown};

/// 位置が前後どちらのファイルを指すか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// 変更前(PR の元)。消えたものはこちらの行を指す。
    Old,
    /// 変更後。足したもの・変えたものはこちらの行を指す。
    New,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    CreateTable {
        table: String,
        line: usize,
    },
    DropTable {
        table: String,
        line: usize,
    },
    RenameTable {
        from: String,
        to: String,
        line: usize,
    },
    AddColumn {
        table: String,
        column: Column,
    },
    RemoveColumn {
        table: String,
        /// 消したカラム(行は変更前のファイルのもの)。
        column: Column,
        /// 変更後のファイルでの、そのテーブルの `create_table` の行。消した行は変更後にないので、代わりに指す。
        table_line: usize,
    },
    RenameColumn {
        table: String,
        from: String,
        column: Column,
    },
    ChangeColumn {
        table: String,
        before: Column,
        after: Column,
    },
    AddIndex {
        table: String,
        index: Index,
    },
    RemoveIndex {
        table: String,
        /// 消したインデックス(行は変更前のファイルのもの)。
        index: Index,
        /// 変更後のファイルでの、そのテーブルの `create_table` の行。
        table_line: usize,
    },
    AddForeignKey {
        table: String,
        foreign_key: ForeignKey,
    },
    RemoveForeignKey {
        table: String,
        /// 消した外部キー(行は変更前のファイルのもの)。
        foreign_key: ForeignKey,
        /// 変更後のファイルでの、そのテーブルの `create_table` の行。
        table_line: usize,
    },
    AddCheckConstraint {
        table: String,
        check: CheckConstraint,
    },
    RemoveCheckConstraint {
        table: String,
        /// 消した CHECK 制約(行は変更前のファイルのもの)。
        check: CheckConstraint,
        /// 変更後のファイルでの、そのテーブルの `create_table` の行。
        table_line: usize,
    },
    /// 読めなかった文が増えた・減った。中身が分からないので、変わったことだけを伝える。
    UnknownChange {
        unknown: Unknown,
        side: Side,
    },
}

impl Operation {
    /// 設定ファイルで止めるときに指定する対象。カラムなら `テーブル.カラム`、テーブルなら `テーブル`、
    /// インデックスなら `テーブル.インデックスの鍵`(名前、なければカラムを `,` でつないだもの)。
    /// 外部キーと CHECK 制約も `テーブル.鍵`(`ForeignKey::key`、`CheckConstraint::key`)。
    /// 読めなかった文は対象を決められないので `None`(止められない)。
    pub fn target(&self) -> Option<String> {
        match self {
            Self::CreateTable { table, .. } | Self::DropTable { table, .. } => Some(table.clone()),
            Self::RenameTable { from, .. } => Some(from.clone()),
            Self::AddColumn { table, column } | Self::RemoveColumn { table, column, .. } => {
                Some(format!("{table}.{}", column.name))
            }
            Self::RenameColumn { table, from, .. } => Some(format!("{table}.{from}")),
            Self::ChangeColumn { table, after, .. } => Some(format!("{table}.{}", after.name)),
            Self::AddIndex { table, index } | Self::RemoveIndex { table, index, .. } => {
                Some(format!("{table}.{}", index.key()))
            }
            Self::AddForeignKey { table, foreign_key }
            | Self::RemoveForeignKey {
                table, foreign_key, ..
            } => Some(format!("{table}.{}", foreign_key.key())),
            Self::AddCheckConstraint { table, check }
            | Self::RemoveCheckConstraint { table, check, .. } => {
                Some(format!("{table}.{}", check.key()))
            }
            Self::UnknownChange { .. } => None,
        }
    }

    /// 結果を出すときに指す場所。
    pub fn location(&self) -> (Side, usize) {
        match self {
            Self::CreateTable { line, .. } | Self::RenameTable { line, .. } => (Side::New, *line),
            Self::DropTable { line, .. } => (Side::Old, *line),
            Self::AddColumn { column, .. } | Self::RenameColumn { column, .. } => {
                (Side::New, column.line)
            }
            Self::RemoveColumn { column, .. } => (Side::Old, column.line),
            Self::ChangeColumn { after, .. } => (Side::New, after.line),
            Self::AddIndex { index, .. } => (Side::New, index.line),
            Self::RemoveIndex { index, .. } => (Side::Old, index.line),
            Self::AddForeignKey { foreign_key, .. } => (Side::New, foreign_key.line),
            Self::RemoveForeignKey { foreign_key, .. } => (Side::Old, foreign_key.line),
            Self::AddCheckConstraint { check, .. } => (Side::New, check.line),
            Self::RemoveCheckConstraint { check, .. } => (Side::Old, check.line),
            Self::UnknownChange { unknown, side } => (*side, unknown.line),
        }
    }

    /// 変更後のファイルで指す行。PR の差分に注釈を付けるときに使う。
    ///
    /// 変更前の行を指す操作は、その行が変更後のファイルにないので付け替える。
    /// カラムやインデックスの削除はテーブルの行、テーブルの削除など付け替え先がないものは `None`(ファイル全体)。
    pub fn new_line(&self) -> Option<usize> {
        match self {
            Self::RemoveColumn { table_line, .. }
            | Self::RemoveIndex { table_line, .. }
            | Self::RemoveForeignKey { table_line, .. }
            | Self::RemoveCheckConstraint { table_line, .. } => Some(*table_line),
            _ => match self.location() {
                (Side::New, line) => Some(line),
                (Side::Old, _) => None,
            },
        }
    }
}

/// `old` から `new` への変更を、操作の並びにする。
pub fn diff(old: &Schema, new: &Schema) -> Vec<Operation> {
    let mut operations = Vec::new();
    let mut matched_old = BTreeSet::new();

    for (name, new_table) in &new.tables {
        let old_table = match old.tables.get(name) {
            Some(table) => Some(table),
            None => new_table
                .renamed_from
                .as_ref()
                .and_then(|from| old.tables.get(from))
                .inspect(|old_table| {
                    operations.push(Operation::RenameTable {
                        from: old_table.name.clone(),
                        to: name.clone(),
                        line: new_table.line,
                    });
                }),
        };
        match old_table {
            Some(old_table) => {
                matched_old.insert(old_table.name.as_str());
                diff_table(old_table, new_table, &mut operations);
            }
            None => operations.push(Operation::CreateTable {
                table: name.clone(),
                line: new_table.line,
            }),
        }
    }

    for (name, old_table) in &old.tables {
        if !matched_old.contains(name.as_str()) {
            operations.push(Operation::DropTable {
                table: name.clone(),
                line: old_table.line,
            });
        }
    }

    diff_unknowns(old, new, &mut operations);
    operations
}

fn diff_table(old: &Table, new: &Table, operations: &mut Vec<Operation>) {
    let table = &new.name;
    let mut matched_old = BTreeSet::new();

    for new_column in &new.columns {
        let old_column = match old.column(&new_column.name) {
            Some(column) => Some(column),
            None => new_column
                .renamed_from
                .as_ref()
                .and_then(|from| old.column(from))
                .inspect(|old_column| {
                    operations.push(Operation::RenameColumn {
                        table: table.clone(),
                        from: old_column.name.clone(),
                        column: new_column.clone(),
                    });
                }),
        };
        match old_column {
            Some(old_column) => {
                matched_old.insert(old_column.name.as_str());
                if old_column.type_name != new_column.type_name
                    || old_column.options != new_column.options
                {
                    operations.push(Operation::ChangeColumn {
                        table: table.clone(),
                        before: old_column.clone(),
                        after: new_column.clone(),
                    });
                }
            }
            None => operations.push(Operation::AddColumn {
                table: table.clone(),
                column: new_column.clone(),
            }),
        }
    }

    for old_column in &old.columns {
        if !matched_old.contains(old_column.name.as_str()) {
            operations.push(Operation::RemoveColumn {
                table: table.clone(),
                column: old_column.clone(),
                table_line: new.line,
            });
        }
    }

    let (added, removed) = diff_keyed(&old.indexes, &new.indexes, Index::key, |a, b| {
        a.columns == b.columns && a.unique == b.unique
    });
    operations.extend(added.into_iter().map(|index| Operation::AddIndex {
        table: table.clone(),
        index,
    }));
    operations.extend(removed.into_iter().map(|index| Operation::RemoveIndex {
        table: table.clone(),
        index,
        table_line: new.line,
    }));

    let (added, removed) = diff_keyed(
        &old.foreign_keys,
        &new.foreign_keys,
        ForeignKey::key,
        |a, b| a.to_table == b.to_table && a.column == b.column && a.options == b.options,
    );
    operations.extend(
        added
            .into_iter()
            .map(|foreign_key| Operation::AddForeignKey {
                table: table.clone(),
                foreign_key,
            }),
    );
    operations.extend(
        removed
            .into_iter()
            .map(|foreign_key| Operation::RemoveForeignKey {
                table: table.clone(),
                foreign_key,
                table_line: new.line,
            }),
    );

    let (added, removed) = diff_keyed(
        &old.check_constraints,
        &new.check_constraints,
        CheckConstraint::key,
        |a, b| a.expression == b.expression && a.options == b.options,
    );
    operations.extend(
        added
            .into_iter()
            .map(|check| Operation::AddCheckConstraint {
                table: table.clone(),
                check,
            }),
    );
    operations.extend(
        removed
            .into_iter()
            .map(|check| Operation::RemoveCheckConstraint {
                table: table.clone(),
                check,
                table_line: new.line,
            }),
    );
}

/// 鍵で対応を取り、足したものと消したものを返す。
///
/// 同じ鍵でも中身が変わっていれば(`same` が偽なら)、消して足したものとして扱う。
fn diff_keyed<T: Clone>(
    old: &[T],
    new: &[T],
    key: impl Fn(&T) -> String,
    same: impl Fn(&T, &T) -> bool,
) -> (Vec<T>, Vec<T>) {
    let changed = |item: &T, others: &[T]| {
        others
            .iter()
            .find(|other| key(other) == key(item))
            .is_none_or(|other| !same(other, item))
    };
    let added = new
        .iter()
        .filter(|item| changed(item, old))
        .cloned()
        .collect();
    let removed = old
        .iter()
        .filter(|item| changed(item, new))
        .cloned()
        .collect();
    (added, removed)
}

fn diff_unknowns(old: &Schema, new: &Schema, operations: &mut Vec<Operation>) {
    let old_texts: BTreeSet<_> = old.unknowns.iter().map(|u| u.text.as_str()).collect();
    let new_texts: BTreeSet<_> = new.unknowns.iter().map(|u| u.text.as_str()).collect();

    for unknown in &new.unknowns {
        if !old_texts.contains(unknown.text.as_str()) {
            operations.push(Operation::UnknownChange {
                unknown: unknown.clone(),
                side: Side::New,
            });
        }
    }
    for unknown in &old.unknowns {
        if !new_texts.contains(unknown.text.as_str()) {
            operations.push(Operation::UnknownChange {
                unknown: unknown.clone(),
                side: Side::Old,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::parse;

    fn diff_sources(old: &str, new: &str) -> Vec<Operation> {
        diff(&parse(old).unwrap(), &parse(new).unwrap())
    }

    /// 操作を短い文字列にして、テストで比べやすくする。
    fn summarize(operations: &[Operation]) -> Vec<String> {
        operations
            .iter()
            .map(|operation| match operation {
                Operation::CreateTable { table, .. } => format!("create_table {table}"),
                Operation::DropTable { table, .. } => format!("drop_table {table}"),
                Operation::RenameTable { from, to, .. } => format!("rename_table {from} -> {to}"),
                Operation::AddColumn { table, column } => {
                    format!("add_column {table}.{}", column.name)
                }
                Operation::RemoveColumn { table, column, .. } => {
                    format!("remove_column {table}.{}", column.name)
                }
                Operation::RenameColumn {
                    table,
                    from,
                    column,
                } => {
                    format!("rename_column {table}.{from} -> {}", column.name)
                }
                Operation::ChangeColumn { table, after, .. } => {
                    format!("change_column {table}.{}", after.name)
                }
                Operation::AddIndex { table, index } => {
                    format!("add_index {table} {}", index.key())
                }
                Operation::RemoveIndex { table, index, .. } => {
                    format!("remove_index {table} {}", index.key())
                }
                Operation::AddForeignKey { table, foreign_key } => {
                    format!("add_foreign_key {table} {}", foreign_key.key())
                }
                Operation::RemoveForeignKey {
                    table, foreign_key, ..
                } => {
                    format!("remove_foreign_key {table} {}", foreign_key.key())
                }
                Operation::AddCheckConstraint { table, check } => {
                    format!("add_check_constraint {table} {}", check.key())
                }
                Operation::RemoveCheckConstraint { table, check, .. } => {
                    format!("remove_check_constraint {table} {}", check.key())
                }
                Operation::UnknownChange { unknown, side } => {
                    format!("unknown {side:?} {}", unknown.text)
                }
            })
            .collect()
    }

    const USERS: &str = r#"
create_table "users" do |t|
  t.string "name", null: false
  t.string "nickname"
  t.index ["name"], name: "index_users_on_name"
end
"#;

    #[test]
    fn no_change_means_no_operations() {
        assert!(diff_sources(USERS, USERS).is_empty());
    }

    #[test]
    fn detects_column_changes() {
        let new = r#"
create_table "users" do |t|
  t.string "name", null: true
  t.integer "age"
  t.index ["name"], name: "index_users_on_name"
end
"#;
        assert_eq!(
            summarize(&diff_sources(USERS, new)),
            [
                "change_column users.name",
                "add_column users.age",
                "remove_column users.nickname"
            ]
        );
    }

    #[test]
    fn detects_renames_with_renamed_from() {
        let new = r#"
create_table "members", renamed_from: "users" do |t|
  t.string "name", null: false
  t.string "display_name", renamed_from: "nickname"
  t.index ["name"], name: "index_users_on_name"
end
"#;
        assert_eq!(
            summarize(&diff_sources(USERS, new)),
            [
                "rename_table users -> members",
                "rename_column members.nickname -> display_name"
            ]
        );
    }

    #[test]
    fn detects_table_and_index_changes() {
        let new = r#"
create_table "users" do |t|
  t.string "name", null: false
  t.string "nickname"
  t.index ["name"], name: "index_users_on_name", unique: true
end

create_table "posts" do |t|
  t.text "body"
end
"#;
        assert_eq!(
            summarize(&diff_sources(USERS, new)),
            [
                "create_table posts",
                "add_index users index_users_on_name",
                "remove_index users index_users_on_name",
            ]
        );
        assert_eq!(summarize(&diff_sources(USERS, "")), ["drop_table users"]);
    }

    #[test]
    fn detects_foreign_key_and_check_constraint_changes() {
        let old = r#"
create_table "users" do |t|
  t.bigint "team_id"
  t.integer "age"
  t.check_constraint "age >= 0", name: "age_check"
end
add_foreign_key "users", "teams", column: "team_id", name: "fk_old"
"#;
        let new = r#"
create_table "users" do |t|
  t.bigint "team_id"
  t.integer "age"
  t.check_constraint "age > 0", name: "age_check"
end
add_foreign_key "users", "teams", column: "team_id", name: "fk_new"
"#;
        assert_eq!(
            summarize(&diff_sources(old, new)),
            [
                "add_foreign_key users fk_new",
                "remove_foreign_key users fk_old",
                "add_check_constraint users age_check",
                "remove_check_constraint users age_check",
            ]
        );
        assert!(diff_sources(new, new).is_empty());
    }

    #[test]
    fn foreign_keys_on_a_new_table_are_part_of_create_table() {
        let new = r#"
create_table "users" do |t|
  t.references "team", foreign_key: true
end
"#;
        assert_eq!(summarize(&diff_sources("", new)), ["create_table users"]);
    }

    #[test]
    fn reports_changed_unknowns_only() {
        let old = "require \"a\"\nrequire \"b\"\n";
        let new = "require \"a\"\nrequire \"c\"\n";
        assert_eq!(
            summarize(&diff_sources(old, new)),
            [r#"unknown New require "c""#, r#"unknown Old require "b""#]
        );
    }
}
