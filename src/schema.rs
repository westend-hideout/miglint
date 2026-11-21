//! Reads a schema file (Ridgepole's Schemafile or Rails' schema.rb)
//! into tables, columns, and indexes.
//!
//! The file is not executed as Ruby. It is parsed into a syntax tree with Prism, and only calls of known shapes are read.
//! Unparsable statements are collected in `Schema::unknowns` instead of being silently dropped.
//! A statement is also unparsable when a value miglint interprets (a name, a column, `unique:`, ...)
//! isn't a literal, because guessing it could hide a change.
//!
//! Different spellings of the same definition are normalized, following ActiveRecord 8.1's MySQL adapter
//! and Ridgepole 3.2's DSL, so that re-exporting a schema doesn't look like a change.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use ruby_prism::{CallNode, Node};
use sha2::{Digest, Sha256};

use crate::inflector::{pluralize, singularize};
use crate::ruby::{
    UNREADABLE_KEYWORD, block_statements, hash_entries, lambda_string, line_of, method_name,
    source_text, split_arguments, string_list, string_value,
};
use crate::sql;
use crate::version::Version;

/// The contents of one schema file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Schema {
    pub tables: BTreeMap<String, Table>,
    /// Statements that couldn't be interpreted. They are diffed by their source text and reported as undecidable if changed.
    pub unknowns: Vec<Unknown>,
    /// The ActiveRecord version the file is read with: schema.rb's `ActiveRecord::Schema[x.y]`, else the configured one.
    pub activerecord: Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    /// Ridgepole's `renamed_from:`.
    pub renamed_from: Option<String>,
    /// `create_table` options such as `id:`, `primary_key:`, `charset:`, `collation:`, `options:`, `comment:`.
    pub options: BTreeMap<String, String>,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    pub check_constraints: Vec<CheckConstraint>,
    pub line: usize,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// The Rails type, such as `string` for `t.string`. Ridgepole aliases are resolved (`t.longtext` is `text`).
    pub type_name: String,
    /// The MySQL type the column gets, such as `varchar(255)`, `int`, `bigint`, `mediumtext`.
    /// `limit:` and `size:` are folded into it, because different spellings give the same type.
    pub sql_type: String,
    /// Other options such as `"null" => "false"`. String and symbol values are kept without quotes,
    /// other values as Ruby source text. `null: true` and `default: nil` are dropped, as they are the defaults.
    pub options: BTreeMap<String, String>,
    /// Ridgepole's `renamed_from:`.
    pub renamed_from: Option<String>,
    /// The body of `default: -> { "(now())" }` (`(now())`). Rails writes it into the SQL `DEFAULT` as is.
    pub default_function: Option<String>,
    pub line: usize,
}

impl Column {
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }

    /// NULL is allowed unless `null: false` is given (the same default as Rails).
    pub fn nullable(&self) -> bool {
        self.option("null") != Some("false")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub columns: Vec<String>,
    pub name: Option<String>,
    pub unique: bool,
    /// Other options such as `length:`, `order:`, `where:`, `using:`, `type:`.
    pub options: BTreeMap<String, String>,
    pub line: usize,
}

impl Index {
    /// The target used to ignore this index in the config file: the name if any, otherwise the columns.
    pub fn key(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.columns.join(","))
    }

    /// The key used to match an index between the old and new schemas.
    ///
    /// A name equal to the one Rails generates for one of `tables` and the columns is treated like no name,
    /// so that `t.references "team"` matches the named `t.index` that an export writes for it.
    /// Both the old and new table names are given, because a renamed table may keep its index names.
    pub fn match_key(&self, tables: &[&str], activerecord: Version) -> String {
        match &self.name {
            Some(name)
                if !tables
                    .iter()
                    .any(|table| *name == rails_index_name(table, &self.columns, activerecord)) =>
            {
                format!("name:{name}")
            }
            _ => format!("columns:{}", self.columns.join(",")),
        }
    }

    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }
}

