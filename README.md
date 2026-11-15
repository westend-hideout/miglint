# miglint

English | [日本語](README.ja.md)

A linter that statically checks Rails schema changes **without connecting to a database**. Written in Rust and distributed as a gem.

> This project is still early. This README doubles as a note on "what we're aiming for" and "what to do next".
>
> CLI messages are currently in Japanese only. Message examples below are shown in English with the actual Japanese text in parentheses.

## Goals

Like strong_migrations, miglint aims to stop dangerous schema changes. It differs in the following ways:

- **No database connection**: decisions are made from the diff (code) alone. The same diff always gives the same result, no matter who runs it or when. CI doesn't need database credentials. It finishes in seconds
- **Doesn't run migrations**: strong_migrations detects problems while migrations run, so it can't be used with tools like Ridgepole that apply schema diffs. miglint only reads files, so it works with both
- **Rails-specific**: it keeps a narrow scope and handles only what it can judge reliably. Covering other frameworks or databases is not a goal
- **Looks at application code too**: for example, when a column is removed, it checks whether the model's `ignored_columns` is **already deployed** (exists on the PR's base branch). If it was only added in the same PR, the change is considered dangerous

### Intended usage

The same CLI is used both locally and in CI.

```
$ miglint                      # Local: compare working files against the merge base with origin's default branch
$ miglint db/schema.rb         # Specify a file (if omitted, looks for Schemafile → db/Schemafile → db/schema.rb in that order)
$ miglint --base <sha>         # CI: compare against the PR base (merge base of <sha> and HEAD). Exits with 1 on problems
$ miglint --old a.rb b.rb      # Compare two files directly, without git
```

- Exit codes: 0 = no errors (0 even if there are only warnings and "undecidable" results), 1 = errors found, 2 = a file couldn't be read or a git operation failed
- `--base` compares against the merge base with HEAD, not the given ref itself, so that changes merged into the base after branching aren't counted as reverts
- If the schema file doesn't exist at the merge base, it is treated as created from an empty schema

### Using in CI (GitHub Actions)

`--format github` annotates lines in the PR diff.

```yaml
on: pull_request
jobs:
  miglint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0 # fetch full history to find the merge base
      # Installation steps will be added once distribution (gem, etc.) is ready
      - run: miglint --base ${{ github.event.pull_request.base.sha }} --format github
```

- Annotations can only be attached to the changed file, so removed columns and indexes are annotated on the table's `create_table` line, and removed tables on the whole file
- Errors become `::error`, warnings `::warning`, and undecidable results `::notice`. A summary line, same as the terminal output, is printed at the end

### Column removal and ignored_columns

When a column removal is found, miglint finds the models using that table in `app/models` and checks whether the column is in the model's `ignored_columns` at the merge base (i.e. already deployed).

| State | Result |
|---|---|
| Present in the model at the merge base | Not reported |
| Only added in this change | Error (deploy the `ignored_columns` change first) |
| Not present anywhere | Error |
| Built dynamically and can't be read | Error (can't be verified) |
| Model not found, or comparing with `--old` | Error (guidance only) |

- Supported forms: `self.ignored_columns = [...]`, `self.ignored_columns += [...]` (also with `%w[]`, `%i[]`, and `.freeze`)
- How models are found: uses `self.table_name` if present, otherwise infers the table from the class name using Rails conventions (only the common ones are imitated). If inference fails, add `self.table_name` so the model can be found
- `abstract_class` classes are skipped. If multiple models use the same table, all of them are checked
- Not yet supported: `table_name_prefix`, models inside engines or packs (outside `app/models`)

### Suppressing results

When you intentionally make a dangerous change, suppress individual results in `.miglint.yml` at the repository root.

```yaml
ignore:
  - rule: remove-column
    target: users.nickname
    reason: Only used in the admin panel; errors during deploy are acceptable
```

