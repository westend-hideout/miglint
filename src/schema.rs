//! スキーマのファイル(Ridgepole の Schemafile や Rails の schema.rb)を読み、
//! テーブル・カラム・インデックスの形にする。
//!
//! Ruby として実行はせず、Prism で構文木にして、決まった形の呼び出しだけを読む。
//! 読めなかった文は `Schema::unknowns` に集め、黙って捨てない。

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use ruby_prism::{CallNode, Node};

use crate::models::pluralize;
use crate::ruby::{
    block_statements, hash_entries, lambda_string, line_of, method_name, source_text,
    split_arguments, string_list, string_value,
};

/// スキーマのファイル 1 つ分の中身。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Schema {
    pub tables: BTreeMap<String, Table>,
    /// 解釈できなかった文。中身の文字列で差分を取り、変わっていれば「判定できない」と報告する。
    pub unknowns: Vec<Unknown>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    /// Ridgepole の `renamed_from:`。
    pub renamed_from: Option<String>,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// `t.string` なら `string`。
    pub type_name: String,
    /// `null: false` なら `"null" => "false"`。値は Ruby のソースの文字列のまま持つ。
    pub options: BTreeMap<String, String>,
    /// Ridgepole の `renamed_from:`。
    pub renamed_from: Option<String>,
    /// `default: -> { "(now())" }` の中身(`(now())`)。Rails はこれをそのまま SQL の `DEFAULT` に書く。
    pub default_function: Option<String>,
    pub line: usize,
}

impl Column {
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }

    /// `null: false` が付いていなければ NULL を許す(Rails と同じ既定)。
    pub fn nullable(&self) -> bool {
        self.option("null") != Some("false")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub columns: Vec<String>,
    pub name: Option<String>,
    pub unique: bool,
    pub line: usize,
}

impl Index {
    /// 前後のスキーマで同じインデックスかを見分けるための鍵。名前があれば名前、なければカラムの並び。
    pub fn key(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.columns.join(","))
    }
}

/// 外部キー。`t.references ..., foreign_key: true`、`t.foreign_key`、`add_foreign_key` から読む。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    /// 参照先のテーブル。
    pub to_table: String,
    /// 参照元のカラム。`add_foreign_key` で `column:` を省くと、Rails が参照先から推測するので `None`。
    pub column: Option<String>,
    pub name: Option<String>,
    /// `on_delete: :cascade` など、ほかの指定。値は Ruby のソースの文字列のまま持つ。
    pub options: BTreeMap<String, String>,
    pub line: usize,
}

impl ForeignKey {
    /// 前後のスキーマで同じ外部キーかを見分けるための鍵。名前、なければカラム、なければ参照先のテーブル。
    pub fn key(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.column.clone())
            .unwrap_or_else(|| self.to_table.clone())
    }
}

/// CHECK 制約。`t.check_constraint` と `add_check_constraint` から読む。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckConstraint {
    pub expression: String,
    pub name: Option<String>,
    pub options: BTreeMap<String, String>,
    pub line: usize,
}

