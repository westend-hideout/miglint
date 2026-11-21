//! Decides whether each operation is dangerous.
//!
//! Categories:
//! - A. Dangerous regardless of data size -> error
//! - B. Depends on the database version -> decided with the MySQL version (`mysql_version` in the config)
//! - C. Depends on data size -> warning, with a way to check
//!
//! Every change that `diff` finds must end up in a rule or be known to be safe: a change that
//! miglint can't classify is reported rather than passed silently.
//! Claims about MySQL behavior were verified with ALGORITHM=INSTANT / INPLACE, LOCK=NONE on MySQL 8.0.11,
//! 8.0.12, 8.0.13, 8.0.15, 8.0.16, 8.0.28, 8.0.29, 8.0.46, 8.4.13 and 9.7.4 (see tests/mysql.rs).
//!
//! Rule IDs are written by users to ignore results, so never change them once released.

use std::collections::BTreeMap;

use crate::diff::{Operation, Side};
use crate::models::IgnoredStatus;
use crate::schema::Column;
use crate::version::Version;

/// All rule IDs. Used to catch typos in the config file.
pub const RULES: [&str; 19] = [
    "remove-column",
    "rename-column",
    "rename-table",
    "narrow-column",
    "drop-table",
    "change-column-type",
    "change-column",
    "change-table-options",
    "add-not-null",
    "add-not-null-column",
    "add-index",
    "wide-index",
    "add-column-rebuild",
    "add-auto-increment-column",
    "add-stored-generated-column",
    "add-expression-default-column",
    "add-foreign-key",
    "add-check-constraint",
    "unknown-change",
];

/// Column options whose change MySQL applies without blocking writes (INSTANT, or INPLACE with LOCK=NONE).
/// `null` is handled by `add-not-null` (and dropping NOT NULL is INPLACE with LOCK=NONE).
const ONLINE_COLUMN_OPTIONS: [&str; 5] = ["default", "comment", "null", "after", "first"];

/// Table options whose change MySQL applies without blocking writes.
const ONLINE_TABLE_OPTIONS: [&str; 1] = ["comment"];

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

/// Checks a list of operations for a database running `mysql`.
///
/// `ignored_status` takes `(table, column)` and returns whether ignored_columns is deployed.
pub fn check(
    operations: &[Operation],
    mysql: Version,
    ignored_status: impl Fn(&str, &str) -> IgnoredStatus,
) -> Vec<Finding> {
    operations
        .iter()
        .flat_map(|operation| {
            check_one(operation, mysql, &ignored_status)
                .into_iter()
                .chain(check_index_columns(operation))
        })
        .collect()
}

/// MySQL accepts expression defaults (`DEFAULT (now())`) from 8.0.13.
fn supports_expression_defaults(mysql: Version) -> bool {
    mysql.at_least(8, 0, 13)
}

/// The expression of an expression default. Rails dumps them in parentheses, like `-> { "(now())" }`;
/// `CURRENT_TIMESTAMP` and the like without parentheses aren't expression defaults.
fn expression_default(column: &Column) -> Option<&str> {
    column
        .default_function
        .as_deref()
        .filter(|expression| expression.trim_start().starts_with('('))
}

/// An expression default on a MySQL version that rejects it (with a syntax error).
fn unsupported_expression_default(
    column_name: &str,
    expression: &str,
    mysql: Version,
) -> (String, String) {
    (
        format!("MySQL {mysql} doesn't support the expression default of {column_name}"),
        format!(
            "Expression defaults such as {expression} need MySQL 8.0.13 or later; on MySQL {mysql} the change fails \
             with a syntax error. Upgrade MySQL, or set the value from the application instead."
        ),
    )
}