/// The index name Rails generates (`generate_index_name` in ActiveRecord 8.1). ActiveRecord 7.1 and later
/// shorten a long name with a hash; 7.0 keeps it as is (and refuses to create an index with it).
fn rails_index_name(table: &str, columns: &[String], activerecord: Version) -> String {
    const MAX_INDEX_NAME_SIZE: usize = 62;
    let name = format!("index_{table}_on_{}", columns.join("_and_"));
    if name.len() <= MAX_INDEX_NAME_SIZE || !activerecord.at_least(7, 1, 0) {
        return name;
    }
    let hashed = format!("_{}", &sha256_hex(&name)[..10]);
    let short = format!("idx_on_{}", columns.join("_"));
    format!(
        "{}{hashed}",
        truncate_bytes(&short, MAX_INDEX_NAME_SIZE - hashed.len())
    )
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn truncate_bytes(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A foreign key, read from `t.references ..., foreign_key: true`, `t.foreign_key`, and `add_foreign_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    /// The referenced table.
    pub to_table: String,
    /// The referencing columns. `None` when `column:` is omitted, in which case Rails uses
    /// the singular of the referenced table plus `_id` (see `effective_columns`).
    pub columns: Option<Vec<String>>,
    pub name: Option<String>,
    /// Other options such as `on_delete: :cascade`.
    pub options: BTreeMap<String, String>,
    pub line: usize,
}

static DEFAULT_FOREIGN_KEY_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^fk_rails_[0-9a-f]{10}$").expect("valid regex"));
static DEFAULT_CHECK_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^chk_rails_[0-9a-f]{10}$").expect("valid regex"));

impl ForeignKey {
    /// The target used to ignore this foreign key in the config file: the name, else the columns, else the referenced table.
    pub fn key(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.columns.as_ref().map(|columns| columns.join(",")))
            .unwrap_or_else(|| self.to_table.clone())
    }

    /// The columns the foreign key is on. Without `column:`, Rails uses `foreign_key_column_for(to_table, "id")`.
    pub fn effective_columns(&self) -> Vec<String> {
        self.columns
            .clone()
            .unwrap_or_else(|| vec![format!("{}_id", singularize(&self.to_table))])
    }

    /// The key used to match a foreign key between the old and new schemas.
    ///
    /// A name Rails generates (`fk_rails_<hash>`) is treated like no name: Rails and Ridgepole omit it
    /// when exporting, unless asked to keep it.
    pub fn match_key(&self) -> String {
        match &self.name {
            Some(name) if !DEFAULT_FOREIGN_KEY_NAME.is_match(name) => format!("name:{name}"),
            _ => format!("columns:{}", self.effective_columns().join(",")),
        }
    }
}

/// A check constraint, read from `t.check_constraint` and `add_check_constraint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckConstraint {
    pub expression: String,
    pub name: Option<String>,
    pub options: BTreeMap<String, String>,
    pub line: usize,
}

impl CheckConstraint {
    /// The target used to ignore this constraint in the config file: the name, else the expression.
    pub fn key(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.expression.clone())
    }

    /// The key used to match a constraint between the old and new schemas: the name, else the expression.
    /// A name Rails generates (`chk_rails_<hash>`) is treated like no name.
    pub fn match_key(&self) -> String {
        match &self.name {
            Some(name) if !DEFAULT_CHECK_NAME.is_match(name) => format!("name:{name}"),
            _ => format!("expression:{}", self.canonical_expression()),
        }
    }

    /// The expression in a form that ignores how MySQL rewrites it (see `sql::canonical`).
    pub fn canonical_expression(&self) -> String {
        sql::canonical(&self.expression)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    /// The statement's source. Statements inside a table are prefixed with the table name, like `users: t.check_constraint ...`.
    pub text: String,
    pub line: usize,
}

/// Reads a file that a Schemafile `require`s. Takes the path relative to the Schemafile's directory
/// (as Ridgepole resolves it) and returns its contents, or `None` if there is no such file.
pub type Loader<'a> = dyn Fn(&str) -> Result<Option<String>> + 'a;

/// Parses the contents of a schema file with the newest ActiveRecord. `require` statements are kept as unknowns.
pub fn parse(source: &str) -> Result<Schema> {
    parse_with(source, &|_| Ok(None), Version::NEWEST)
}

/// Parses the contents of a schema file, reading files it `require`s with `load`.
/// `activerecord` is the configured version; schema.rb's `ActiveRecord::Schema[x.y]` takes precedence.
pub fn parse_with(source: &str, load: &Loader<'_>, activerecord: Version) -> Result<Schema> {
    let mut reader = Reader {
        schema: Schema {
            activerecord,
            ..Schema::default()
        },
        load,
        dir: String::new(),
        line_override: None,
        depth: 0,
    };
    reader.read_source(source)?;
    Ok(reader.schema)
}

struct Reader<'a> {
    schema: Schema,
    load: &'a Loader<'a>,
    /// The directory of the file being read, relative to the Schemafile's directory (for `require_relative`).
    dir: String,
    /// Statements from a required file are reported at the `require` line of the main file.
    line_override: Option<usize>,
    depth: usize,
}

const MAX_REQUIRE_DEPTH: usize = 16;

impl Reader<'_> {
    fn read_source(&mut self, source: &str) -> Result<()> {
        let result = ruby_prism::parse(source.as_bytes());
        if let Some(error) = result.errors().next() {
            bail!(
                "line {}: not valid Ruby: {}",
                error.location().start_line(),
                String::from_utf8_lossy(error.message())
            );
        }
        let root = result.node();
        let Some(program) = root.as_program_node() else {
            bail!("unexpected Ruby syntax tree");
        };
        for statement in program.statements().body().iter() {
            self.read_top_level(&statement)?;
        }
        Ok(())
    }

    fn line(&self, node: &Node<'_>) -> usize {
        self.line_override.unwrap_or_else(|| line_of(node))
    }

    /// The precision of a `datetime` without `precision:`: 6 since ActiveRecord 7.0, 0 before.
    fn datetime_precision(&self) -> &'static str {
        if self.schema.activerecord.at_least(7, 0, 0) {
            "6"
        } else {
            "0"
        }
    }

    fn unknown(&mut self, text: String, node: &Node<'_>) {
        let line = self.line(node);
        self.schema.unknowns.push(Unknown { text, line });
    }

    fn read_top_level(&mut self, node: &Node<'_>) -> Result<()> {
        let Some(call) = node.as_call_node() else {
            self.unknown(source_text(node), node);
            return Ok(());
        };
        let read = match method_name(&call).as_str() {
            "create_table" => self.read_create_table(&call),
            "add_index" => self.read_add_index(&call),
            "add_foreign_key" => self.read_add_foreign_key(&call),
            "add_check_constraint" => self.read_add_check_constraint(&call),
            "require" | "require_relative" => return self.read_require(&call, node),
            // `ActiveRecord::Schema[7.1].define(version: ...) do ... end` in schema.rb
            "define" => match block_statements(&call) {
                Some(statements) => {
                    if let Some(version) = call.receiver().as_ref().and_then(schema_rb_version) {
                        self.schema.activerecord = version;
                    }
                    for statement in statements {
                        self.read_top_level(&statement)?;
                    }
                    Some(())
                }
                None => None,
            },
            _ => None,
        };
        if read.is_none() {
            self.unknown(source_text(node), node);
        }
        Ok(())
    }

    /// Ridgepole's `require` reads another Schemafile relative to the main one (`.rb` may be omitted).
    /// A file that doesn't exist is a Ruby library for Ridgepole, so it is kept as an unknown.
    fn read_require(&mut self, call: &CallNode<'_>, node: &Node<'_>) -> Result<()> {
        let (positional, keywords) = split_arguments(call);
        let path = match (positional.as_slice(), keywords.is_empty()) {
            ([argument], true) => string_value(argument),
            _ => None,
        };
        let Some(path) = path else {
            self.unknown(source_text(node), node);
            return Ok(());
        };
        let relative = if method_name(call) == "require_relative" {
            join_path(&self.dir, &path)
        } else {
            path.clone()
        };
        if self.depth >= MAX_REQUIRE_DEPTH {
            bail!("{path}: required files are nested too deeply (a require cycle?)");
        }
        let mut found = None;
        for candidate in [relative.clone(), format!("{relative}.rb")] {
            if let Some(source) = (self.load)(&candidate)? {
                found = Some((candidate, source));
                break;
            }
        }
        let Some((file, source)) = found else {
            self.unknown(source_text(node), node);
            return Ok(());
        };

        let line = self.line(node);
        let saved_dir = std::mem::replace(&mut self.dir, parent_dir(&file));
        let saved_line = self.line_override.replace(line);
        self.depth += 1;
        let result = self
            .read_source(&source)
            .with_context(|| format!("cannot parse {file} (required at line {line})"));
        self.depth -= 1;
        self.dir = saved_dir;
        self.line_override = saved_line;
        result
    }

    fn read_create_table(&mut self, call: &CallNode<'_>) -> Option<()> {
        let (positional, keywords) = arguments(call)?;
        let name = string_value(positional.first()?)?;
        // Ridgepole rejects a table defined twice, so the second one can't be read
        if self.schema.tables.contains_key(&name) {
            return None;
        }
        // A block whose body isn't plain statements (e.g. with `rescue`) can't be read
        let statements = match call.block() {
            Some(_) => block_statements(call)?,
            None => Vec::new(),
        };
        let mut table = Table {
            name: name.clone(),
            renamed_from: keyword_string(&keywords, "renamed_from")?,
            options: table_options(&keywords),
            columns: Vec::new(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            check_constraints: Vec::new(),
            line: self.line(&call.as_node()),
        };

        for statement in statements {
            if self.read_table_statement(&statement, &mut table).is_none() {
                self.unknown(format!("{name}: {}", source_text(&statement)), &statement);
            }
        }
        self.schema.tables.insert(name, table);
        Some(())
    }

    /// Reads one statement inside a `create_table` block (such as `t.string "name"`).
    /// Follows `Ridgepole::DSLParser::TableDefinition` in Ridgepole 3.2.
    fn read_table_statement(&self, node: &Node<'_>, table: &mut Table) -> Option<()> {
        let call = node.as_call_node()?;
        call.receiver()?;
        let method = method_name(&call);
        let (positional, keywords) = arguments(&call)?;
        let line = self.line(node);

        match method.as_str() {
            "index" => {
                let columns = string_list(positional.first()?)?;
                table.indexes.push(index_from(columns, &keywords, line)?);
            }
            "timestamps" => {
                if !positional.is_empty() {
                    return None;
                }
                // Ridgepole (and Rails migrations) default timestamps to NOT NULL
                let explicit_null = keywords.contains_key("null");
                for name in ["created_at", "updated_at"] {
                    // Precision 6 by default since ActiveRecord 6.0, before plain datetime columns
                    let mut column =
                        column_from(name, "datetime", &keywords, &["index"], line, "6")?;
                    if !explicit_null {
                        column.options.insert("null".into(), "false".into());
                    }
                    push_column(table, column, keywords.get("index"), line)?;
                }
            }
            "references" | "belongs_to" => read_references(
                &positional,
                &keywords,
                table,
                line,
                self.datetime_precision(),
            )?,
            "foreign_key" => {
                if positional.len() != 1 {
                    return None;
                }
                let to_table = string_value(&positional[0])?;
                table
                    .foreign_keys
                    .push(foreign_key_from(to_table, &keywords, line)?);
            }
            "check_constraint" => {
                if positional.len() != 1 {
                    return None;
                }
                let expression = string_value(&positional[0])?;
                table
                    .check_constraints
                    .push(check_constraint_from(expression, &keywords, line)?);
            }
            "column" => {
                if positional.len() != 2 {
                    return None;
                }
                let name = string_value(&positional[0])?;
                let mut type_name = string_value(&positional[1])?;
                // Only Ridgepole's `t.blob` method switches to :binary; `t.column ..., :blob` is a plain blob
                if type_name == "blob" {
                    type_name = COLUMN_BLOB.to_string();
                }
                let column = column_from(
                    &name,
                    &type_name,
                    &keywords,
                    &["index"],
                    line,
                    self.datetime_precision(),
                )?;
                push_column(table, column, keywords.get("index"), line)?;
            }
            // Calls that aren't column types and aren't supported yet
            "remove"
            | "remove_index"
            | "rename"
            | "change"
            | "change_default"
            | "remove_references"
            | "remove_timestamps"
            | "remove_foreign_key"
            | "remove_check_constraint"
            // Ridgepole adds these as constraints (PostgreSQL only), not as columns
            | "unique_constraint"
            | "exclusion_constraint" => return None,
            // Anything else is read as a column type call like `t.string "name"`
            type_name => {
                if positional.is_empty() {
                    return None;
                }
                for argument in &positional {
                    let name = string_value(argument)?;
                    let column = column_from(
                        &name,
                        type_name,
                        &keywords,
                        &["index"],
                        line,
                        self.datetime_precision(),
                    )?;
                    push_column(table, column, keywords.get("index"), line)?;
                }
            }
        }
        Some(())
    }

    fn read_add_index(&mut self, call: &CallNode<'_>) -> Option<()> {
        let (positional, keywords) = arguments(call)?;
        if positional.len() != 2 {
            return None;
        }
        let table_name = string_value(&positional[0])?;
        let columns = string_list(&positional[1])?;
        let index = index_from(columns, &keywords, self.line(&call.as_node()))?;
        // Written before its table, so there is nothing to attach it to; treat it as unparsable
        self.schema.tables.get_mut(&table_name)?.indexes.push(index);
        Some(())
    }

    /// `add_foreign_key "users", "teams", column: "team_id"`.
    fn read_add_foreign_key(&mut self, call: &CallNode<'_>) -> Option<()> {
        let (positional, keywords) = arguments(call)?;
        if positional.len() != 2 {
            return None;
        }
        let table_name = string_value(&positional[0])?;
        let to_table = string_value(&positional[1])?;
        let foreign_key = foreign_key_from(to_table, &keywords, self.line(&call.as_node()))?;
        // Written before its table, so there is nothing to attach it to; treat it as unparsable
        self.schema
            .tables
            .get_mut(&table_name)?
            .foreign_keys
            .push(foreign_key);
        Some(())
    }

    /// `add_check_constraint "users", "age >= 0", name: "age_check"`.
    fn read_add_check_constraint(&mut self, call: &CallNode<'_>) -> Option<()> {
        let (positional, keywords) = arguments(call)?;
        if positional.len() != 2 {
            return None;
        }
        let table_name = string_value(&positional[0])?;
        let expression = string_value(&positional[1])?;
        let check = check_constraint_from(expression, &keywords, self.line(&call.as_node()))?;
        self.schema
            .tables
            .get_mut(&table_name)?
            .check_constraints
            .push(check);
        Some(())
    }
}