impl CheckConstraint {
    /// 前後のスキーマで同じ制約かを見分けるための鍵。名前、なければ式。
    pub fn key(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.expression.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    /// 文のソース。テーブルの中の文なら `users: t.check_constraint ...` のようにテーブル名を前に付ける。
    pub text: String,
    pub line: usize,
}

/// スキーマのファイルの中身を読む。
pub fn parse(source: &str) -> Result<Schema> {
    let result = ruby_prism::parse(source.as_bytes());
    if let Some(error) = result.errors().next() {
        bail!(
            "line {}: not valid Ruby: {}",
            error.location().start_line(),
            String::from_utf8_lossy(error.message())
        );
    }

    let mut schema = Schema::default();
    let root = result.node();
    let Some(program) = root.as_program_node() else {
        bail!("unexpected Ruby syntax tree");
    };
    for statement in program.statements().body().iter() {
        read_top_level(&statement, &mut schema);
    }
    Ok(schema)
}

fn read_top_level(node: &Node<'_>, schema: &mut Schema) {
    let read = node
        .as_call_node()
        .and_then(|call| match method_name(&call).as_str() {
            "create_table" => read_create_table(&call, schema),
            "add_index" => read_add_index(&call, schema),
            "add_foreign_key" => read_add_foreign_key(&call, schema),
            "add_check_constraint" => read_add_check_constraint(&call, schema),
            // schema.rb の `ActiveRecord::Schema[7.1].define(version: ...) do ... end`
            "define" => {
                for statement in block_statements(&call)? {
                    read_top_level(&statement, schema);
                }
                Some(())
            }
            _ => None,
        });
    if read.is_none() {
        schema.unknowns.push(Unknown {
            text: source_text(node),
            line: line_of(node),
        });
    }
}

fn read_create_table(call: &CallNode<'_>, schema: &mut Schema) -> Option<()> {
    let (positional, keywords) = split_arguments(call);
    let name = string_value(positional.first()?)?;
    let mut table = Table {
        name: name.clone(),
        renamed_from: keywords.get("renamed_from").and_then(string_value),
        columns: Vec::new(),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        check_constraints: Vec::new(),
        line: line_of(&call.as_node()),
    };

    for statement in block_statements(call).unwrap_or_default() {
        if read_table_statement(&statement, &mut table).is_none() {
            schema.unknowns.push(Unknown {
                text: format!("{name}: {}", source_text(&statement)),
                line: line_of(&statement),
            });
        }
    }
    schema.tables.insert(name, table);
    Some(())
}

/// `create_table` のブロックの中の 1 文(`t.string "name"` など)を読む。
fn read_table_statement(node: &Node<'_>, table: &mut Table) -> Option<()> {
    let call = node.as_call_node()?;
    call.receiver()?;
    let method = method_name(&call);
    let (positional, keywords) = split_arguments(&call);
    let line = line_of(node);

    match method.as_str() {
        "index" => {
            let columns = string_list(positional.first()?)?;
            table.indexes.push(index_from(columns, &keywords, line));
        }
        "timestamps" => {
            for name in ["created_at", "updated_at"] {
                table
                    .columns
                    .push(column_from(name, "datetime", &keywords, line));
            }
        }
        "references" | "belongs_to" => {
            for argument in &positional {
                let base = string_value(argument)?;
                let id_type = keywords
                    .get("type")
                    .and_then(string_value)
                    .unwrap_or_else(|| "bigint".to_string());
                let id_column = format!("{base}_id");
                table
                    .columns
                    .push(column_from(&id_column, &id_type, &keywords, line));
                let mut index_columns = vec![id_column.clone()];
                if keywords.get("polymorphic").map(source_text).as_deref() == Some("true") {
                    let type_column = format!("{base}_type");
                    table
                        .columns
                        .push(column_from(&type_column, "string", &keywords, line));
                    index_columns.insert(0, type_column);
                }
                if keywords.get("index").map(source_text).as_deref() != Some("false") {
                    table.indexes.push(Index {
                        columns: index_columns,
                        name: None,
                        unique: false,
                        line,
                    });
                }
                if let Some(value) = keywords.get("foreign_key")
                    && let Some(foreign_key) =
                        references_foreign_key(&base, &id_column, value, line)?
                {
                    table.foreign_keys.push(foreign_key);
                }
            }
        }
        "foreign_key" => {
            let to_table = string_value(positional.first()?)?;
            table
                .foreign_keys
                .push(foreign_key_from(to_table, &keywords, line));
        }
        "check_constraint" => {
            let expression = string_value(positional.first()?)?;
            table
                .check_constraints
                .push(check_constraint_from(expression, &keywords, line));
        }
        "column" => {
            let name = string_value(positional.first()?)?;
            let type_name = string_value(positional.get(1)?)?;
            push_column(
                table,
                column_from(&name, &type_name, &keywords, line),
                &keywords,
            );
        }
        // カラムの型ではない、まだ読まない呼び出し
        "remove" | "remove_index" | "rename" | "change" => {
            return None;
        }
        // それ以外は `t.string "name"` のような型名の呼び出しとして読む
        type_name => {
            if positional.is_empty() {
                return None;
            }
            for argument in &positional {
                let name = string_value(argument)?;
                push_column(
                    table,
                    column_from(&name, type_name, &keywords, line),
                    &keywords,
                );
            }
        }
    }
    Some(())
}

/// カラムを足す。`index: true` が付いていればインデックスも足す。
fn push_column(table: &mut Table, column: Column, keywords: &BTreeMap<String, Node<'_>>) {
    let line = column.line;
    match keywords.get("index").map(source_text).as_deref() {
        Some("true") => table.indexes.push(Index {
            columns: vec![column.name.clone()],
            name: None,
            unique: false,
            line,
        }),
        Some(text) if text.contains("unique: true") => {
            table.indexes.push(Index {
                columns: vec![column.name.clone()],
                name: None,
                unique: true,
                line,
            });
        }
        _ => {}
    }
    table.columns.push(column);
}

fn read_add_index(call: &CallNode<'_>, schema: &mut Schema) -> Option<()> {
    let (positional, keywords) = split_arguments(call);
    let table_name = string_value(positional.first()?)?;
    let columns = string_list(positional.get(1)?)?;
    let index = index_from(columns, &keywords, line_of(&call.as_node()));
    // テーブルより前に書かれていると付け先がないので、読めなかったものとして扱う
    schema.tables.get_mut(&table_name)?.indexes.push(index);
    Some(())
}

/// `add_foreign_key "users", "teams", column: "team_id"`。
fn read_add_foreign_key(call: &CallNode<'_>, schema: &mut Schema) -> Option<()> {
    let (positional, keywords) = split_arguments(call);
    let table_name = string_value(positional.first()?)?;
    let to_table = string_value(positional.get(1)?)?;
    let foreign_key = foreign_key_from(to_table, &keywords, line_of(&call.as_node()));
    // テーブルより前に書かれていると付け先がないので、読めなかったものとして扱う
    schema
        .tables
        .get_mut(&table_name)?
        .foreign_keys
        .push(foreign_key);
    Some(())
}

/// `add_check_constraint "users", "age >= 0", name: "age_check"`。
fn read_add_check_constraint(call: &CallNode<'_>, schema: &mut Schema) -> Option<()> {
    let (positional, keywords) = split_arguments(call);
    let table_name = string_value(positional.first()?)?;
    let expression = string_value(positional.get(1)?)?;
    let check = check_constraint_from(expression, &keywords, line_of(&call.as_node()));
    schema
        .tables
        .get_mut(&table_name)?
        .check_constraints
        .push(check);
    Some(())
}

/// `t.references` の `foreign_key:` の値を読む。
///
/// `true` なら参照先は名前の複数形、`{ to_table: ... }` ならその指定。`false` なら外部キーはない(`Ok(None)`)。
/// 読めない値なら `None` を返し、文ごと読めなかったものとして扱う。
fn references_foreign_key(
    base: &str,
    column: &str,
    value: &Node<'_>,
    line: usize,
) -> Option<Option<ForeignKey>> {
    let mut foreign_key = ForeignKey {
        to_table: pluralize(base),
        column: Some(column.to_string()),
        name: None,
        options: BTreeMap::new(),
        line,
    };
    match source_text(value).as_str() {
        "true" => return Some(Some(foreign_key)),
        "false" => return Some(None),
        _ => {}
    }
    for (key, value) in hash_entries(value)? {
        match key.as_str() {
            "to_table" => foreign_key.to_table = string_value(&value)?,
            "name" => foreign_key.name = Some(string_value(&value)?),
            _ => {
                foreign_key.options.insert(key, source_text(&value));
            }
        }
    }
    Some(Some(foreign_key))
}

fn foreign_key_from(
    to_table: String,
    keywords: &BTreeMap<String, Node<'_>>,
    line: usize,
) -> ForeignKey {
    ForeignKey {
        to_table,
        column: keywords.get("column").and_then(string_value),
        name: keywords.get("name").and_then(string_value),
        options: other_options(keywords, &["column", "name"]),
        line,
    }
}

fn check_constraint_from(
    expression: String,
    keywords: &BTreeMap<String, Node<'_>>,
    line: usize,
) -> CheckConstraint {
    CheckConstraint {
        expression,
        name: keywords.get("name").and_then(string_value),
        options: other_options(keywords, &["name"]),
        line,
    }
}

/// `skip` 以外のキーワード引数を、ソースの文字列のまま集める。
fn other_options(keywords: &BTreeMap<String, Node<'_>>, skip: &[&str]) -> BTreeMap<String, String> {
    keywords
        .iter()
        .filter(|(key, _)| !skip.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), source_text(value)))
        .collect()
}