/// The schema file doesn't exist at the merge base, so everything in it looks new and nothing is checked.
/// Reported as undecidable so that it is never silent (for example when the file was moved or renamed).
pub fn missing_base_schema(base: &str, path: &str, found_instead: Option<&str>) -> Finding {
    let hint = match found_instead {
        Some(other) => format!(
            "{other} exists at {base}. If the schema file was moved or renamed, compare against it with: \
             git show {base}:{other} > old_schema && miglint --old old_schema {path}"
        ),
        None => "If the schema file was moved or renamed, compare against the old file with --old."
            .to_string(),
    };
    Finding {
        rule: "unknown-change",
        severity: Severity::Unknown,
        target: None,
        title: format!("{path} doesn't exist at {base}, so nothing could be compared"),
        help: format!(
            "Every table in {path} is treated as newly created, so removed or changed tables can't be detected.\n{hint}"
        ),
        side: Side::New,
        line: 1,
        new_line: None,
    }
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

fn row_count_query(table: &str) -> String {
    format!(
        "SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}';"
    )
}

fn check_one(
    operation: &Operation,
    mysql: Version,
    ignored_status: &impl Fn(&str, &str) -> IgnoredStatus,
) -> Vec<Finding> {
    let finding = |rule, severity, title: String, help: String| {
        new_finding(operation, rule, severity, title, help)
    };

    match operation {
        Operation::RemoveColumn { table, column, .. } => {
            let name = &column.name;
            let reason = "Running app processes cache the column list at boot, so if the column disappears first, INSERTs and other queries fail.";
            let help = match ignored_status(table, name) {
                IgnoredStatus::Deployed => return Vec::new(),
                IgnoredStatus::AddedInThisChange { model } => format!(
                    "\"{name}\" is added to ignored_columns of {model}, but that change is not deployed yet.\n\
                     {reason}\nDeploy the ignored_columns change on its own first, and remove the column in a separate change."
                ),
                IgnoredStatus::Missing { model } => format!(
                    "\"{name}\" is not in ignored_columns of {model} at the merge base (the deployed code).\n\
                     {reason}\nAdd \"{name}\" to ignored_columns and deploy it first, then remove the column."
                ),
                IgnoredStatus::Unreadable { model } => format!(
                    "Could not read {model}, so miglint can't verify that \"{name}\" is already in ignored_columns.\n\
                     {reason}\nMake sure \"{name}\" is in ignored_columns and that the change is deployed."
                ),
                IgnoredStatus::NoModel { models_dir } => format!(
                    "No model using table {table} was found in {models_dir} at the merge base, so ignored_columns can't be checked.\n\
                     {reason}\nAdd \"{name}\" to the model's ignored_columns and deploy it first, then remove the column.\n\
                     If the table name can't be inferred from the model's class name, add self.table_name to the model so miglint can find it."
                ),
                IgnoredStatus::NotChecked => format!(
                    "{reason}\nAdd \"{name}\" to the model's ignored_columns and deploy it first, then remove the column."
                ),
            };
            vec![finding("remove-column", Severity::Error, format!("removing column {table}.{name}"), help)]
        }
        Operation::RenameColumn { table, from, column } => vec![finding(
            "rename-column",
            Severity::Error,
            format!("renaming column {table}.{from} to {}", column.name),
            "Running app processes keep using the old name, so queries fail during the switchover.\n\
             Do it in steps: add the new column, copy the data, switch the app over, then remove the old column."
                .to_string(),
        )],
        Operation::RenameTable { from, to, .. } => vec![finding(
            "rename-table",
            Severity::Error,
            format!("renaming table {from} to {to}"),
            "Running app processes keep using the old table name, so queries fail during the switchover.\n\
             Do it in steps, e.g. create a new table and copy the data, or put a view in between."
                .to_string(),
        )],
        Operation::DropTable { table, .. } => vec![finding(
            "drop-table",
            Severity::Warning,
            format!("dropping table {table}"),
            "Make sure the deployed app code no longer references this table (or its model).".to_string(),
        )],
        Operation::ChangeTableOptions {
            table,
            before,
            after,
            ..
        } => {
            // Without charset, collation or options, the server default applies, whose value is unknown.
            // Ridgepole's export always writes them, so they are compared only when both sides have them
            let unknown_defaults: Vec<&str> = ["charset", "collation", "options"]
                .into_iter()
                .filter(|key| !before.contains_key(*key) || !after.contains_key(*key))
                .collect();
            let skip: Vec<&str> = ONLINE_TABLE_OPTIONS.iter().copied().chain(unknown_defaults).collect();
            let changed = changed_keys(before, after, &skip);
            if changed.is_empty() {
                return Vec::new();
            }
            vec![finding(
                "change-table-options",
                Severity::Warning,
                format!("changing table options of {table} ({})", describe_changes(&changed, before, after)),
                format!(
                    "Changing the primary key (id:, primary_key:), charset, collation or ENGINE options rebuilds or copies the table, \
                     which can block writes while it runs. (Ridgepole applies these only with --allow-pk-change or \
                     --mysql-change-table-options.) Check the approximate row count:\n{}",
                    row_count_query(table)
                ),
            )]
        }
        Operation::ChangeColumn {
            table,
            before,
            after,
            table_charset,
        } => check_change_column(
            table,
            before,
            after,
            table_charset.as_deref(),
            mysql,
            finding,
        ),
        Operation::AddIndex { table, index } => {
            let mut help = String::new();
            if matches!(index.option("type"), Some("fulltext" | "spatial")) {
                help.push_str(
                    "MySQL can't build a FULLTEXT or SPATIAL index with LOCK=NONE, so writes are blocked while it is built.\n",
                );
            }
            if index.unique {
                help.push_str(&format!(
                    "Building a unique index fails if existing rows have duplicates. Check first: \
                     SELECT {cols}, COUNT(*) FROM {table} GROUP BY {cols} HAVING COUNT(*) > 1;\n",
                    cols = index.columns.join(", ")
                ));
            }
            help.push_str(&format!(
                "On a large table, building the index takes time and can cause replica lag. Check the approximate row count:\n{}",
                row_count_query(table)
            ));
            vec![finding(
                "add-index",
                Severity::Warning,
                format!(
                    "adding {} on {table} ({})",
                    if index.unique { "a unique index" } else { "an index" },
                    index.columns.join(", ")
                ),
                help,
            )]
        }
        Operation::UnknownChange { unknown, side } => vec![finding(
            "unknown-change",
            Severity::Unknown,
            match side {
                Side::New => "added a statement miglint can't parse".to_string(),
                Side::Old => "removed a statement miglint can't parse".to_string(),
            },
            format!("miglint can't judge this statement, so check it by eye: {}", unknown.text),
        )],
        Operation::AddForeignKey { table, foreign_key } => vec![finding(
            "add-foreign-key",
            Severity::Warning,
            format!(
                "adding a foreign key from {table} to {}",
                foreign_key.to_table
            ),
            format!(
                "With foreign_key_checks enabled (the default), MySQL can only add a foreign key with the COPY algorithm, \
                 which copies the table and blocks writes while it runs. Check the approximate row count:\n{}",
                row_count_query(table)
            ),
        )],
        // Before 8.0.16, MySQL parses check constraints and ignores them (verified on 8.0.15: INSTANT)
        Operation::AddCheckConstraint { .. } if !mysql.at_least(8, 0, 16) => Vec::new(),
        Operation::AddCheckConstraint { table, check } => vec![finding(
            "add-check-constraint",
            Severity::Warning,
            format!("adding a check constraint to {table}: {}", check.expression),
            format!(
                "MySQL 8.0.16 and later adds a check constraint with the COPY algorithm and checks existing rows, \
                 so writes are blocked while it runs, and the change fails if any row violates it.\n\
                 Make sure no rows violate it first: SELECT COUNT(*) FROM {table} WHERE NOT ({});",
                check.expression
            ),
        )],
        Operation::AddColumn {
            table,
            column,
            at_end,
        } => check_add_column(table, column, *at_end, mysql, finding),
        // A new table has no rows, so only what the MySQL version can't do at all is reported
        Operation::CreateTable { table, columns, .. } if !supports_expression_defaults(mysql) => {
            columns
                .iter()
                .filter_map(|column| {
                    let expression = expression_default(column)?;
                    let (title, help) = unsupported_expression_default(
                        &format!("{table}.{}", column.name),
                        expression,
                        mysql,
                    );
                    let mut found = finding(
                        "add-expression-default-column",
                        Severity::Error,
                        title,
                        help,
                    );
                    found.target = Some(format!("{table}.{}", column.name));
                    found.line = column.line;
                    found.new_line = Some(column.line);
                    Some(found)
                })
                .collect()
        }
        // Removing foreign keys and check constraints doesn't validate existing rows, so it isn't reported
        Operation::CreateTable { .. }
        | Operation::RemoveIndex { .. }
        | Operation::RemoveForeignKey { .. }
        | Operation::RemoveCheckConstraint { .. } => Vec::new(),
    }
}

/// Adding a column to an existing table. `at_end` tells whether it is added after all existing columns.
fn check_add_column(
    table: &str,
    column: &Column,
    at_end: bool,
    mysql: Version,
    finding: impl Fn(&'static str, Severity, String, String) -> Finding,
) -> Vec<Finding> {
    let name = format!("{table}.{}", column.name);
    let row_count = row_count_query(table);
    let mut findings = Vec::new();
    let auto_increment = column.option("auto_increment") == Some("true");
    let generated = column.type_name == "virtual";
    let expression = expression_default(column);

    // MySQL adds a column with INSTANT from 8.0.12, and in the middle of the table (`AFTER` an existing
    // column, as Ridgepole writes it) from 8.0.29; before that it rebuilds the table in place.
    // Columns reported below as blocking writes are left to those rules
    if !auto_increment
        && !generated
        && expression.is_none()
        && (!mysql.at_least(8, 0, 12) || (!at_end && !mysql.at_least(8, 0, 29)))
    {
        let reason = if mysql.at_least(8, 0, 12) {
            "MySQL before 8.0.29 can add a column with INSTANT only after the last column"
        } else {
            "MySQL before 8.0.12 can't add a column with INSTANT"
        };
        findings.push(finding(
            "add-column-rebuild",
            Severity::Warning,
            format!("adding column {name} rebuilds the table on MySQL {mysql}"),
            format!(
                "{reason}, so it rebuilds the table in place. Writes continue, but on a large table it takes time \
                 and can cause replica lag. Adding the column after the last column (MySQL 8.0.12 and later) \
                 or upgrading to MySQL 8.0.29 or later avoids the rebuild. Check the approximate row count:\n{row_count}"
            ),
        ));
    }

    if auto_increment {
        findings.push(finding(
            "add-auto-increment-column",
            Severity::Warning,
            format!("adding an auto-increment column {name}"),
            format!(
                "MySQL doesn't permit concurrent writes while adding an auto-increment column \
                 (at least ALGORITHM=INPLACE, LOCK=SHARED is required), so writes are blocked until it finishes. \
                 MySQL also requires the column to be a key in the same statement: Ridgepole adds the column and its index \
                 in separate statements, so the change fails with error 1075. Check the approximate row count:\n{row_count}"
            ),
        ));
    }

    // `CURRENT_TIMESTAMP` and the like without parentheses aren't expression defaults and can be added with INSTANT
    if let Some(expression) = expression {
        if supports_expression_defaults(mysql) {
            findings.push(finding(
                "add-expression-default-column",
                Severity::Warning,
                format!("adding a column with an expression default {name}"),
                format!(
                    "MySQL adds a column with an expression default such as {expression} with the COPY algorithm, \
                     which copies the table and blocks writes while it runs. \
                     Instead, add the column without a default, then set the default in a separate change \
                     (setting an expression default on an existing column doesn't copy the table). \
                     Check the approximate row count:\n{row_count}"
                ),
            ));
        } else {
            let (title, help) = unsupported_expression_default(&name, expression, mysql);
            findings.push(finding(
                "add-expression-default-column",
                Severity::Error,
                title,
                help,
            ));
        }
    }

    if generated && column.option("stored") == Some("true") {
        findings.push(finding(
            "add-stored-generated-column",
            Severity::Warning,
            format!("adding a stored generated column {name}"),
            format!(
                "MySQL can't add a STORED generated column in place: it rebuilds the table and blocks writes while it runs. \
                 A VIRTUAL generated column can be added without rebuilding the table. Check the approximate row count:\n{row_count}"
            ),
        ));
    }

    let has_default = column.options.contains_key("default") || column.default_function.is_some();
    if !column.nullable()
        && !has_default
        && !generated
        && column.option("auto_increment") != Some("true")
    {
        findings.push(finding(
            "add-not-null-column",
            Severity::Error,
            format!("adding a NOT NULL column without a default {name}"),
            format!(
                "MySQL adds the column at once, but app processes that are still running don't know about it, \
                 so their INSERTs into {table} fail with \"Field '{col}' doesn't have a default value\" until they restart.\n\
                 Add the column with a default (or as nullable), deploy the code that writes it, then add NOT NULL if needed.",
                col = column.name
            ),
        ));
    }

    findings
}

fn check_change_column(
    table: &str,
    before: &Column,
    after: &Column,
    table_charset: Option<&str>,
    mysql: Version,
    finding: impl Fn(&'static str, Severity, String, String) -> Finding,
) -> Vec<Finding> {
    let column = format!("{table}.{}", after.name);
    let mut findings = Vec::new();
    // Setting an expression default is INSTANT where it is supported, so only old versions are reported
    if let Some(expression) = expression_default(after)
        && expression_default(before) != Some(expression)
        && !supports_expression_defaults(mysql)
    {
        let (title, help) = unsupported_expression_default(&column, expression, mysql);
        findings.push(finding(
            "add-expression-default-column",
            Severity::Error,
            title,
            help,
        ));
    }
    let narrowing = narrowing(before, after);
    let shrink_help = "If existing data doesn't fit, the change fails or the data gets truncated, \
                       and MySQL copies the table while blocking writes.\n\
                       Before shrinking, make sure no rows exceed the new size.";

    if let Some(description) = &narrowing {
        findings.push(finding(
            "narrow-column",
            Severity::Error,
            format!("shrinking {column} ({description})"),
            shrink_help.to_string(),
        ));
    } else if before.sql_type != after.sql_type
        && !widens_in_place(before, after, table_charset)
        && !same_storage_type(&before.sql_type, &after.sql_type)
        && !appends_members(&before.sql_type, &after.sql_type)
    {
        findings.push(finding(
            "change-column-type",
            Severity::Warning,
            format!(
                "changing the type of {column} from {} to {}",
                before.sql_type, after.sql_type
            ),
            "In MySQL, changing a column type copies the table and blocks writes while it runs.\n\
             (Only these are done in place: widening a VARCHAR or VARBINARY whose byte length stays on the same side of 255 bytes, \
             and adding ENUM or SET members at the end without growing the storage size.)\n\
             Check the table size, and make sure no data gets truncated or fails to convert."
                .to_string(),
        ));
    }

    // Precision and scale are covered by narrow-column when they shrink
    let mut skip = ONLINE_COLUMN_OPTIONS.to_vec();
    if narrowing.is_some() {
        skip.extend(["precision", "scale"]);
    }
    let changed = changed_keys(&before.options, &after.options, &skip);
    if !changed.is_empty() {
        findings.push(finding(
            "change-column",
            Severity::Warning,
            format!(
                "changing {column} ({})",
                describe_changes(&changed, &before.options, &after.options)
            ),
            "MySQL copies the table for changes such as unsigned, charset, collation, precision, scale, \
             or a generated column's expression, which blocks writes while it runs.\n\
             Check the table size, and make sure no data fails to convert."
                .to_string(),
        ));
    }

    if before.nullable() && !after.nullable() {
        findings.push(finding(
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

    findings
}

/// The keys whose values differ, except those in `skip`.
fn changed_keys(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    skip: &[&str],
) -> Vec<String> {
    let mut keys: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|key| !skip.contains(&key.as_str()) && before.get(*key) != after.get(*key))
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

fn describe_changes(
    keys: &[String],
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> String {
    let value = |map: &BTreeMap<String, String>, key: &str| {
        map.get(key)
            .cloned()
            .unwrap_or_else(|| "(none)".to_string())
    };
    keys.iter()
        .map(|key| format!("{key}: {} -> {}", value(before, key), value(after, key)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Character,
    Binary,
    Integer,
    Float,
}

/// The kind and size of a MySQL type: characters for VARCHAR, bytes for TEXT, BLOB and numbers.
fn capacity(sql_type: &str) -> Option<(Family, u64)> {
    let sized = |prefix: &str| {
        sql_type
            .strip_prefix(prefix)?
            .strip_suffix(')')?
            .parse::<u64>()
            .ok()
    };
    if let Some(length) = sized("varchar(") {
        return Some((Family::Character, length));
    }
    if let Some(length) = sized("varbinary(") {
        return Some((Family::Binary, length));
    }
    Some(match sql_type {
        "tinytext" => (Family::Character, 0xff),
        "text" => (Family::Character, 0xffff),
        "mediumtext" => (Family::Character, 0xff_ffff),
        "longtext" => (Family::Character, 0xffff_ffff),
        "tinyblob" => (Family::Binary, 0xff),
        "blob" => (Family::Binary, 0xffff),
        "mediumblob" => (Family::Binary, 0xff_ffff),
        "longblob" => (Family::Binary, 0xffff_ffff),
        "tinyint" | "tinyint(1)" => (Family::Integer, 1),
        "smallint" => (Family::Integer, 2),
        "mediumint" => (Family::Integer, 3),
        "int" => (Family::Integer, 4),
        "bigint" => (Family::Integer, 8),
        "float" => (Family::Float, 4),
        "double" => (Family::Float, 8),
        _ => return None,
    })
}

/// Describes how the column shrinks, if it does.
fn narrowing(before: &Column, after: &Column) -> Option<String> {
    if let (Some((old_family, old_size)), Some((new_family, new_size))) =
        (capacity(&before.sql_type), capacity(&after.sql_type))
        && old_family == new_family
        && new_size < old_size
    {
        return Some(format!("{} -> {}", before.sql_type, after.sql_type));
    }
    // The schema reader writes defaults explicitly or drops them (see `normalize_precision`)
    let number = |column: &Column, key: &str| -> Option<u64> {
        match (column.option(key), column.sql_type.as_str(), key) {
            (Some(value), _, _) => value.parse().ok(),
            (None, "datetime", "precision") => Some(6),
            (None, "time", "precision") => Some(0),
            _ => None,
        }
    };
    if before.sql_type == "decimal" && after.sql_type == "decimal" {
        let (old_p, new_p) = (number(before, "precision")?, number(after, "precision")?);
        let (old_s, new_s) = (
            number(before, "scale").unwrap_or(0),
            number(after, "scale").unwrap_or(0),
        );
        if new_p < old_p
            || new_s < old_s
            || new_p.saturating_sub(new_s) < old_p.saturating_sub(old_s)
        {
            return Some(format!(
                "decimal({old_p},{old_s}) -> decimal({new_p},{new_s})"
            ));
        }
    }
    if ["datetime", "time", "timestamp"].contains(&before.sql_type.as_str())
        && before.sql_type == after.sql_type
        && let (Some(old_p), Some(new_p)) =
            (number(before, "precision"), number(after, "precision"))
        && new_p < old_p
    {
        return Some(format!("fractional seconds precision {old_p} -> {new_p}"));
    }
    None
}

/// Widening a VARCHAR or VARBINARY is done in place (INPLACE, LOCK=NONE) only while its maximum byte length
/// stays on the same side of 255 bytes, because the length prefix grows from 1 to 2 bytes there.
/// The charset comes from the column (`charset:` or `collation:`), else the table; with neither,
/// utf8mb4 is assumed. An unknown charset is treated as not in place, so the change is reported.
fn widens_in_place(before: &Column, after: &Column, table_charset: Option<&str>) -> bool {
    let (Some((old_family, old)), Some((new_family, new))) =
        (capacity(&before.sql_type), capacity(&after.sql_type))
    else {
        return false;
    };
    let varchar = before.sql_type.starts_with("varchar(") && after.sql_type.starts_with("varchar(");
    let varbinary =
        before.sql_type.starts_with("varbinary(") && after.sql_type.starts_with("varbinary(");
    if old_family != new_family || !(varchar || varbinary) || new < old {
        return false;
    }
    let bytes_per_char = if varbinary {
        1
    } else {
        let charset = crate::diff::charset_of(after.option("charset"), after.option("collation"))
            .or_else(|| table_charset.map(String::from));
        match charset.as_deref() {
            None | Some("utf8mb4" | "utf16" | "utf16le" | "utf32") => 4,
            Some("utf8mb3" | "utf8") => 3,
            Some("ucs2") => 2,
            Some("latin1" | "ascii" | "binary" | "latin2" | "cp1250" | "cp1251") => 1,
            Some(_) => return false,
        }
    };
    (old * bytes_per_char <= 255) == (new * bytes_per_char <= 255)
}

/// `t.boolean` (`tinyint(1)`) and `t.integer limit: 1` (`tinyint`) differ only in the display width,
/// which MySQL changes with INSTANT.
fn same_storage_type(before: &str, after: &str) -> bool {
    let base = |sql_type: &str| -> String {
        if sql_type == "tinyint(1)" {
            "tinyint".to_string()
        } else {
            sql_type.to_string()
        }
    };
    base(before) == base(after)
}

/// Adding ENUM or SET members at the end is INSTANT as long as the storage size doesn't grow.
/// Any other change to the members (inserting, reordering, removing, renaming) copies the table.
fn appends_members(before: &str, after: &str) -> bool {
    let (Some((old_kind, old)), Some((new_kind, new))) = (members(before), members(after)) else {
        return false;
    };
    old_kind == new_kind
        && new.starts_with(&old)
        && storage_bytes(old_kind, old.len()) == storage_bytes(new_kind, new.len())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberType {
    Enum,
    Set,
}

/// The storage size of an ENUM (1 or 2 bytes) or SET (1, 2, 3, 4 or 8 bytes) with `count` members.
fn storage_bytes(kind: MemberType, count: usize) -> usize {
    match kind {
        MemberType::Enum if count <= 0xff => 1,
        MemberType::Enum => 2,
        MemberType::Set => match count.div_ceil(8) {
            bytes @ 0..=4 => bytes,
            _ => 8,
        },
    }
}

/// The members of `enum('a','b')` or `set('a','b')` as written, quotes included, ignoring whitespace
/// between them. `None` for other types or anything that can't be read.
fn members(sql_type: &str) -> Option<(MemberType, Vec<&str>)> {
    let (kind, rest) = sql_type.trim().split_once('(')?;
    let kind = match kind.trim().to_ascii_lowercase().as_str() {
        "enum" => MemberType::Enum,
        "set" => MemberType::Set,
        _ => return None,
    };
    let mut rest = rest.strip_suffix(')')?.trim_start();
    let mut members = Vec::new();
    loop {
        let quote = rest.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        // The closing quote: a doubled quote or a backslash escape stays inside the member
        let mut end = None;
        let mut chars = rest.char_indices().skip(1).peekable();
        while let Some((i, c)) = chars.next() {
            if c == '\\' {
                chars.next();
            } else if c == quote {
                if chars.peek().is_some_and(|(_, next)| *next == quote) {
                    chars.next();
                } else {
                    end = Some(i);
                    break;
                }
            }
        }
        let end = end?;
        members.push(&rest[..=end]);
        rest = rest[end + 1..].trim_start();
        if rest.is_empty() {
            return Some((kind, members));
        }
        rest = rest.strip_prefix(',')?.trim_start();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::diff;
    use crate::schema::parse;

    fn check_sources(old: &str, new: &str) -> Vec<(&'static str, Severity)> {
        check_sources_on(Version::NEWEST, old, new)
    }

    fn check_sources_on(mysql: Version, old: &str, new: &str) -> Vec<(&'static str, Severity)> {
        check(
            &diff(&parse(old).unwrap(), &parse(new).unwrap()),
            mysql,
            |_, _| IgnoredStatus::NotChecked,
        )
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
        // Widening a VARCHAR stays in place while it stays under 255 bytes (63 * 4 = 252 in utf8mb4)
        assert_eq!(
            check_sources(
                &users(r#"t.string "name", limit: 50"#),
                &users(r#"t.string "name", limit: 63"#)
            ),
            []
        );
        assert_eq!(
            check_sources(
                &users(r#"t.string "name", limit: 50"#),
                &users(r#"t.string "name", limit: 191"#)
            ),
            [("change-column-type", Severity::Warning)]
        );
        // The default limit of a string is 255
        assert_eq!(
            check_sources(
                &users(r#"t.string "name""#),
                &users(r#"t.string "name", limit: 20"#)
            ),
            [("narrow-column", Severity::Error)]
        );
        for (before, after) in [
            (r#"t.text "body", size: :long"#, r#"t.text "body""#),
            (r#"t.text "body""#, r#"t.string "body""#),
            (
                r#"t.decimal "price", precision: 10, scale: 4"#,
                r#"t.decimal "price", precision: 10, scale: 2"#,
            ),
            (
                r#"t.datetime "at", precision: 6"#,
                r#"t.datetime "at", precision: nil"#,
            ),
        ] {
            assert_eq!(
                check_sources(&users(before), &users(after)),
                [("narrow-column", Severity::Error)],
                "{before} -> {after}"
            );
        }
        assert_eq!(
            check_sources(
                &users(r#"t.string "name""#),
                &users(r#"t.string "name", null: false"#)
            ),
            [("add-not-null", Severity::Warning)]
        );
    }

    #[test]
    fn other_column_changes_are_reported() {
        for (before, after) in [
            (r#"t.integer "n""#, r#"t.integer "n", unsigned: true"#),
            (r#"t.string "s""#, r#"t.string "s", charset: "latin1""#),
            (
                r#"t.decimal "d", precision: 10, scale: 2"#,
                r#"t.decimal "d", precision: 12, scale: 2"#,
            ),
            (
                r#"t.virtual "v", type: :integer, as: "a + 1""#,
                r#"t.virtual "v", type: :integer, as: "a + 2""#,
            ),
            (
                r#"t.virtual "v", type: :string, as: "a""#,
                r#"t.virtual "v", type: :integer, as: "a""#,
            ),
            // Expressions are compared as written, so MySQL's rewrite is reported too
            (
                r#"t.virtual "v", type: :integer, as: "a + 1""#,
                r#"t.virtual "v", type: :integer, as: "(`a` + 1)""#,
            ),
        ] {
            assert_eq!(
                check_sources(&users(before), &users(after)),
                [("change-column", Severity::Warning)],
                "{before} -> {after}"
            );
        }
        // Done without blocking writes (verified on MySQL 8.0.46)
        for (before, after) in [
            (
                r#"t.integer "n", default: 0"#,
                r#"t.integer "n", default: 1"#,
            ),
            (r#"t.string "s""#, r#"t.string "s", comment: "x""#),
            (r#"t.integer "n", null: false"#, r#"t.integer "n""#),
        ] {
            assert_eq!(
                check_sources(&users(before), &users(after)),
                [],
                "{before} -> {after}"
            );
        }
        // Each problem is reported, so ignoring one doesn't hide another
        assert_eq!(
            check_sources(
                &users(r#"t.string "n""#),
                &users(r#"t.text "n", null: false"#)
            ),
            [
                ("change-column-type", Severity::Warning),
                ("add-not-null", Severity::Warning)
            ]
        );
    }

    #[test]
    fn table_option_changes_are_reported() {
        let table = |options: &str| format!("create_table \"users\"{options} do |t|\nend\n");
        assert_eq!(
            check_sources(&table(", id: :integer"), &table(", id: :bigint")),
            [("change-table-options", Severity::Warning)]
        );
        assert_eq!(
            check_sources(
                &table(r#", charset: "utf8mb3""#),
                &table(r#", charset: "utf8mb4""#)
            ),
            [("change-table-options", Severity::Warning)]
        );
        assert_eq!(check_sources(&table(""), &table(", id: :bigint")), []);
        // Ridgepole's export adds charset and collation to a Schemafile that omitted them
        assert_eq!(
            check_sources(
                &table(""),
                &table(r#", charset: "utf8mb4", collation: "utf8mb4_0900_ai_ci""#)
            ),
            []
        );
        assert_eq!(check_sources(&table(""), &table(r#", comment: "x""#)), []);
    }

    #[test]
    fn adding_a_not_null_column_without_a_default_is_an_error() {
        let before = users(r#"t.string "name""#);
        let with = |line: &str| users(&format!("t.string \"name\"\n{line}"));
        assert_eq!(
            check_sources(&before, &with(r#"t.string "code", null: false"#)),
            [("add-not-null-column", Severity::Error)]
        );
        // Ridgepole's timestamps are NOT NULL by default
        assert_eq!(
            check_sources(&before, &with("t.timestamps")),
            [
                ("add-not-null-column", Severity::Error),
                ("add-not-null-column", Severity::Error)
            ]
        );
        assert_eq!(
            check_sources(
                &before,
                &with(r#"t.string "code", null: false, default: """#)
            ),
            []
        );
        assert_eq!(check_sources(&before, &with("t.timestamps null: true")), []);
        assert_eq!(
            check_sources("", &with(r#"t.string "code", null: false"#)),
            []
        );
    }

    #[test]
    fn index_option_changes_are_reported() {
        let before = users("t.text \"body\"\nt.index [\"body\"], name: \"idx_body\", length: 10");
        let after =
            users("t.text \"body\"\nt.index [\"body\"], name: \"idx_body\", type: :fulltext");
        let found = check(
            &diff(&parse(&before).unwrap(), &parse(&after).unwrap()),
            Version::NEWEST,
            |_, _| IgnoredStatus::NotChecked,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rule, "add-index");
        assert!(found[0].help.contains("FULLTEXT"), "{}", found[0].help);
        // An index added through `index:` on a column is also seen
        assert_eq!(
            check_sources(
                &users(r#"t.string "email""#),
                &users(r#"t.string "email", index: { name: "idx_email" }"#)
            ),
            [("add-index", Severity::Warning)]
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
                &with(r#"t.datetime "synced_at", default: -> { "CURRENT_TIMESTAMP(6)" }"#)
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

    /// Verified on MySQL 8.0.46 with ALGORITHM=INPLACE, LOCK=NONE.
    #[test]
    fn varchar_widening_uses_the_charset_of_the_column_or_table() {
        let table = |charset: &str, column: &str| {
            format!("create_table \"users\"{charset} do |t|\n{column}\nend\n")
        };
        let latin1 = r#", charset: "latin1""#;
        // 100 -> 300 bytes crosses 255 in latin1: the table is copied
        assert_eq!(
            check_sources(
                &table(latin1, r#"t.string "s", limit: 100"#),
                &table(latin1, r#"t.string "s", limit: 300"#)
            ),
            [("change-column-type", Severity::Warning)]
        );
        // 50 -> 100 bytes stays under 255 in latin1: done in place
        assert_eq!(
            check_sources(
                &table(latin1, r#"t.string "s", limit: 50"#),
                &table(latin1, r#"t.string "s", limit: 100"#)
            ),
            []
        );
        // A column collation gives the charset too
        assert_eq!(
            check_sources(
                &table(
                    "",
                    r#"t.string "s", limit: 100, collation: "latin1_swedish_ci""#
                ),
                &table(
                    "",
                    r#"t.string "s", limit: 300, collation: "latin1_swedish_ci""#
                )
            ),
            [("change-column-type", Severity::Warning)]
        );
        let utf8mb3 = r#", charset: "utf8mb3""#;
        assert_eq!(
            check_sources(
                &table(utf8mb3, r#"t.string "s", limit: 70"#),
                &table(utf8mb3, r#"t.string "s", limit: 100"#)
            ),
            [("change-column-type", Severity::Warning)]
        );
        // VARBINARY follows the same rule with one byte per character
        assert_eq!(
            check_sources(
                &table("", r#"t.binary "b", limit: 10"#),
                &table("", r#"t.binary "b", limit: 20"#)
            ),
            []
        );
    }

    /// Verified on MySQL 8.0.46 with ALGORITHM=INSTANT / INPLACE, LOCK=NONE.
    #[test]
    fn appending_enum_and_set_members_is_done_in_place() {
        let column = |sql_type: &str| users(&format!("t.column \"e\", \"{sql_type}\""));
        let members = |kind: &str, n: usize| {
            let list: Vec<String> = (0..n).map(|i| format!("'v{i}'")).collect();
            format!("{kind}({})", list.join(","))
        };
        for (before, after) in [
            ("enum('a','b')".to_string(), "enum('a','b','c')".to_string()),
            // Only whitespace between members differs
            ("enum('a', 'b')".to_string(), "enum('a','b')".to_string()),
            ("set('a','b')".to_string(), "set('a','b','c')".to_string()),
            (members("enum", 254), members("enum", 255)),
            (members("enum", 256), members("enum", 300)),
            (members("set", 7), members("set", 8)),
            (members("set", 33), members("set", 40)),
        ] {
            assert_eq!(
                check_sources(&column(&before), &column(&after)),
                [],
                "{before} -> {after}"
            );
        }
        for (before, after) in [
            // Inserting, reordering, removing or renaming a member copies the table
            ("enum('a','b')".to_string(), "enum('a','x','b')".to_string()),
            ("enum('a','b')".to_string(), "enum('b','a')".to_string()),
            ("enum('a','b','c')".to_string(), "enum('a','b')".to_string()),
            ("enum('a','b')".to_string(), "enum('a','B')".to_string()),
            ("enum('a','b')".to_string(), "set('a','b','c')".to_string()),
            // The storage size grows: 1 -> 2 bytes for enum, 1 -> 2 and 4 -> 8 bytes for set
            (members("enum", 255), members("enum", 256)),
            (members("set", 8), members("set", 9)),
            (members("set", 32), members("set", 33)),
        ] {
            assert_eq!(
                check_sources(&column(&before), &column(&after)),
                [("change-column-type", Severity::Warning)],
                "{before} -> {after}"
            );
        }
    }

    /// Verified on MySQL 8.0.46 with ALGORITHM=INSTANT: only the display width differs.
    #[test]
    fn switching_between_boolean_and_tinyint_is_done_in_place() {
        for (before, after) in [
            (r#"t.boolean "flag""#, r#"t.integer "flag", limit: 1"#),
            (r#"t.integer "flag", limit: 1"#, r#"t.boolean "flag""#),
        ] {
            assert_eq!(
                check_sources(&users(before), &users(after)),
                [],
                "{before} -> {after}"
            );
        }
        assert_eq!(
            check_sources(&users(r#"t.boolean "flag""#), &users(r#"t.integer "flag""#)),
            [("change-column-type", Severity::Warning)]
        );
    }

    /// Verified with ALGORITHM=INSTANT / INPLACE, LOCK=NONE on MySQL 8.0.11 to 9.7.4 (see tests/mysql.rs).
    #[test]
    fn adding_columns_depends_on_the_mysql_version() {
        let v = |major, minor, patch| Version::new(major, minor, patch);
        let before = users("t.integer \"a\"\nt.integer \"b\"");
        let at_end = users("t.integer \"a\"\nt.integer \"b\"\nt.integer \"c\"");
        let middle = users("t.integer \"a\"\nt.integer \"c\"\nt.integer \"b\"");
        let rebuild = [("add-column-rebuild", Severity::Warning)];
        // Before 8.0.12 every column is added by rebuilding the table
        assert_eq!(check_sources_on(v(8, 0, 11), &before, &at_end), rebuild);
        // From 8.0.12, at the end with INSTANT (even with Ridgepole's `AFTER <last column>`)
        assert_eq!(check_sources_on(v(8, 0, 12), &before, &at_end), []);
        // In the middle, INSTANT only from 8.0.29
        assert_eq!(check_sources_on(v(8, 0, 28), &before, &middle), rebuild);
        assert_eq!(check_sources_on(v(8, 0, 29), &before, &middle), []);
        assert_eq!(check_sources(&before, &middle), []);
        // A VIRTUAL generated column doesn't rebuild the table
        let with_virtual = users(
            "t.integer \"a\"\nt.virtual \"v\", type: :integer, as: \"a + 1\"\nt.integer \"b\"",
        );
        assert_eq!(check_sources_on(v(8, 0, 11), &before, &with_virtual), []);
    }

    #[test]
    fn expression_defaults_need_mysql_8_0_13() {
        let v = |major, minor, patch| Version::new(major, minor, patch);
        let before = users("t.string \"name\"");
        let added = users("t.string \"name\"\nt.datetime \"at\", default: -> { \"(now())\" }");
        assert_eq!(
            check_sources_on(v(8, 0, 12), &before, &added),
            [("add-expression-default-column", Severity::Error)]
        );
        assert_eq!(
            check_sources_on(v(8, 0, 13), &before, &added),
            [("add-expression-default-column", Severity::Warning)]
        );
        // Setting one on an existing column, or creating a table with one
        let existing = users("t.datetime \"at\"");
        let set = users("t.datetime \"at\", default: -> { \"(now())\" }");
        assert_eq!(
            check_sources_on(v(8, 0, 12), &existing, &set),
            [("add-expression-default-column", Severity::Error)]
        );
        assert_eq!(check_sources_on(v(8, 0, 13), &existing, &set), []);
        assert_eq!(
            check_sources_on(v(8, 0, 12), "", &set),
            [("add-expression-default-column", Severity::Error)]
        );
        assert_eq!(check_sources_on(v(8, 0, 13), "", &set), []);
    }

    #[test]
    fn check_constraints_are_ignored_before_mysql_8_0_16() {
        let before = users("t.integer \"age\"");
        let after = users("t.integer \"age\"\nt.check_constraint \"age >= 0\"");
        assert_eq!(
            check_sources_on(Version::new(8, 0, 15), &before, &after),
            []
        );
        assert_eq!(
            check_sources_on(Version::new(8, 0, 16), &before, &after),
            [("add-check-constraint", Severity::Warning)]
        );
    }

    #[test]
    fn omitted_precision_is_the_default() {
        for (before, after) in [
            // MySQL's decimal is decimal(10,0), and the change truncates silently
            (
                r#"t.decimal "d", precision: 12, scale: 2"#,
                r#"t.decimal "d""#,
            ),
            (r#"t.time "t", precision: 6"#, r#"t.time "t""#),
            // ActiveRecord 7+ creates datetime with precision 6
            (r#"t.datetime "at""#, r#"t.datetime "at", precision: nil"#),
        ] {
            assert_eq!(
                check_sources(&users(before), &users(after)),
                [("narrow-column", Severity::Error)],
                "{before} -> {after}"
            );
        }
        for (before, after) in [
            (r#"t.datetime "at", precision: 6"#, r#"t.datetime "at""#),
            (
                r#"t.decimal "d""#,
                r#"t.decimal "d", precision: 10, scale: 0"#,
            ),
        ] {
            assert_eq!(
                check_sources(&users(before), &users(after)),
                [],
                "{before} -> {after}"
            );
        }
    }

    #[test]
    fn a_second_foreign_key_or_check_with_the_same_key_is_reported() {
        let before = users(r#"t.bigint "team_id""#);
        let fk = "\nend\nadd_foreign_key \"users\", \"teams\"\nadd_foreign_key \"users\", \"teams\", name: \"fk_rails_0123456789\"\n";
        let after = format!("create_table \"users\" do |t|\nt.bigint \"team_id\"{fk}");
        assert_eq!(
            check_sources(&before, &after),
            [
                ("add-foreign-key", Severity::Warning),
                ("add-foreign-key", Severity::Warning)
            ]
        );
    }
}