/// The ActiveRecord version that dumped a schema.rb, from the receiver of `define`:
/// `ActiveRecord::Schema[7.1]` is 7.1, and `ActiveRecord::Schema` (without the brackets) is before 7.0.
fn schema_rb_version(receiver: &Node<'_>) -> Option<Version> {
    if let Some(index) = receiver.as_call_node()
        && index.name().as_slice() == b"[]"
        && source_text(&index.receiver()?).trim_start_matches("::") == "ActiveRecord::Schema"
    {
        let (positional, _) = split_arguments(&index);
        let [argument] = positional.as_slice() else {
            return None;
        };
        let text = source_text(argument);
        let (major, minor) = text.split_once('.')?;
        return Some(Version::new(
            major.parse().ok()?,
            minor.parse().ok()?,
            u32::MAX,
        ));
    }
    (source_text(receiver).trim_start_matches("::") == "ActiveRecord::Schema")
        .then_some(Version::new(6, u32::MAX, u32::MAX))
}

/// `t.references "user", polymorphic: true, index: { unique: true }, foreign_key: true`, as Ridgepole 3.2 reads it.
fn read_references(
    positional: &[Node<'_>],
    keywords: &BTreeMap<String, Node<'_>>,
    table: &mut Table,
    line: usize,
    datetime_precision: &str,
) -> Option<()> {
    const HANDLED: [&str; 4] = ["polymorphic", "index", "type", "foreign_key"];
    if positional.is_empty() {
        return None;
    }
    let id_type = match keywords.get("type") {
        Some(node) => string_value(node)?,
        None => "bigint".to_string(),
    };
    // The `_type` column gets the polymorphic hash, plus `null:`, `first:` and `after:`
    let polymorphic = match keywords.get("polymorphic") {
        None => None,
        Some(node) => match source_text(node).as_str() {
            "false" | "nil" => None,
            "true" => Some(BTreeMap::new()),
            _ => Some(hash_entries(node)?),
        },
    };
    // `index:` defaults to true for references
    let index = match keywords.get("index") {
        None => Some(BTreeMap::new()),
        Some(node) => index_keywords(node)?,
    };

    // `index:` in the polymorphic hash indexes the `_type` column. Ridgepole's `column` deletes it
    // from the hash, which is shared by all names, so only the first name gets the index
    let mut type_index = polymorphic
        .as_ref()
        .and_then(|polymorphic| polymorphic.get("index"));

    for argument in positional {
        let base = string_value(argument)?;
        let id_column = format!("{base}_id");
        table.columns.push(column_from(
            &id_column,
            &id_type,
            keywords,
            &HANDLED,
            line,
            datetime_precision,
        )?);
        let mut index_columns = vec![id_column.clone()];
        if let Some(polymorphic) = &polymorphic {
            let type_column = format!("{base}_type");
            let mut column = column_from(
                &type_column,
                "string",
                polymorphic,
                &["index"],
                line,
                datetime_precision,
            )?;
            for key in ["first", "after"] {
                if let Some(value) = keywords.get(key) {
                    column.options.insert(key.to_string(), option_value(value));
                }
            }
            typed_option(&mut column.options, "null", keywords.get("null"));
            push_column(table, column, type_index.take(), line)?;
            index_columns.insert(0, type_column);
        }
        if let Some(index) = &index {
            table.indexes.push(index_from(index_columns, index, line)?);
        }
        if let Some(value) = keywords.get("foreign_key") {
            let fk_keywords = match source_text(value).as_str() {
                "false" | "nil" => continue,
                "true" => BTreeMap::new(),
                _ => hash_entries(value)?,
            };
            let to_table = match fk_keywords.get("to_table") {
                Some(node) => string_value(node)?,
                None => pluralize(&base),
            };
            let mut foreign_key = foreign_key_from(to_table, &fk_keywords, line)?;
            foreign_key.options.remove("to_table");
            // Ridgepole sets `column:` only when the name isn't singular; otherwise Rails infers it from to_table
            if singularize(&base) != base {
                foreign_key.columns = Some(vec![id_column.clone()]);
            }
            table.foreign_keys.push(foreign_key);
        }
    }
    Some(())
}

/// Adds a column, and an index on it if `index:` is true or a hash (as Ridgepole's `column` does).
fn push_column(
    table: &mut Table,
    column: Column,
    index: Option<&Node<'_>>,
    line: usize,
) -> Option<()> {
    if let Some(node) = index
        && let Some(keywords) = index_keywords(node)?
    {
        table
            .indexes
            .push(index_from(vec![column.name.clone()], &keywords, line)?);
    }
    table.columns.push(column);
    Some(())
}

/// The value of `index:`: `Some(None)` for no index, `Some(Some(options))` for an index, `None` if unreadable.
fn index_keywords<'pr>(node: &Node<'pr>) -> Option<Option<BTreeMap<String, Node<'pr>>>> {
    match source_text(node).as_str() {
        "true" => Some(Some(BTreeMap::new())),
        "false" | "nil" => Some(None),
        _ => hash_entries(node).map(Some),
    }
}