fn column_from(
    name: &str,
    type_name: &str,
    keywords: &BTreeMap<String, Node<'_>>,
    line: usize,
) -> Column {
    let options = keywords
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "renamed_from" | "index" | "type" | "polymorphic" | "foreign_key"
            )
        })
        .map(|(key, value)| (key.clone(), source_text(value)))
        .collect();
    Column {
        name: name.to_string(),
        type_name: type_name.to_string(),
        options,
        renamed_from: keywords.get("renamed_from").and_then(string_value),
        default_function: keywords.get("default").and_then(lambda_string),
        line,
    }
}

fn index_from(columns: Vec<String>, keywords: &BTreeMap<String, Node<'_>>, line: usize) -> Index {
    Index {
        columns,
        name: keywords.get("name").and_then(string_value),
        unique: keywords.get("unique").map(source_text).as_deref() == Some("true"),
        line,
    }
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
        assert!(!name.nullable());
        assert_eq!(name.line, 3);
        assert_eq!(users.column("email").unwrap().option("limit"), Some("191"));
        assert!(users.column("age").unwrap().nullable());

        assert_eq!(users.indexes.len(), 1);
        let index = &users.indexes[0];
        assert_eq!(index.columns, ["email"]);
        assert_eq!(index.name.as_deref(), Some("index_users_on_email"));
        assert!(index.unique);
        assert!(schema.unknowns.is_empty());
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
    fn reads_foreign_keys() {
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
"#,
        )
        .unwrap();

        let users = &schema.tables["users"];
        let keys: Vec<_> = users
            .foreign_keys
            .iter()
            .map(|fk| (fk.key(), fk.to_table.as_str()))
            .collect();
        assert_eq!(
            keys,
            [
                ("group_id".to_string(), "groups"),
                ("owner_id".to_string(), "accounts"),
                ("company_id".to_string(), "companies"),
                ("fk_users_teams".to_string(), "teams"),
            ]
        );
        assert_eq!(
            users.foreign_keys[1]
                .options
                .get("on_delete")
                .map(String::as_str),
            Some(":cascade")
        );
        // 外部キーはカラムの属性として持たない(持つと、付け外しがカラムの変更に見える)
        assert_eq!(
            users.column("group_id").unwrap().option("foreign_key"),
            None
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
}
