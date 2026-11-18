//! Decides whether each operation is dangerous.
//!
//! Categories:
//! - A. Dangerous regardless of data size -> error
//! - B. Depends on the database version -> not handled yet (to be added with a version setting)
//! - C. Depends on data size -> warning, with a way to check
//!
//! Rule IDs are written by users to ignore results, so never change them once released.

use crate::diff::{Operation, Side};
use crate::models::IgnoredStatus;
use crate::schema::Column;

/// All rule IDs. Used to catch typos in the config file.
pub const RULES: [&str; 15] = [
    "remove-column",
    "rename-column",
    "rename-table",
    "narrow-column",
    "drop-table",
    "change-column-type",
    "add-not-null",
    "add-index",
    "wide-index",
    "add-auto-increment-column",
    "add-stored-generated-column",
    "add-expression-default-column",
    "add-foreign-key",
    "add-check-constraint",
    "unknown-change",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Should be blocked. Makes the exit code 1.
    Error,
    /// Dangerous in some situations.
    Warning,
    /// Couldn't be parsed, so it can't be decided.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: &'static str,
    pub severity: Severity,
    /// The target used to ignore this in the config file (such as `users.nickname`). `None` if it can't be ignored.
    pub target: Option<String>,
    pub title: String,
    pub help: String,
    pub side: Side,
    pub line: usize,
    /// The line in the new file, used to annotate the PR diff. `None` means the whole file.
    pub new_line: Option<usize>,
}

/// Checks a list of operations.
///
/// `ignored_status` takes `(table, column)` and returns whether ignored_columns is deployed.
pub fn check(
    operations: &[Operation],
    ignored_status: impl Fn(&str, &str) -> IgnoredStatus,
) -> Vec<Finding> {
    operations
        .iter()
        .flat_map(|operation| {
            check_one(operation, &ignored_status)
                .into_iter()
                .chain(check_index_columns(operation))
        })
        .collect()
}

/// Builds a finding with the operation's location and ignore target.
fn new_finding(
    operation: &Operation,
    rule: &'static str,
    severity: Severity,
    title: String,
    help: String,
) -> Finding {
    // A rule missing from RULES couldn't be ignored in the config file
    debug_assert!(RULES.contains(&rule), "{rule} is not in RULES");
    let (side, line) = operation.location();
    Finding {
        rule,
        severity,
        target: operation.target(),
        title,
        help,
        side,
        line,
        new_line: operation.new_line(),
    }
}

/// Non-unique indexes with more than three columns. Not dangerous, but rarely effective (following strong_migrations' recommendation).
fn check_index_columns(operation: &Operation) -> Option<Finding> {
    let Operation::AddIndex { table, index } = operation else {
        return None;
    };
    if index.unique || index.columns.len() <= 3 {
        return None;
    }
    Some(new_finding(
        operation,
        "wide-index",
        Severity::Warning,
        format!(
            "non-unique index on {table} has {} columns ({})",
            index.columns.len(),
            index.columns.join(", ")
        ),
        "A non-unique index with more than three columns rarely improves performance.\n\
         Instead, start the index with the columns that narrow down the results the most."
            .to_string(),
    ))
}