fn index_from(
    columns: Vec<String>,
    keywords: &BTreeMap<String, Node<'_>>,
    line: usize,
) -> Option<Index> {
    let unique = match keywords.get("unique").map(source_text).as_deref() {
        None | Some("false") | Some("nil") => false,
        Some("true") => true,
        Some(_) => return None,
    };
    Some(Index {
        columns,
        name: keyword_string(keywords, "name")?,
        unique,
        options: other_options(keywords, &["name", "unique"]),
        line,
    })
}

fn foreign_key_from(
    to_table: String,
    keywords: &BTreeMap<String, Node<'_>>,
    line: usize,
) -> Option<ForeignKey> {
    let columns = match keywords.get("column") {
        None => None,
        Some(node) => Some(string_list(node)?),
    };
    Some(ForeignKey {
        to_table,
        columns,
        name: keyword_string(keywords, "name")?,
        options: other_options(keywords, &["column", "name"]),
        line,
    })
}

fn check_constraint_from(
    expression: String,
    keywords: &BTreeMap<String, Node<'_>>,
    line: usize,
) -> Option<CheckConstraint> {
    Some(CheckConstraint {
        expression,
        name: keyword_string(keywords, "name")?,
        options: other_options(keywords, &["name"]),
        line,
    })
}

/// The arguments of a call, or `None` if a keyword argument can't be read (`**splat`, non-literal key).
fn arguments<'pr>(call: &CallNode<'pr>) -> Option<(Vec<Node<'pr>>, BTreeMap<String, Node<'pr>>)> {
    let (positional, keywords) = split_arguments(call);
    (!keywords.contains_key(UNREADABLE_KEYWORD)).then_some((positional, keywords))
}

/// A keyword argument that must be a string or symbol literal: `Some(None)` if absent, `None` if unreadable.
fn keyword_string(keywords: &BTreeMap<String, Node<'_>>, key: &str) -> Option<Option<String>> {
    match keywords.get(key) {
        None => Some(None),
        Some(node) => string_value(node).map(Some),
    }
}

/// Collects keyword arguments other than `skip`, with normalized values.
fn other_options(keywords: &BTreeMap<String, Node<'_>>, skip: &[&str]) -> BTreeMap<String, String> {
    keywords
        .iter()
        .filter(|(key, _)| !skip.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), option_value(value)))
        .collect()
}

