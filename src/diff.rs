//! Compares two schemas and turns the difference into a list of common operations (`Operation`).
//!
//! Rules only look at these operations, so that adding new kinds of input (Schemafile, migrations, ...)
//! does not require rewriting the rules.

use std::collections::{BTreeMap, BTreeSet};

use crate::schema::{CheckConstraint, Column, ForeignKey, Index, Schema, Table, Unknown};
use crate::version::Version;

/// Which file, old or new, a location points to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Before the change (the PR base). Removed things point to lines here.
    Old,
    /// After the change. Added and changed things point to lines here.
    New,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    CreateTable {
        table: String,
        /// The columns of the new table (to find things the database version doesn't support).
        columns: Vec<Column>,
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
    /// `create_table` options (`id:`, `charset:`, ...) changed.
    ChangeTableOptions {
        table: String,
        before: BTreeMap<String, String>,
        after: BTreeMap<String, String>,
        line: usize,
    },
    AddColumn {
        table: String,
        column: Column,
        /// Whether only added columns follow it in the new table. Otherwise it is inserted in the
        /// middle (Ridgepole adds every column with `after:`; schema.rb shows the database's column order).
        at_end: bool,
    },
    RemoveColumn {
        table: String,
        /// The removed column (its line is in the old file).
        column: Column,
        /// The table's `create_table` line in the new file. The removed line is not in the new file, so this is pointed to instead.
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
        /// The table's charset (from `charset:` or `collation:`), if written.
        table_charset: Option<String>,
    },
    AddIndex {
        table: String,
        index: Index,
    },
    RemoveIndex {
        table: String,
        /// The removed index (its line is in the old file).
        index: Index,
        /// The table's `create_table` line in the new file.
        table_line: usize,
    },
    AddForeignKey {
        table: String,
        foreign_key: ForeignKey,
    },
    RemoveForeignKey {
        table: String,
        /// The removed foreign key (its line is in the old file).
        foreign_key: ForeignKey,
        /// The table's `create_table` line in the new file.
        table_line: usize,
    },
    AddCheckConstraint {
        table: String,
        check: CheckConstraint,
    },
    RemoveCheckConstraint {
        table: String,
        /// The removed check constraint (its line is in the old file).
        check: CheckConstraint,
        /// The table's `create_table` line in the new file.
        table_line: usize,
    },
    /// An unparsable statement was added or removed. Its meaning is unknown, so only the change itself is reported.
    UnknownChange {
        unknown: Unknown,
        side: Side,
    },
}