- `target` is `table.column` for columns, `table` for tables, and `table.index_name` for indexes (columns joined by `,` if the index has no name). Each result shows it as "target to suppress" (`止めるときの target`)
- `reason` is required, so that the reason for suppression is visible in review
- Typos in rule IDs, unknown keys, and missing `reason` stop with exit code 2
- `unknown-change` (statements that can't be parsed) can't be suppressed. Check them by eye
- The number of suppressed results is shown on the last line as "N suppressed by config" (`設定で止めた N 件`)
- `--config <FILE>` uses a config file at another location
- Suppression via comments in the Schemafile is not supported: for column removals, the removed line no longer exists in the changed file, so there's nowhere to put the comment
- The main use case is CI (to block reliably). Running locally is for noticing early

## How decisions are made

Rules fall into three categories.

| Category | Examples | Decision | Reported as |
|---|---|---|---|
| A. Dangerous regardless of data size | Removing or renaming a column without `ignored_columns`, renaming a table, narrowing a type, not shortening `lock_wait_timeout` before ALTER | Certain | Error |
| B. Depends on DB version | Whether adding a column can be INSTANT, whether a type change rebuilds the table | Certain, given the configured version | Error or warning |
| C. Depends on data size | Adding an index, ALTERs that rebuild the table, data rewrites such as `update_all` | Only "may be dangerous" | Warning + how to check the row count (SQL) |

- Tables known to be large can be listed in `large_tables` in the config to turn C into errors
- Even on a small table, an ALTER can block everything if a long transaction holds a metadata lock. This can't be known in advance, so the A-category `lock_wait_timeout` rule guards against it
- Things that can't be judged (unreadable raw SQL in `execute`, operations built in loops, etc.) are not silently passed; they are reported as "undecidable"

### DB version

Users write the production version in the repository's config file.

```yaml
# .miglint.yml (database and large_tables are not read yet; only ignore is supported for now)
database:
  engine: aurora-mysql
  version: "3.08"
large_tables: [orders]
```

- Precedence: `--db-version` argument > config file > Terraform `engine_version` > images in compose.yaml or CI
- Versions read from compose.yaml etc. are local versions and often differ from production (e.g. upstream `mysql:8.0` locally, Aurora in production). They are treated as guesses and their source is always shown
- If the version is unknown, decisions are made conservatively using the oldest supported version
- Planned: `miglint init` to generate a config file from the guessed version

## Out of scope

- Drift between the production DB and the Schemafile. Leave this to `ridgepole --dry-run` and similar tools
- Fetching table row counts from the DB. An optional `--database-url` may be added in the future, but not in the MVP

## Architecture (draft)

```
Input                              Common IR                  Rules                        Output
Rails migrations ──────────┐                              ┌ MySQL / Aurora (per version) ┐
Ridgepole-style diffs ─────┴─▶ enum Operation { ... } ──▶ ┤                              ├──▶ Terminal / GitHub annotations
                                                          └ (PostgreSQL later)           ┘
```

- Each input is converted to a common Operation, and rules only look at Operations. Adding an input doesn't require rewriting rules
- Ruby code is parsed with Prism's Rust bindings (the `ruby-prism` crate)
- For declarative tools (Ridgepole, etc.), both the PR base and the changed schema files are read and the diff is computed by miglint itself
- Things that need ongoing maintenance: a mapping table between Aurora versions and MySQL 8.0 versions, and a table of whether each operation is INSTANT / INPLACE / COPY per version (both verified against primary sources)

## Existing tools (as surveyed on 2026-11-10)

| Tool | Approach | Difference from miglint |
|---|---|---|
| [strong_migrations](https://github.com/ankane/strong_migrations) | Detects during migration execution | Can't be used with Ridgepole etc. |
| [strong_schema](https://github.com/shoma07/strong_schema) | Gem hooked into Ridgepole's apply | Requires Ruby and a DB connection. ★1 |
| [Squawk](https://github.com/sbdchd/squawk) | Statically checks SQL (written in Rust) | PostgreSQL only, SQL only |
| [Atlas](https://atlasgo.io/versioned/lint) `migrate lint` | Statically checks SQL | Paid plans only since v0.38 |

No tool was found that reads the Rails DSL without a DB and also handles MySQL (Aurora). The survey only covered web search and GitHub search, so search again before implementation.

## Distribution

- The primary target is a **gem** containing a prebuilt Rust binary (same approach as rubric). Rails users can add it to their Gemfile and run `bundle exec miglint`
- Also publish to crates.io (`cargo install`) and GitHub Releases. A Homebrew tap later
- Name availability: free on GitHub, RubyGems, and crates.io (one ★1 repository with the same name on GitHub; checked on 2026-11-11)

## Next steps

Done: schema file comparison and 9 rules (PR #1), comparison against the git merge base (PR #2), `ignored_columns` checks (PR #3), suppressing results via the config file (PR #4), `--format github` (PR #5).

Remaining (highest priority first):

1. **Try it at work**: find out which schema management tool is used at work (likely Ridgepole under another name) and run miglint against a real Schemafile. Add support for any unreadable syntax

   ```
   rg -n "ridgepole|sqldef|mysqldef|skeema|atlas" Gemfile Gemfile.lock lib/tasks bin Makefile .github
   ```

   Also check whether the Schemafile and the app (`app/models`) live in the same repository. If not, `ignored_columns` checks aren't possible
2. **DB version config and category B rules**: `database` in `.miglint.yml`. Check the version at work with `SELECT AURORA_VERSION();`. Write rules only after verifying them against MySQL's primary documentation
3. **Support more syntax**: `add_foreign_key`, `t.check_constraint`, etc.
4. **Distribute as a gem**: ship prebuilt binaries in per-platform gems. Also run tests and clippy in CI (GitHub Actions)

## Open questions

- Language of CLI messages (whether to switch to English for OSS). The README defaults to English, with a Japanese version in README.ja.md
- License
- When to publish (currently private)