/// A string or symbol without quotes, an integer without `_`, and anything else as Ruby source text.
fn option_value(node: &Node<'_>) -> String {
    if let Some(value) = string_value(node) {
        return value;
    }
    if node.as_integer_node().is_some() {
        return source_text(node).replace('_', "");
    }
    source_text(node)
}

fn table_options(keywords: &BTreeMap<String, Node<'_>>) -> BTreeMap<String, String> {
    let mut options = other_options(keywords, &["force", "renamed_from", "if_not_exists"]);
    // bigint is the default primary key type
    if options.get("id").map(String::as_str) == Some("bigint") {
        options.remove("id");
    }
    options
}

/// `(alias, type, default options)`.
type AliasType = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

/// Ridgepole's MySQL type aliases.
const ALIAS_TYPES: &[AliasType] = &[
    ("tinyblob", "blob", &[("limit", "255")]),
    ("mediumblob", "binary", &[("limit", "16777215")]),
    ("longblob", "binary", &[("limit", "4294967295")]),
    ("tinytext", "text", &[("limit", "255")]),
    ("mediumtext", "text", &[("limit", "16777215")]),
    ("longtext", "text", &[("limit", "4294967295")]),
    ("unsigned_integer", "integer", &[("unsigned", "true")]),
    ("unsigned_bigint", "bigint", &[("unsigned", "true")]),
    (
        "unsigned_float",
        "float",
        &[("limit", "24"), ("unsigned", "true")],
    ),
    (
        "unsigned_decimal",
        "decimal",
        &[("precision", "10"), ("unsigned", "true")],
    ),
];

/// Builds a column from its keyword arguments, except those in `skip`.
/// `datetime_precision` is the precision of a `datetime` without `precision:`.
/// `None` if a value it interprets can't be read.
fn column_from(
    name: &str,
    type_name: &str,
    keywords: &BTreeMap<String, Node<'_>>,
    skip: &[&str],
    line: usize,
    datetime_precision: &str,
) -> Option<Column> {
    let renamed_from = keyword_string(keywords, "renamed_from")?;
    let default_function = match keywords.get("default") {
        Some(node) if node.as_lambda_node().is_some() => Some(lambda_string(node)?),
        _ => None,
    };

    let mut skipped = skip.to_vec();
    skipped.push("renamed_from");
    let mut options = other_options(keywords, &skipped);
    for key in ["null", "default", "stored"] {
        typed_option(&mut options, key, keywords.get(key));
    }
    let mut type_name = type_name.to_string();
    if let Some((_, base, defaults)) = ALIAS_TYPES.iter().find(|(alias, _, _)| *alias == type_name)
    {
        type_name = (*base).to_string();
        for (key, value) in *defaults {
            options
                .entry((*key).to_string())
                .or_insert_with(|| (*value).to_string());
        }
    }
    // Ridgepole's `t.blob` defaults to limit 65535 and becomes :binary above 255 bytes
    if type_name == COLUMN_BLOB {
        type_name = "blob".into();
    } else if type_name == "blob" {
        let limit = options
            .entry("limit".into())
            .or_insert_with(|| "65535".into())
            .parse::<u64>()
            .ok();
        if limit.is_some_and(|limit| limit > 0xff) {
            type_name = "binary".into();
        }
    }
    if type_name == "virtual"
        && let Some(expression) = options.get("as").cloned()
    {
        options.insert("as".into(), sql::canonical(&expression));
    }
    let sql_type = sql_type(&type_name, &mut options);
    normalize_precision(&sql_type, &mut options, datetime_precision);
    Some(Column {
        name: name.to_string(),
        type_name,
        sql_type,
        options,
        renamed_from,
        default_function,
        line,
    })
}

/// `t.column "x", :blob`, which (unlike Ridgepole's `t.blob`) stays a blob whatever its limit.
const COLUMN_BLOB: &str = "blob (t.column)";

/// Reads `null:`, `default:` and `stored:` by their Ruby value, not by their text:
/// only `null: false` adds NOT NULL (`null: "false"` doesn't), only `default: nil` means no default,
/// and `null: true` / `stored: false` are the defaults.
fn typed_option(options: &mut BTreeMap<String, String>, key: &str, node: Option<&Node<'_>>) {
    let Some(node) = node else {
        return;
    };
    let is_false = node.as_false_node().is_some();
    let is_true = node.as_true_node().is_some();
    let is_nil = node.as_nil_node().is_some();
    let dropped = match key {
        "null" => is_true || is_nil,
        "default" => is_nil,
        "stored" => is_false || is_nil,
        _ => false,
    };
    if dropped {
        options.remove(key);
    } else if key == "null" && is_false {
        options.insert(key.into(), "false".into());
    } else {
        // Kept as source text, so `"false"` (a string) differs from `false`
        options.insert(key.into(), source_text(node));
    }
}

/// Writes precision and scale the same way whether they are given or left to the default:
/// MySQL's `decimal` is `decimal(10,0)`, ActiveRecord 7+ creates `datetime` with precision 6
/// (and dumps precision 0 as `precision: nil`) while earlier versions use `datetime_precision` 0,
/// and `time` defaults to precision 0. A `datetime` with precision 6 is written without `precision`.
fn normalize_precision(
    sql_type: &str,
    options: &mut BTreeMap<String, String>,
    datetime_precision: &str,
) {
    let precision = options
        .get("precision")
        .cloned()
        .or_else(|| (sql_type == "datetime").then(|| datetime_precision.to_string()));
    match sql_type {
        "decimal" => {
            if precision.is_none() {
                options.insert("precision".into(), "10".into());
            }
            if matches!(options.get("scale").map(String::as_str), None | Some("nil")) {
                options.insert("scale".into(), "0".into());
            }
        }
        "datetime" => match precision.as_deref() {
            Some("6") => {
                options.remove("precision");
            }
            Some("nil") => {
                options.insert("precision".into(), "0".into());
            }
            Some(value) => {
                options.insert("precision".into(), value.to_string());
            }
            None => {}
        },
        "time" => {
            if matches!(precision.as_deref(), Some("0" | "nil")) {
                options.remove("precision");
            }
        }
        _ => {}
    }
}