fn check_one(
    operation: &Operation,
    ignored_status: &impl Fn(&str, &str) -> IgnoredStatus,
) -> Option<Finding> {
    let finding = |rule, severity, title: String, help: String| {
        new_finding(operation, rule, severity, title, help)
    };

    match operation {
        Operation::RemoveColumn { table, column, .. } => {
            let name = &column.name;
            let reason = "Running app processes cache the column list at boot, so if the column disappears first, INSERTs and other queries fail.";
            let help = match ignored_status(table, name) {
                IgnoredStatus::Deployed => return None,
                IgnoredStatus::AddedInThisChange { model } => format!(
                    "\"{name}\" is added to ignored_columns of {model}, but that change is not deployed yet.\n\
                     {reason}\nDeploy the ignored_columns change on its own first, and remove the column in a separate change."
                ),
                IgnoredStatus::Missing { model } => format!(
                    "\"{name}\" is not in ignored_columns of {model}.\n\
                     {reason}\nAdd \"{name}\" to ignored_columns and deploy it first, then remove the column."
                ),
                IgnoredStatus::Unreadable { model } => format!(
                    "Could not read ignored_columns of {model}, so miglint can't verify that \"{name}\" is already deployed.\n\
                     {reason}\nMake sure \"{name}\" is in ignored_columns and that the change is deployed."
                ),
                IgnoredStatus::NoModel => format!(
                    "No model using table {table} was found, so ignored_columns can't be checked.\n\
                     {reason}\nAdd \"{name}\" to the model's ignored_columns and deploy it first, then remove the column.\n\
                     If the table name can't be inferred from the model's class name, add self.table_name to the model so miglint can find it."
                ),
                IgnoredStatus::NotChecked => format!(
                    "{reason}\nAdd \"{name}\" to the model's ignored_columns and deploy it first, then remove the column."
                ),
            };
            Some(finding("remove-column", Severity::Error, format!("removing column {table}.{name}"), help))
        }
        Operation::RenameColumn { table, from, column } => Some(finding(
            "rename-column",
            Severity::Error,
            format!("renaming column {table}.{from} to {}", column.name),
            "Running app processes keep using the old name, so queries fail during the switchover.\n\
             Do it in steps: add the new column, copy the data, switch the app over, then remove the old column."
                .to_string(),
        )),
        Operation::RenameTable { from, to, .. } => Some(finding(
            "rename-table",
            Severity::Error,
            format!("renaming table {from} to {to}"),
            "Running app processes keep using the old table name, so queries fail during the switchover.\n\
             Do it in steps, e.g. create a new table and copy the data, or put a view in between."
                .to_string(),
        )),
        Operation::DropTable { table, .. } => Some(finding(
            "drop-table",
            Severity::Warning,
            format!("dropping table {table}"),
            "Make sure the deployed app code no longer references this table (or its model).".to_string(),
        )),
        Operation::ChangeColumn { table, before, after } => check_change_column(table, before, after, finding),
        Operation::AddIndex { table, index } => Some(finding(
            "add-index",
            Severity::Warning,
            format!("adding an index on {table} ({})", index.columns.join(", ")),
            format!(
                "On a large table, building the index takes time and can cause replica lag. Check the approximate row count:\n\
                 SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}';"
            ),
        )),
        Operation::UnknownChange { unknown, side } => Some(finding(
            "unknown-change",
            Severity::Unknown,
            match side {
                Side::New => "added a statement miglint can't parse".to_string(),
                Side::Old => "removed a statement miglint can't parse".to_string(),
            },
            format!("miglint can't judge this statement, so check it by eye: {}", unknown.text),
        )),
        Operation::AddForeignKey { table, foreign_key } => Some(finding(
            "add-foreign-key",
            Severity::Warning,
            format!(
                "adding a foreign key from {table} to {}",
                foreign_key.to_table
            ),
            format!(
                "With foreign_key_checks enabled (the default), MySQL can only add a foreign key with the COPY algorithm, \
                 which copies the table and blocks writes while it runs. Check the approximate row count:\n\
                 SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}';"
            ),
        )),
        Operation::AddCheckConstraint { table, check } => Some(finding(
            "add-check-constraint",
            Severity::Warning,
            format!("adding a check constraint to {table}: {}", check.expression),
            format!(
                "MySQL 8.0.16 and later checks existing rows when the constraint is added, and the change fails if any row violates it.\n\
                 Make sure no rows violate it first: SELECT COUNT(*) FROM {table} WHERE NOT ({});",
                check.expression
            ),
        )),
        Operation::AddColumn { table, column } => check_add_column(table, column, finding),
        // Removing foreign keys and check constraints doesn't validate existing rows, so it isn't reported
        Operation::CreateTable { .. }
        | Operation::RemoveIndex { .. }
        | Operation::RemoveForeignKey { .. }
        | Operation::RemoveCheckConstraint { .. } => None,
    }
}

