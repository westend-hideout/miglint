//! 前後 2 つのスキーマを比べて、共通の操作(`Operation`)の並びにする。
//!
//! 規則はこの操作だけを見る。入力の種類(Schemafile、マイグレーションなど)を増やしても、
//! 規則は書き直さずに済むようにするため。

use std::collections::BTreeSet;

use crate::schema::{Column, Index, Schema, Table, Unknown};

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
    /// 読めなかった文が増えた・減った。中身が分からないので、変わったことだけを伝える。
    UnknownChange {
        unknown: Unknown,
        side: Side,
    },
}

impl Operation {
    /// 設定ファイルで止めるときに指定する対象。カラムなら `テーブル.カラム`、テーブルなら `テーブル`、
    /// インデックスなら `テーブル.インデックスの鍵`(名前、なければカラムを `,` でつないだもの)。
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
            Self::UnknownChange { unknown, side } => (*side, unknown.line),
        }
    }

    /// 変更後のファイルで指す行。PR の差分に注釈を付けるときに使う。
    ///
    /// 変更前の行を指す操作は、その行が変更後のファイルにないので付け替える。
    /// カラムやインデックスの削除はテーブルの行、テーブルの削除など付け替え先がないものは `None`(ファイル全体)。
    pub fn new_line(&self) -> Option<usize> {
        match self {
            Self::RemoveColumn { table_line, .. } | Self::RemoveIndex { table_line, .. } => {
                Some(*table_line)
            }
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

    // 同じ鍵でも中身(カラムや unique)が変わっていれば、消して足したものとして扱う
    for new_index in &new.indexes {
        let same = old
            .indexes
            .iter()
            .find(|old_index| old_index.key() == new_index.key());
        if same.is_none_or(|old_index| !same_index(old_index, new_index)) {
            operations.push(Operation::AddIndex {
                table: table.clone(),
                index: new_index.clone(),
            });
        }
    }
    for old_index in &old.indexes {
        let same = new
            .indexes
            .iter()
            .find(|new_index| new_index.key() == old_index.key());
        if same.is_none_or(|new_index| !same_index(old_index, new_index)) {
            operations.push(Operation::RemoveIndex {
                table: table.clone(),
                index: old_index.clone(),
                table_line: new.line,
            });
        }
    }
}

fn same_index(a: &Index, b: &Index) -> bool {
    a.columns == b.columns && a.unique == b.unique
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
    fn reports_changed_unknowns_only() {
        let old = "require \"a\"\nrequire \"b\"\n";
        let new = "require \"a\"\nrequire \"c\"\n";
        assert_eq!(
            summarize(&diff_sources(old, new)),
            [r#"unknown New require "c""#, r#"unknown Old require "b""#]
        );
    }
}