/// The MySQL type for a Rails type, following `type_to_sql` in ActiveRecord 8.1's MySQL adapter.
/// Removes `limit:` and `size:` from `options` when they are folded into the type.
fn sql_type(type_name: &str, options: &mut BTreeMap<String, String>) -> String {
    let limit = options
        .get("limit")
        .and_then(|limit| limit.parse::<u64>().ok());
    let has_limit = options.contains_key("limit");
    // A limit that isn't an integer literal stays an option, and the type is kept as written
    if has_limit && limit.is_none() {
        return type_name.to_string();
    }
    let size = options.get("size").cloned();
    let sized = |base: &str, options: &mut BTreeMap<String, String>| -> Option<String> {
        let size = match (&size, limit) {
            (Some(size), _) => match size.as_str() {
                "tiny" | "medium" | "long" => size.clone(),
                _ => return None,
            },
            (None, Some(0..=0xff)) => "tiny".into(),
            (None, None | Some(0x100..=0xffff)) => String::new(),
            (None, Some(0x10000..=0xffffff)) => "medium".into(),
            (None, Some(0x1000000..=0xffffffff)) => "long".into(),
            (None, Some(_)) => return None,
        };
        options.remove("limit");
        options.remove("size");
        Some(format!("{size}{base}"))
    };
    let typed = match type_name {
        "integer" => {
            let sql = match limit {
                Some(1) => "tinyint",
                Some(2) => "smallint",
                Some(3) => "mediumint",
                None | Some(4) => "int",
                Some(5..=8) => "bigint",
                Some(_) => return type_name.to_string(),
            };
            options.remove("limit");
            Some(sql.to_string())
        }
        "bigint" => {
            options.remove("limit");
            Some("bigint".into())
        }
        "string" => {
            options.remove("limit");
            Some(format!("varchar({})", limit.unwrap_or(255)))
        }
        "text" => sized("text", options),
        "blob" => sized("blob", options),
        "binary" => match limit {
            // As in ActiveRecord, a limit up to 4095 means varbinary even when size: is also given
            Some(limit @ 0..=0xfff) => {
                options.remove("limit");
                options.remove("size");
                Some(format!("varbinary({limit})"))
            }
            _ => sized("blob", options),
        },
        "float" => {
            let sql = match limit {
                None | Some(0..=24) => "float",
                Some(25..=53) => "double",
                Some(_) => return type_name.to_string(),
            };
            options.remove("limit");
            Some(sql.to_string())
        }
        "boolean" => Some("tinyint(1)".into()),
        _ => None,
    };
    typed.unwrap_or_else(|| type_name.to_string())
}