/// Adding a column to an existing table. Only cases that block writes on MySQL are reported.
fn check_add_column(
    table: &str,
    column: &Column,
    finding: impl Fn(&'static str, Severity, String, String) -> Finding,
) -> Option<Finding> {
    let name = format!("{table}.{}", column.name);
    let row_count = format!(
        "SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}';"
    );

    if column.option("auto_increment") == Some("true") {
        return Some(finding(
            "add-auto-increment-column",
            Severity::Warning,
            format!("adding an auto-increment column {name}"),
            format!(
                "MySQL doesn't permit concurrent writes while adding an auto-increment column \
                 (at least ALGORITHM=INPLACE, LOCK=SHARED is required), so writes are blocked until it finishes. \
                 Check the approximate row count:\n{row_count}"
            ),
        ));
    }

    // Rails dumps MySQL expression defaults in parentheses, like `-> { "(now())" }`.
    // `CURRENT_TIMESTAMP` and the like without parentheses aren't expression defaults and can be added with INSTANT (verified on MySQL 8.0.46)
    if let Some(expression) = &column.default_function
        && expression.trim_start().starts_with('(')
    {
        return Some(finding(
            "add-expression-default-column",
            Severity::Warning,
            format!("adding a column with an expression default {name}"),
            format!(
                "MySQL 8.0 adds a column with an expression default such as {expression} with the COPY algorithm, \
                 which copies the table and blocks writes while it runs. \
                 Instead, add the column without a default, then set the default in a separate change \
                 (setting an expression default on an existing column doesn't copy the table). \
                 Check the approximate row count:\n{row_count}"
            ),
        ));
    }

    if column.type_name == "virtual" && column.option("stored") == Some("true") {
        return Some(finding(
            "add-stored-generated-column",
            Severity::Warning,
            format!("adding a stored generated column {name}"),
            format!(
                "MySQL can't add a STORED generated column in place: it rebuilds the table and blocks writes while it runs. \
                 A VIRTUAL generated column can be added without rebuilding the table. Check the approximate row count:\n{row_count}"
            ),
        ));
    }

    None
}

fn check_change_column(
    table: &str,
    before: &Column,
    after: &Column,
    finding: impl Fn(&'static str, Severity, String, String) -> Finding,
) -> Option<Finding> {
    let column = format!("{table}.{}", after.name);

    // `t.integer limit: 8` is read as `t.bigint`, so shrinking it to `t.integer` is a narrowing, not just a type change
    if let (Some(old_bytes), Some(new_bytes)) = (integer_bytes(before), integer_bytes(after))
        && new_bytes < old_bytes
    {
        return Some(finding(
            "narrow-column",
            Severity::Error,
            format!("shrinking the integer column {column} from {old_bytes} to {new_bytes} bytes"),
            "If existing data doesn't fit, the change fails or the data gets truncated.\n\
             Before shrinking, make sure no rows exceed the new range."
                .to_string(),
        ));
    }

    if before.type_name != after.type_name {
        return Some(finding(
            "change-column-type",
            Severity::Warning,
            format!(
                "changing the type of {column} from {} to {}",
                before.type_name, after.type_name
            ),
            "In MySQL, changing a column type copies the table and blocks writes while it runs.\n\
             Check the table size, and make sure no data gets truncated or fails to convert."
                .to_string(),
        ));
    }

    if let (Some(old_limit), Some(new_limit)) = (limit(before), limit(after))
        && new_limit < old_limit
    {
        return Some(finding(
            "narrow-column",
            Severity::Error,
            format!("shrinking the limit of {column} from {old_limit} to {new_limit}"),
            "If existing data doesn't fit, the change fails or the data gets truncated.\n\
             Before shrinking, make sure no rows exceed the new limit."
                .to_string(),
        ));
    }

    if before.nullable() && !after.nullable() {
        return Some(finding(
            "add-not-null",
            Severity::Warning,
            format!("adding NOT NULL to {column}"),
            format!(
                "The change fails if existing rows contain NULL. It also rebuilds the table, which takes time on large tables.\n\
                 First make sure there are no NULL rows: SELECT COUNT(*) FROM {table} WHERE {} IS NULL;",
                after.name
            ),
        ));
    }

    None
}

fn limit(column: &Column) -> Option<u64> {
    column.option("limit")?.parse().ok()
}

/// The size in bytes of an integer column: `limit:` for `t.integer` (4 if omitted), and 8 for `t.bigint`.
fn integer_bytes(column: &Column) -> Option<u64> {
    match column.type_name.as_str() {
        "integer" => Some(limit(column).unwrap_or(4)),
        "bigint" => Some(8),
        _ => None,
    }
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
        // `t.integer limit: 8` is a bigint, so shrinking it to an int is still a narrowing
        for (before, after) in [
            (r#"t.integer "n", limit: 8"#, r#"t.integer "n""#),
            (r#"t.bigint "n""#, r#"t.integer "n", limit: 2"#),
            (r#"t.integer "n""#, r#"t.integer "n", limit: 1"#),
        ] {
            assert_eq!(
                check_sources(&users(before), &users(after)),
                [("narrow-column", Severity::Error)],
                "{before} -> {after}"
            );
        }
        assert_eq!(
            check_sources(&users(r#"t.integer "n""#), &users(r#"t.bigint "n""#)),
            [("change-column-type", Severity::Warning)]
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
    fn adding_a_foreign_key_is_a_warning_but_removing_is_fine() {
        let before = users(r#"t.bigint "team_id""#);
        let after = users(r#"t.references "team", foreign_key: true, index: false"#);
        assert_eq!(
            check_sources(&before, &after),
            [("add-foreign-key", Severity::Warning)]
        );
        assert_eq!(check_sources(&after, &before), []);
        assert_eq!(check_sources("", &after), []);
    }

    #[test]
    fn adding_a_check_constraint_is_a_warning_but_removing_is_fine() {
        let before = users(r#"t.integer "age""#);
        let after = users(
            r#"t.integer "age"
t.check_constraint "age >= 0", name: "age_check""#,
        );
        assert_eq!(
            check_sources(&before, &after),
            [("add-check-constraint", Severity::Warning)]
        );
        assert_eq!(check_sources(&after, &before), []);
        assert_eq!(check_sources("", &after), []);
    }

    #[test]
    fn adding_columns_that_block_writes_is_a_warning() {
        let before = users(r#"t.string "name""#);
        let with = |line: &str| users(&format!("t.string \"name\"\n{line}"));

        assert_eq!(
            check_sources(&before, &with(r#"t.integer "seq", auto_increment: true"#)),
            [("add-auto-increment-column", Severity::Warning)]
        );
        assert_eq!(
            check_sources(
                &before,
                &with(r#"t.virtual "name_upper", type: :string, as: "UPPER(name)", stored: true"#)
            ),
            [("add-stored-generated-column", Severity::Warning)]
        );
        // VIRTUAL generated columns can be added with INSTANT
        assert_eq!(
            check_sources(
                &before,
                &with(r#"t.virtual "name_upper", type: :string, as: "UPPER(name)""#)
            ),
            []
        );
        // A new table has no rows, so this is fine
        assert_eq!(
            check_sources("", &with(r#"t.integer "seq", auto_increment: true"#)),
            []
        );
    }

    #[test]
    fn adding_a_column_with_an_expression_default_is_a_warning() {
        let before = users(r#"t.string "name""#);
        let with = |line: &str| users(&format!("t.string \"name\"\n{line}"));

        // Parenthesized expression defaults use COPY on MySQL 8.0 (verified on 8.0.46)
        assert_eq!(
            check_sources(
                &before,
                &with(r#"t.datetime "synced_at", default: -> { "(now())" }"#)
            ),
            [("add-expression-default-column", Severity::Warning)]
        );
        // CURRENT_TIMESTAMP without parentheses isn't an expression default and can be added with INSTANT
        assert_eq!(
            check_sources(
                &before,
                &with(r#"t.datetime "synced_at", default: -> { "CURRENT_TIMESTAMP" }"#)
            ),
            []
        );
        // Plain literal defaults can also be added with INSTANT
        assert_eq!(
            check_sources(&before, &with(r#"t.integer "count", default: 0"#)),
            []
        );
        assert_eq!(
            check_sources(
                "",
                &with(r#"t.datetime "synced_at", default: -> { "(now())" }"#)
            ),
            []
        );
    }

    #[test]
    fn non_unique_indexes_with_more_than_three_columns_are_a_warning() {
        let before = users("t.string \"a\"\nt.string \"b\"\nt.string \"c\"\nt.string \"d\"");
        let with = |index: &str| {
            users(&format!(
                "t.string \"a\"\nt.string \"b\"\nt.string \"c\"\nt.string \"d\"\n{index}"
            ))
        };

        assert_eq!(
            check_sources(&before, &with(r#"t.index ["a", "b", "c", "d"]"#)),
            [
                ("add-index", Severity::Warning),
                ("wide-index", Severity::Warning)
            ]
        );
        assert_eq!(
            check_sources(&before, &with(r#"t.index ["a", "b", "c"]"#)),
            [("add-index", Severity::Warning)]
        );
        assert_eq!(
            check_sources(
                &before,
                &with(r#"t.index ["a", "b", "c", "d"], unique: true"#)
            ),
            [("add-index", Severity::Warning)]
        );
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