impl Operation {
    /// The target used to ignore this in the config file: `table.column` for columns, `table` for tables,
    /// and `table.index_key` for indexes (the name, or the columns joined by `,`).
    /// Foreign keys and check constraints are also `table.key` (`ForeignKey::key`, `CheckConstraint::key`).
    /// Unparsable statements have no target, so this is `None` (they can't be ignored).
    pub fn target(&self) -> Option<String> {
        match self {
            Self::CreateTable { table, .. }
            | Self::DropTable { table, .. }
            | Self::ChangeTableOptions { table, .. } => Some(table.clone()),
            Self::RenameTable { from, .. } => Some(from.clone()),
            Self::AddColumn { table, column, .. } | Self::RemoveColumn { table, column, .. } => {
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

    /// The location to point to when reporting.
    pub fn location(&self) -> (Side, usize) {
        match self {
            Self::CreateTable { line, .. }
            | Self::RenameTable { line, .. }
            | Self::ChangeTableOptions { line, .. } => (Side::New, *line),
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

    /// The line in the new file. Used to annotate the PR diff.
    ///
    /// Operations that point to a line in the old file are moved, because that line is not in the new file:
    /// removed columns and indexes go to the table's line, and things with nowhere to go, such as dropped tables, are `None` (the whole file).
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

/// Turns the change from `old` to `new` into a list of operations.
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
                diff_table(
                    old_table,
                    new_table,
                    (old.activerecord, new.activerecord),
                    &mut operations,
                );
            }
            None => operations.push(Operation::CreateTable {
                table: name.clone(),
                columns: new_table.columns.clone(),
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

/// `activerecord` is the ActiveRecord version of the old and new files (for the index names Rails generates).
fn diff_table(
    old: &Table,
    new: &Table,
    activerecord: (Version, Version),
    operations: &mut Vec<Operation>,
) {
    let table = &new.name;
    let mut matched_old = BTreeSet::new();

    if old.options != new.options {
        operations.push(Operation::ChangeTableOptions {
            table: table.clone(),
            before: old.options.clone(),
            after: new.options.clone(),
            line: new.line,
        });
    }

    let in_old = |column: &Column| {
        old.column(&column.name).is_some()
            || column
                .renamed_from
                .as_ref()
                .is_some_and(|from| old.column(from).is_some())
    };
    for (position, new_column) in new.columns.iter().enumerate() {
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
                if old_column.sql_type != new_column.sql_type
                    || old_column.options != new_column.options
                {
                    operations.push(Operation::ChangeColumn {
                        table: table.clone(),
                        before: old_column.clone(),
                        after: new_column.clone(),
                        table_charset: charset_of(new.option("charset"), new.option("collation")),
                    });
                }
            }
            None => operations.push(Operation::AddColumn {
                table: table.clone(),
                column: new_column.clone(),
                at_end: !new.columns[position + 1..].iter().any(in_old),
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

    // An unnamed index is matched by the name Rails gives it, which depends on the table name
    let (added, removed) = diff_keyed(
        &old.indexes,
        &new.indexes,
        |index| index.match_key(&[&old.name, &new.name], activerecord.0),
        |index| index.match_key(&[&old.name, &new.name], activerecord.1),
        |a, b| a.columns == b.columns && a.unique == b.unique && a.options == b.options,
    );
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
        ForeignKey::match_key,
        ForeignKey::match_key,
        |a, b| {
            a.to_table == b.to_table
                && a.effective_columns() == b.effective_columns()
                && a.options == b.options
        },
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
        CheckConstraint::match_key,
        CheckConstraint::match_key,
        |a, b| a.canonical_expression() == b.canonical_expression() && a.options == b.options,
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

/// Matches items by key and returns the added and removed ones.
///
/// If an item with the same key changed (`same` is false), it is treated as removed and added.
fn diff_keyed<T: Clone>(
    old: &[T],
    new: &[T],
    old_key: impl Fn(&T) -> String,
    new_key: impl Fn(&T) -> String,
    same: impl Fn(&T, &T) -> bool,
) -> (Vec<T>, Vec<T>) {
    // Items with the same key are paired in order, so that a second item with a key already used
    // (e.g. a foreign key with a default name next to an unnamed one) is still reported
    let mut unmatched_old: Vec<Option<&T>> = old.iter().map(Some).collect();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for item in new {
        let key = new_key(item);
        let partner = unmatched_old
            .iter_mut()
            .find(|slot| slot.is_some_and(|other| old_key(other) == key))
            .and_then(Option::take);
        match partner {
            Some(other) if same(other, item) => {}
            Some(other) => {
                added.push(item.clone());
                removed.push(other.clone());
            }
            None => added.push(item.clone()),
        }
    }
    removed.extend(unmatched_old.into_iter().flatten().cloned());
    (added, removed)
}

/// The charset given directly, or the one a collation belongs to (`utf8mb4_bin` -> `utf8mb4`).
pub fn charset_of(charset: Option<&str>, collation: Option<&str>) -> Option<String> {
    charset
        .or_else(|| collation.and_then(|collation| collation.split('_').next()))
        .map(str::to_lowercase)
}

/// Unknown statements are compared as a multiset of their texts, so that a statement added a second time is reported.
fn diff_unknowns(old: &Schema, new: &Schema, operations: &mut Vec<Operation>) {
    let count = |unknowns: &[Unknown]| {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for unknown in unknowns {
            *counts.entry(unknown.text.clone()).or_default() += 1;
        }
        counts
    };
    // Statements beyond the count on the other side are the added (or removed) ones
    let mut changed = |unknowns: &[Unknown], mut other: BTreeMap<String, usize>, side: Side| {
        for unknown in unknowns {
            match other.get_mut(&unknown.text) {
                Some(remaining) if *remaining > 0 => *remaining -= 1,
                _ => operations.push(Operation::UnknownChange {
                    unknown: unknown.clone(),
                    side,
                }),
            }
        }
    };
    changed(&new.unknowns, count(&old.unknowns), Side::New);
    changed(&old.unknowns, count(&new.unknowns), Side::Old);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::parse;

    fn diff_sources(old: &str, new: &str) -> Vec<Operation> {
        diff(&parse(old).unwrap(), &parse(new).unwrap())
    }

    /// Turns an operation into a short string so tests can compare it easily.
    fn summarize(operations: &[Operation]) -> Vec<String> {
        operations
            .iter()
            .map(|operation| match operation {
                Operation::CreateTable { table, .. } => format!("create_table {table}"),
                Operation::DropTable { table, .. } => format!("drop_table {table}"),
                Operation::RenameTable { from, to, .. } => format!("rename_table {from} -> {to}"),
                Operation::ChangeTableOptions { table, .. } => {
                    format!("change_table_options {table}")
                }
                Operation::AddColumn {
                    table,
                    column,
                    at_end,
                } => {
                    let position = if *at_end { "" } else { " (middle)" };
                    format!("add_column {table}.{}{position}", column.name)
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
    fn tells_columns_added_at_the_end_from_ones_in_the_middle() {
        let old = "create_table \"t\" do |t|\n  t.integer \"a\"\n  t.integer \"b\"\nend\n";
        let new = "create_table \"t\" do |t|\n  t.integer \"x\"\n  t.integer \"a\"\n  t.integer \"y\"\n  t.integer \"b2\", renamed_from: \"b\"\n  t.integer \"z1\"\n  t.integer \"z2\"\nend\n";
        let found = summarize(&diff_sources(old, new));
        assert_eq!(
            found,
            [
                "add_column t.x (middle)",
                "add_column t.y (middle)",
                "rename_column t.b -> b2",
                "add_column t.z1",
                "add_column t.z2",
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

    // ---- an export by Ridgepole writes the same schema differently ----
    // The "exported" sides below are what Ridgepole 3.2.8 wrote back from MySQL 8.0.46.

    #[test]
    fn integer_limits_match_the_type_that_mysql_dumps() {
        let old = r#"
create_table "users" do |t|
  t.integer "normal", limit: 4
  t.integer "big5", limit: 5
  t.integer "big8", limit: 8
  t.bigint "bigint8", limit: 8
  t.integer "tiny", limit: 1
end
"#;
        let exported = r#"
create_table "users" do |t|
  t.integer "normal"
  t.bigint "big5"
  t.bigint "big8"
  t.bigint "bigint8"
  t.integer "tiny", limit: 1
end
"#;
        assert!(diff_sources(old, exported).is_empty());
    }

    #[test]
    fn check_constraint_expressions_are_compared_as_written() {
        let old = "create_table \"users\" do |t|\n  t.check_constraint \"age >= 0 AND age < 200\", name: \"c1\"\nend\n";
        // Only whitespace is ignored
        let spaced = "create_table \"users\" do |t|\n  t.check_constraint \"age>=0  AND age<200\", name: \"c1\"\nend\n";
        assert!(diff_sources(old, spaced).is_empty());
        // MySQL's rewrite is reported, so that no real change can be hidden
        let exported = "create_table \"users\" do |t|\n  t.check_constraint \"(`age` >= 0) and (`age` < 200)\", name: \"c1\"\nend\n";
        assert_eq!(
            summarize(&diff_sources(old, exported)),
            [
                "add_check_constraint users c1",
                "remove_check_constraint users c1"
            ]
        );
    }

    #[test]
    fn check_constraints_still_detect_real_changes() {
        let old = r#"
create_table "users" do |t|
  t.check_constraint "age >= 0", name: "c1"
  t.check_constraint "name IN ('a')", name: "c2"
end
"#;
        let new = r#"
create_table "users" do |t|
  t.check_constraint "age >= 1", name: "c1"
  t.check_constraint "name IN ('A')", name: "c2"
end
"#;
        assert_eq!(
            summarize(&diff_sources(old, new)),
            [
                "add_check_constraint users c1",
                "add_check_constraint users c2",
                "remove_check_constraint users c1",
                "remove_check_constraint users c2",
            ]
        );
    }

    #[test]
    fn references_match_the_index_and_foreign_key_that_an_export_writes() {
        let old = r#"
create_table "users" do |t|
  t.references "team", foreign_key: true
end
"#;
        let exported = r#"
create_table "users" do |t|
  t.bigint "team_id"
  t.index ["team_id"], name: "index_users_on_team_id"
end

add_foreign_key "users", "teams"
"#;
        assert!(diff_sources(old, exported).is_empty());
        assert!(diff_sources(exported, old).is_empty());
    }

    #[test]
    fn foreign_keys_on_other_columns_are_not_confused_with_the_default_one() {
        let old = r#"
create_table "users" do |t|
  t.bigint "team_id"
end

add_foreign_key "users", "teams"
"#;
        let new = r#"
create_table "users" do |t|
  t.bigint "team_id"
end

add_foreign_key "users", "teams", column: "owner_id"
"#;
        assert_eq!(
            summarize(&diff_sources(old, new)),
            [
                "add_foreign_key users owner_id",
                "remove_foreign_key users teams"
            ]
        );
    }

    #[test]
    fn named_foreign_keys_still_detect_a_column_change() {
        let old = "create_table \"users\" do |t|\nend\nadd_foreign_key \"users\", \"teams\", name: \"fk\"\n";
        let new = "create_table \"users\" do |t|\nend\nadd_foreign_key \"users\", \"teams\", column: \"owner_id\", name: \"fk\"\n";
        assert_eq!(
            summarize(&diff_sources(old, new)),
            ["add_foreign_key users fk", "remove_foreign_key users fk"]
        );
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