/// Joins a `/`-separated relative path to a directory, resolving `.` and `..`.
pub fn join_path(dir: &str, path: &str) -> String {
    if dir.is_empty() || path.starts_with('/') {
        return path.to_string();
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "." | "" => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

fn parent_dir(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tables_columns_and_indexes() {
        let schema = parse(
            r#"
create_table "users", force: :cascade do |t|
  t.string "name", null: false
  t.string "email", limit: 191
  t.integer "age"
  t.timestamps
  t.index ["email"], name: "index_users_on_email", unique: true
end
"#,
        )
        .unwrap();

        let users = &schema.tables["users"];
        let names: Vec<_> = users.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["name", "email", "age", "created_at", "updated_at"]);

        let name = users.column("name").unwrap();
        assert_eq!(name.type_name, "string");
        assert_eq!(name.sql_type, "varchar(255)");
        assert!(!name.nullable());
        assert_eq!(name.line, 3);
        assert_eq!(users.column("email").unwrap().sql_type, "varchar(191)");
        assert!(users.column("age").unwrap().nullable());
        // Ridgepole's timestamps are NOT NULL by default
        assert!(!users.column("created_at").unwrap().nullable());

        assert_eq!(users.indexes.len(), 1);
        let index = &users.indexes[0];
        assert_eq!(index.columns, ["email"]);
        assert_eq!(index.name.as_deref(), Some("index_users_on_email"));
        assert!(index.unique);
        assert!(schema.unknowns.is_empty());
    }

    #[test]
    fn normalizes_column_types_like_rails_and_ridgepole() {
        let schema = parse(
            r#"
create_table "t" do |t|
  t.integer "i4", limit: 4
  t.integer "i8", limit: 8
  t.bigint "b8", limit: 8
  t.integer "i1", limit: 1
  t.text "long1", size: :long
  t.text "long2", limit: 4294967295
  t.longtext "long3"
  t.text "plain"
  t.binary "vb", limit: 16
  t.mediumblob "mb"
  t.binary "mb2", size: :medium
  t.float "d", limit: 53
  t.unsigned_bigint "ub"
  t.string "s255", limit: 255
end
"#,
        )
        .unwrap();
        let t = &schema.tables["t"];
        let sql = |name: &str| t.column(name).unwrap().sql_type.clone();
        assert_eq!(sql("i4"), "int");
        assert_eq!(sql("i8"), "bigint");
        assert_eq!(sql("b8"), "bigint");
        assert_eq!(sql("i1"), "tinyint");
        assert_eq!(sql("long1"), "longtext");
        assert_eq!(sql("long2"), "longtext");
        assert_eq!(sql("long3"), "longtext");
        assert_eq!(sql("plain"), "text");
        assert_eq!(sql("vb"), "varbinary(16)");
        assert_eq!(sql("mb"), "mediumblob");
        assert_eq!(sql("mb2"), "mediumblob");
        assert_eq!(sql("d"), "double");
        assert_eq!(sql("ub"), "bigint");
        assert_eq!(t.column("ub").unwrap().option("unsigned"), Some("true"));
        assert_eq!(sql("s255"), "varchar(255)");
        assert!(t.columns.iter().all(|c| !c.options.contains_key("limit")));
    }

    #[test]
    fn reads_schema_rb_define_block_and_add_index() {
        let schema = parse(
            r#"
ActiveRecord::Schema[7.1].define(version: 2026_11_11_000000) do
  create_table :posts do |t|
    t.references :user, null: false
    t.text :body
  end
  add_index :posts, :body, name: "index_posts_on_body"
end
"#,
        )
        .unwrap();

        let posts = &schema.tables["posts"];
        assert_eq!(posts.column("user_id").unwrap().type_name, "bigint");
        assert_eq!(
            posts.indexes.iter().map(Index::key).collect::<Vec<_>>(),
            ["user_id", "index_posts_on_body"]
        );
    }

    #[test]
    fn reads_index_hashes_on_columns_and_references() {
        let schema = parse(
            r#"
create_table "users" do |t|
  t.string "email", index: { name: "idx_email", unique: true }
  t.string "code", index: {unique:true}
  t.string "plain", index: false
  t.references "team", index: { unique: true }
  t.references "owner", index: false
end
"#,
        )
        .unwrap();
        let indexes: Vec<_> = schema.tables["users"]
            .indexes
            .iter()
            .map(|i| (i.key(), i.unique))
            .collect();
        assert_eq!(
            indexes,
            [
                ("idx_email".to_string(), true),
                ("code".to_string(), true),
                ("team_id".to_string(), true),
            ]
        );
        assert!(schema.unknowns.is_empty(), "{:?}", schema.unknowns);
    }

    #[test]
    fn reads_an_index_in_the_polymorphic_hash_like_ridgepole() {
        let schema = parse(
            r#"
create_table "comments" do |t|
  t.references "item", polymorphic: { index: true, limit: 50 }, index: false
  t.references "a", "b", polymorphic: { index: { name: "idx_type" } }, index: false
end
"#,
        )
        .unwrap();
        let comments = &schema.tables["comments"];
        let item_type = comments.column("item_type").unwrap();
        assert_eq!(item_type.sql_type, "varchar(50)");
        assert_eq!(item_type.option("index"), None);
        // Ridgepole's `column` deletes `index:` from the shared hash, so only the first name gets the index
        let indexes: Vec<_> = comments.indexes.iter().map(Index::key).collect();
        assert_eq!(indexes, ["item_type", "idx_type"]);
        assert_eq!(comments.column("b_type").unwrap().option("index"), None);
        assert!(schema.unknowns.is_empty(), "{:?}", schema.unknowns);
    }

    #[test]
    fn unique_and_exclusion_constraints_are_not_columns() {
        let schema = parse(
            r#"
create_table "users" do |t|
  t.string "email"
  t.unique_constraint "email"
  t.exclusion_constraint "tsrange(starts_at, ends_at) WITH &&", using: :gist
end
"#,
        )
        .unwrap();
        let names: Vec<_> = schema.tables["users"]
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["email"]);
        assert_eq!(schema.unknowns.len(), 2, "{:?}", schema.unknowns);
    }

    #[test]
    fn reads_foreign_keys_like_ridgepole() {
        let schema = parse(
            r#"
create_table "teams" do |t|
end

create_table "users" do |t|
  t.references "group", foreign_key: true
  t.references "owner", foreign_key: { to_table: "accounts", on_delete: :cascade }
  t.references "plain"
  t.foreign_key "companies", column: "company_id"
end

add_foreign_key "users", "teams", column: "team_id", name: "fk_users_teams"
add_foreign_key "teams", "orgs", column: ["org_id", "region_id"]
"#,
        )
        .unwrap();

        let users = &schema.tables["users"];
        let keys: Vec<_> = users
            .foreign_keys
            .iter()
            .map(|fk| (fk.effective_columns().join(","), fk.to_table.as_str()))
            .collect();
        // Ridgepole doesn't pass `column:` for a singular name, so Rails infers it from to_table
        assert_eq!(
            keys,
            [
                ("group_id".to_string(), "groups"),
                ("account_id".to_string(), "accounts"),
                ("company_id".to_string(), "companies"),
                ("team_id".to_string(), "teams"),
            ]
        );
        assert_eq!(
            users.foreign_keys[1]
                .options
                .get("on_delete")
                .map(String::as_str),
            Some("cascade")
        );
        // Foreign keys aren't kept as column options (otherwise adding or removing one would look like a column change)
        assert_eq!(
            users.column("group_id").unwrap().option("foreign_key"),
            None
        );
        assert_eq!(
            schema.tables["teams"].foreign_keys[0].effective_columns(),
            ["org_id", "region_id"]
        );
        assert!(schema.unknowns.is_empty(), "{:?}", schema.unknowns);
    }

    #[test]
    fn reads_check_constraints() {
        let schema = parse(
            r#"
create_table "users" do |t|
  t.integer "age"
  t.check_constraint "age >= 0", name: "age_check"
end

add_check_constraint "users", "age < 200"
"#,
        )
        .unwrap();

        let checks: Vec<_> = schema.tables["users"]
            .check_constraints
            .iter()
            .map(|check| (check.key(), check.expression.as_str()))
            .collect();
        assert_eq!(
            checks,
            [
                ("age_check".to_string(), "age >= 0"),
                ("age < 200".to_string(), "age < 200"),
            ]
        );
        assert!(schema.unknowns.is_empty(), "{:?}", schema.unknowns);
    }

    #[test]
    fn reads_table_options() {
        let schema = parse(
            r#"
create_table "a", id: :bigint, force: :cascade do |t|
end
create_table "b", id: :integer, charset: "utf8mb4", collation: "utf8mb4_bin", comment: "x" do |t|
end
"#,
        )
        .unwrap();
        assert!(schema.tables["a"].options.is_empty());
        let b = &schema.tables["b"];
        assert_eq!(b.option("id"), Some("integer"));
        assert_eq!(b.option("charset"), Some("utf8mb4"));
        assert_eq!(b.option("comment"), Some("x"));
    }

    #[test]
    fn statements_with_unreadable_values_are_unknown() {
        let schema = parse(
            r#"
create_table "users" do |t|
  t.string "a", index: { name: NAME }
  t.index ["b"], name: index_name
  t.index ["c"], unique: UNIQUE
  t.string "d", renamed_from: OLD
end
add_foreign_key "users", "teams", column: COLUMN
create_table "users" do |t|
end
create_table "posts" do |t|
  t.string "title"
rescue
end
"#,
        )
        .unwrap();
        assert_eq!(schema.unknowns.len(), 7, "{:?}", schema.unknowns);
        assert!(!schema.tables.contains_key("posts"));
    }

    #[test]
    fn default_names_match_no_name() {
        let index = |name: Option<&str>, columns: &[&str]| Index {
            columns: columns.iter().map(|c| (*c).to_string()).collect(),
            name: name.map(String::from),
            unique: false,
            options: BTreeMap::new(),
            line: 1,
        };
        let newest = Version::NEWEST;
        assert_eq!(
            index(Some("index_users_on_team_id"), &["team_id"]).match_key(&["users"], newest),
            index(None, &["team_id"]).match_key(&["users"], newest)
        );
        // Rails 7.1+ shortens long names with a hash (checked against ActiveRecord 8.1.4.1);
        // 7.0 keeps the long name (checked against ActiveRecord 7.0.8.7)
        let columns = ["organization_id".into(), "billing_period_start".into()];
        assert_eq!(
            rails_index_name("subscription_payments", &columns, newest),
            "idx_on_organization_id_billing_period_start_260c7619a5"
        );
        assert_eq!(
            rails_index_name("subscription_payments", &columns, Version::new(7, 1, 0)),
            "idx_on_organization_id_billing_period_start_260c7619a5"
        );
        assert_eq!(
            rails_index_name("subscription_payments", &columns, Version::new(7, 0, 8)),
            "index_subscription_payments_on_organization_id_and_billing_period_start"
        );
    }

    /// Checked against ActiveRecord 6.1.7.10 and 7.0.8.7 (`new_column_definition`, `timestamps`).
    #[test]
    fn reads_datetime_precision_by_the_activerecord_version() {
        let body = "  create_table \"t\" do |t|\n    t.datetime \"a\"\n    t.datetime \"b\", precision: 6\n    t.timestamps\n  end\n";
        let read = |header: &str, configured: Version| {
            let schema =
                parse_with(&format!("{header}\n{body}end\n"), &|_| Ok(None), configured).unwrap();
            let t = &schema.tables["t"];
            let precision = |name: &str| {
                t.column(name)
                    .unwrap()
                    .option("precision")
                    .map(String::from)
            };
            (
                schema.activerecord,
                precision("a"),
                precision("b"),
                precision("created_at"),
            )
        };
        // schema.rb from ActiveRecord 6.x: a datetime without precision is datetime(0)
        let (version, a, b, created_at) = read(
            "ActiveRecord::Schema.define(version: 2020_01_01_000000) do",
            Version::NEWEST,
        );
        assert!(!version.at_least(7, 0, 0));
        assert_eq!(a.as_deref(), Some("0"));
        assert_eq!(b, None);
        assert_eq!(created_at, None);
        // The version in schema.rb wins over the configured one
        let (version, a, _, _) = read(
            "ActiveRecord::Schema[7.1].define(version: 2026_01_01_000000) do",
            Version::new(7, 0, 0),
        );
        assert!(version.at_least(7, 1, 0) && !version.at_least(7, 2, 0));
        assert_eq!(a, None);
    }

    #[test]
    fn reads_required_files() {
        let files: BTreeMap<&str, &str> = [
            ("schemata/users.schema", "create_table \"users\" do |t|\n  t.string \"name\"\nend\nrequire_relative \"posts\"\n"),
            ("schemata/posts.rb", "create_table \"posts\" do |t|\nend\n"),
        ]
        .into();
        let load = |path: &str| Ok(files.get(path).map(|s| (*s).to_string()));
        let schema = parse_with(
            "require \"schemata/users.schema\"\nadd_index \"users\", [\"name\"]\nrequire \"json\"\n",
            &load,
            Version::NEWEST,
        )
        .unwrap();
        assert_eq!(schema.tables.keys().collect::<Vec<_>>(), ["posts", "users"]);
        // Reported at the require line of the main file
        assert_eq!(schema.tables["users"].column("name").unwrap().line, 1);
        assert_eq!(schema.tables["users"].indexes.len(), 1);
        // A library, not a file
        assert_eq!(schema.unknowns.len(), 1);
        assert_eq!(schema.unknowns[0].text, "require \"json\"");
    }

    #[test]
    fn foreign_keys_before_their_table_are_unknown() {
        let schema = parse("add_foreign_key \"users\", \"teams\"\n").unwrap();
        assert_eq!(schema.unknowns.len(), 1);
    }

    #[test]
    fn reads_renamed_from() {
        let schema = parse(
            r#"
create_table "members", renamed_from: "users" do |t|
  t.string "nickname", renamed_from: "nick"
end
"#,
        )
        .unwrap();

        let members = &schema.tables["members"];
        assert_eq!(members.renamed_from.as_deref(), Some("users"));
        let nickname = members.column("nickname").unwrap();
        assert_eq!(nickname.renamed_from.as_deref(), Some("nick"));
        assert!(!nickname.options.contains_key("renamed_from"));
    }

    #[test]
    fn keeps_what_it_cannot_read_as_unknowns() {
        let schema = parse(
            r#"
require "other_schemafile"
create_table "users" do |t|
  t.remove "age"
end
"#,
        )
        .unwrap();

        let texts: Vec<_> = schema.unknowns.iter().map(|u| u.text.as_str()).collect();
        assert_eq!(
            texts,
            [r#"require "other_schemafile""#, r#"users: t.remove "age""#]
        );
        assert_eq!(schema.unknowns[0].line, 2);
    }

    #[test]
    fn rejects_invalid_ruby() {
        let error = parse("create_table \"users\" do |t|\n").unwrap_err();
        assert!(error.to_string().contains("not valid Ruby"), "{error}");
    }

    #[test]
    fn statements_with_splats_or_computed_keys_are_unknown() {
        let schema = parse(
            r#"
create_table "users" do |t|
  t.string "a", **NN
  t.string "b", KEY => false
  t.string "c", **{ limit: 10 }
end
"#,
        )
        .unwrap();
        assert_eq!(schema.unknowns.len(), 3, "{:?}", schema.unknowns);
        assert!(schema.tables["users"].columns.is_empty());
    }

    #[test]
    fn reads_null_and_default_by_their_ruby_value() {
        let schema = parse(
            r#"
create_table "t" do |t|
  t.string "a", null: false
  t.string "b", null: "false"
  t.string "c", null: true
  t.string "d", default: nil
  t.string "e", default: "nil"
end
"#,
        )
        .unwrap();
        let t = &schema.tables["t"];
        assert!(!t.column("a").unwrap().nullable());
        // Rails adds NOT NULL only for `false`
        assert!(t.column("b").unwrap().nullable());
        assert!(t.column("c").unwrap().nullable());
        assert_eq!(t.column("d").unwrap().option("default"), None);
        assert_eq!(t.column("e").unwrap().option("default"), Some("\"nil\""));
    }

    #[test]
    fn reads_binary_and_blob_like_activerecord() {
        let schema = parse(
            r#"
create_table "t" do |t|
  t.binary "a", limit: 16, size: :long
  t.column "b", :blob, limit: 1000
  t.blob "c", limit: 1000
  t.decimal "d"
  t.decimal "e", precision: 10, scale: 0
  t.datetime "f", precision: 6
  t.datetime "g"
  t.datetime "h", precision: nil
  t.time "i", precision: 0
end
"#,
        )
        .unwrap();
        let t = &schema.tables["t"];
        let column = |name: &str| t.column(name).unwrap();
        // A limit up to 4095 wins over size:
        assert_eq!(column("a").sql_type, "varbinary(16)");
        // Only Ridgepole's t.blob switches to :binary
        assert_eq!(column("b").sql_type, "blob");
        assert_eq!(column("c").sql_type, "varbinary(1000)");
        // Defaults are written the same way as explicit values
        assert_eq!(column("d").options, column("e").options);
        assert_eq!(column("f").options, column("g").options);
        assert_eq!(column("h").option("precision"), Some("0"));
        assert_eq!(column("i").option("precision"), None);
    }
}
