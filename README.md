# miglint

English | [日本語](README.ja.md)

A linter that statically checks Rails schema changes **without connecting to a database**.

miglint compares your schema file (`Schemafile` for [Ridgepole](https://github.com/ridgepole/ridgepole), or `db/schema.rb`) before and after a change, and reports operations that are dangerous to run against a live production database, such as removing a column while the app still uses it.

- **No database needed**: it only reads files, so CI needs no DB credentials, and the same diff always gives the same result
- **Works with declarative schema tools**: unlike [strong_migrations](https://github.com/ankane/strong_migrations), which hooks into migration execution, miglint works with tools like Ridgepole that apply schema diffs
- **Checks your models too**: when a column is removed, it verifies that the column is in the model's `ignored_columns` **on the base branch** (i.e. already deployed)

> miglint is in early development. Only MySQL is targeted for now.

## Installation

Install from [crates.io](https://crates.io/crates/miglint) with Rust (1.88 or later). Prebuilt binaries are not available yet.

```sh
cargo install miglint
```

To try the latest development version, install from GitHub instead: `cargo install --git https://github.com/westend-hideout/miglint`

## Usage

```sh
miglint                      # Compare the working file against the merge base with origin's default branch
miglint db/schema.rb         # Specify the schema file
miglint --base <ref>         # Compare against the merge base of <ref> and HEAD
miglint --old a.rb b.rb      # Compare two files directly, without git
```

If no path is given, miglint looks for `Schemafile`, `db/Schemafile`, then `db/schema.rb`, in the current directory and then at the repository root.

`--base` compares against the merge base with HEAD, not the ref itself, so changes merged into the base branch after you branched off aren't reported as reverts. If the schema file doesn't exist at the merge base (for example because it was moved), it is treated as an empty schema and this is reported as undecidable, since nothing could be compared. A file that exists but can't be read from git (for example in a partial clone that can't fetch it) is an error (exit code 2).

Example output:

```
error[remove-column]: removing column users.nickname
  --> origin/main:db/Schemafile:2
   = "nickname" is not in ignored_columns of User (app/models/user.rb:1) at the merge base (the deployed code).
   = Running app processes cache the column list at boot, so if the column disappears first, INSERTs and other queries fail.
   = Add "nickname" to ignored_columns and deploy it first, then remove the column.
   = target to ignore: users.nickname

1 error, 0 warnings, 0 undecidable
```

### Exit codes

| Code | Meaning |
|---|---|
| 0 | No errors (warnings and undecidable results alone still exit with 0) |
| 1 | Errors found |
| 2 | A file couldn't be read, the config is invalid, or a git operation failed |

## Rules

| Rule | Severity | Detects |
|---|---|---|
| `remove-column` | error | Removing a column that isn't in a deployed `ignored_columns` (see below) |
| `rename-column` | error | Renaming a column (`renamed_from:`) |
| `rename-table` | error | Renaming a table (`renamed_from:`) |
| `narrow-column` | error | Shrinking a column: its length (`limit:`, `size:`, `text` to `string`; a `string` without `limit:` is 255), an integer or float size (e.g. `bigint` to `integer`), decimal precision or scale, or fractional seconds |
| `add-not-null-column` | error | Adding a `null: false` column without a default to an existing table (running app processes' INSERTs fail). Includes `t.timestamps`, which Ridgepole makes NOT NULL |
| `drop-table` | warning | Dropping a table |
| `change-column-type` | warning | Changing a column's type |
| `change-column` | warning | Other column changes that copy the table, such as `unsigned`, `charset`, `collation`, widening `precision`, or a generated column's expression. Changing `default`, `comment`, `null: true`, or the position is not reported |
| `change-table-options` | warning | Changing `create_table` options such as `id:`, `primary_key:`, `charset:`, `collation:` (`comment:` is not reported) |
| `add-not-null` | warning | Adding `null: false` to an existing column |
| `add-index` | warning | Adding an index |
| `wide-index` | warning | Adding a non-unique index with more than three columns (rarely improves performance) |
| `add-column-rebuild` | warning | Adding a column that MySQL adds by rebuilding the table: any column before MySQL 8.0.12, and a column inserted before existing columns before 8.0.29 (Ridgepole adds columns with `after:`). Writes continue, but it takes time on a large table. Not reported on 8.0.29 and later |
| `add-auto-increment-column` | warning | Adding an auto-increment column (`auto_increment: true`) |
| `add-stored-generated-column` | warning | Adding a stored generated column (`t.virtual ..., stored: true`) |
| `add-expression-default-column` | warning | Adding a column with an expression default (`default: -> { "(now())" }`). `-> { "CURRENT_TIMESTAMP(6)" }` without parentheses is fine. Before MySQL 8.0.13, which doesn't support expression defaults, any use of one (adding a column, setting a default, creating a table) is an error |
| `add-foreign-key` | warning | Adding a foreign key (`t.references ..., foreign_key: true`, `t.foreign_key`, `add_foreign_key`) |
| `add-check-constraint` | warning | Adding a check constraint (`t.check_constraint`, `add_check_constraint`). Not reported before MySQL 8.0.16, which ignores check constraints |
| `unknown-change` | undecidable | A statement miglint can't parse was added or removed. Check it by eye |

miglint never silently passes what it can't parse: such statements are reported as `unknown-change`.

### Column removal and `ignored_columns`

When a column is removed, miglint reads the models in `app/models` **at the merge base** (the code that is running) and checks the `ignored_columns` of every model that uses the table. A model deleted or moved on your branch is still checked, and a model that only exists on your branch isn't. `app/models` is looked up next to the `db/` directory the schema file is in (`<app>/db/Schemafile` or `<app>/db/schemata/Schemafile` → `<app>/app/models`), so a Rails app in a subdirectory of a monorepo works. Symbolic links in `app/models` are followed, to files and to directories.

| State | Result |
|---|---|
| In `ignored_columns` at the merge base | Not reported |
| Only added in this change | Error (deploy the `ignored_columns` change first) |
| Not present | Error |
| A model's `ignored_columns` or `table_name` is built dynamically, or a model file isn't valid Ruby | Error |
| No model found, or comparing with `--old` | Error |

- Supported forms: `self.ignored_columns = [...]`, `self.ignored_columns += [...]` and `self.only_columns = [...]` (including `%w[]`, `%i[]`, and `.freeze`), in the class body or in the `included do ... end` block of a concern in `app/models` that the class `include`s. Reading the setting inside a method, or mentioning it in a string or comment, is fine
- Models are classes defined with `class`, or with `Foo = Class.new(ApplicationRecord) do ... end`
- Table names follow Rails: `self.table_name`, the class name pluralized with ActiveSupport's rules (not pluralized with `self.pluralize_table_names = false`, which subclasses inherit), STI subclasses use their superclass's table, and classes nested in a model get its singular table name as a prefix. `ignored_columns` is inherited from the superclass (`=` replaces it, `+=` adds to it)
- `abstract_class` models are skipped. If several models use the same table, all of them are checked
- Not supported yet: `table_name_prefix` / `table_name_suffix`, `pluralize_table_names` set in `config/` (e.g. `config.active_record.pluralize_table_names = false`), and models outside `app/models` (engines, packs)

## Supported versions

| | Versions |
|---|---|
| MySQL | 8.0, 8.4, 9.x |
| ActiveRecord (Rails) | 7.0 and later |
| Ridgepole | 2.x, 3.x |

The Ruby version doesn't matter: miglint doesn't run Ruby, it only parses the files.

Some judgments depend on the version, so set the versions you run in `.miglint.yml` (see [Configuration](#configuration)). Without them, miglint assumes the newest behavior in the range above.

- MySQL: adding a column with INSTANT (8.0.12, and 8.0.29 for a column in the middle of the table), expression defaults (8.0.13), and check constraints (8.0.16). MySQL's behavior for each rule is checked in CI against real servers on both sides of each of these versions, the newest 8.0, 8.4 and 9.x (`tests/mysql.rs`)
- ActiveRecord: a `datetime` without `precision:` is precision 6 from 7.0 (0 before), and long index names are shortened with a hash from 7.1. schema.rb records the version that dumped it (`ActiveRecord::Schema[7.1]`), which takes precedence over the config; a schema.rb without it (from ActiveRecord 6.x) is read with 6.x's `datetime` precision

## Configuration

Set the versions you run, and ignore results you accept on purpose, in `.miglint.yml` at the repository root.

```yaml
mysql_version: "8.0.30"
activerecord_version: "7.1"
ignore:
  - rule: remove-column
    target: users.nickname
    reason: Only used in the admin panel; errors during deploy are acceptable
```

- `mysql_version` and `activerecord_version` are quoted strings (YAML reads `8.10` as the number 8.1). A part left out means the newest of that series: `"8.0"` is the newest 8.0. A version older than the supported ones is an error

- `target` is shown on each result as `target to ignore`. It is `table.column` for columns, `table` for tables, `table.index_name` for indexes (columns joined by `,` if the index has no name), `table.foreign_key_name` for foreign keys (the column, or the referenced table, if there is no name), and `table.constraint_name` for check constraints (the expression if there is no name)
- `reason` is required, so that reviewers can see why
- Unknown rule IDs, unknown keys, a missing `reason`, a value that isn't a string, and the same rule and target twice are errors (exit code 2)
- `unknown-change` can't be ignored
- Use `--config <FILE>` to read the config from another path. A file given this way must exist

## GitHub Actions

`--format github` annotates the lines in the pull request diff.

```yaml
on: pull_request
jobs:
  miglint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0 # full history is needed to find the merge base
      - run: cargo install miglint --locked
      - run: miglint --base ${{ github.event.pull_request.base.sha }} --format github
```

- Errors become `::error`, warnings `::warning`, and undecidable results `::notice`
- Annotations can only be placed on the changed file, so removed columns and indexes are annotated on the table's `create_table` line, and removed tables on the whole file

## Limitations

- Only schema files are read. Rails migration files (`db/migrate`) are not supported yet. Files that a Schemafile `require`s are read too
- Whether widening a `varchar` copies the table depends on its byte length. The charset comes from the column's `charset:` or `collation:`, else the table's; with neither, utf8mb4 is assumed
- Check constraint and generated column expressions are compared as written, ignoring only whitespace. MySQL rewrites expressions when it stores them, so a schema re-exported by Ridgepole can show them as changed. For example, MySQL 8.0 stores `age >= 0` as ``(`age` >= 0)`` and `upper(name)` as ``upper(`name`)``, which are reported as `add-check-constraint` and `change-column`. This is on purpose: telling a rewrite from a real change would need MySQL's full grammar, and a wrong guess could hide a change. Check those results by eye, and if the expression didn't really change, ignore them in `.miglint.yml` (see [Configuration](#configuration)) or write the expression in the schema file the way MySQL stores it
- Rules don't take table size into account. For example, `add-index` is always a warning
- Drift between the production database and the schema file is out of scope. Use `ridgepole --dry-run` for that

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in miglint by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
