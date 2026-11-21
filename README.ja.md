# miglint

[English](README.md) | 日本語

Rails のスキーマ変更を、**DB に接続せずに**静的に検査する linter。

スキーマのファイル([Ridgepole](https://github.com/ridgepole/ridgepole) の `Schemafile`、または `db/schema.rb`)の変更前と変更後を比べ、動いている本番の DB に流すと危険な操作を報告する。例えば、アプリがまだ使っているカラムの削除など。

- **DB が要らない**: ファイルを読むだけなので、CI に DB の認証情報を渡さなくてよい。同じ差分なら、いつ流しても同じ結果になる
- **宣言型のスキーマ管理ツールで使える**: [strong_migrations](https://github.com/ankane/strong_migrations) はマイグレーションの実行に組み込むので、Ridgepole のようにスキーマの差分を適用するツールでは使えない。miglint はどちらでも使える
- **モデルまで見る**: カラムを削除するとき、モデルの `ignored_columns` にそのカラムが **base のブランチの時点で**(=デプロイ済みで)入っているかを確かめる

> 開発の初期段階で、今は MySQL だけを対象にしている。

## インストール

Rust(1.88 以降)で [crates.io](https://crates.io/crates/miglint) から入れる。ビルド済みのバイナリはまだない。

```sh
cargo install miglint
```

開発中の最新版を試すときは、GitHub から入れる: `cargo install --git https://github.com/westend-hideout/miglint`

## 使い方

```sh
miglint                      # origin の既定のブランチとの分岐点と、作業中のファイルを比べる
miglint db/schema.rb         # スキーマのファイルを指定する
miglint --base <ref>         # <ref> と HEAD の分岐点と比べる
miglint --old a.rb b.rb      # git を使わず、ファイル同士で比べる
```

パスを省略すると、`Schemafile`、`db/Schemafile`、`db/schema.rb` の順に、今いるディレクトリ、次にリポジトリの根で探す。

`--base` は指定した ref そのものではなく、HEAD との分岐点と比べる。ブランチを切った後に base のブランチに入った変更を、取り消しとして報告しないため。分岐点にスキーマのファイルがなければ(移動したときなど)、空のスキーマとして扱い、何も比べられなかったことを「判定できない」として報告する。ファイルはあるのに git から読めないとき(取得できない部分 clone など)はエラーになる(終了コード 2)。

出力の例(メッセージは英語):

```
error[remove-column]: removing column users.nickname
  --> origin/main:db/Schemafile:2
   = "nickname" is not in ignored_columns of User (app/models/user.rb:1) at the merge base (the deployed code).
   = Running app processes cache the column list at boot, so if the column disappears first, INSERTs and other queries fail.
   = Add "nickname" to ignored_columns and deploy it first, then remove the column.
   = target to ignore: users.nickname

1 error, 0 warnings, 0 undecidable
```

### 終了コード

| コード | 意味 |
|---|---|
| 0 | エラーなし(警告と「判定できない」だけなら 0) |
| 1 | エラーあり |
| 2 | ファイルを読めない、設定ファイルが正しくない、git の操作に失敗した |

## 規則

| 規則 | 重さ | 検出するもの |
|---|---|---|
| `remove-column` | error | デプロイ済みの `ignored_columns` にないカラムの削除(下を参照) |
| `rename-column` | error | カラムの名前の変更(`renamed_from:`) |
| `rename-table` | error | テーブルの名前の変更(`renamed_from:`) |
| `narrow-column` | error | カラムを縮める。長さ(`limit:`、`size:`、`text` から `string`。`limit:` のない `string` は 255)、整数や浮動小数点数の大きさ(`bigint` から `integer` など)、decimal の精度や小数点以下の桁数、秒の小数部の桁数 |
| `add-not-null-column` | error | 既存のテーブルに、既定値のない `null: false` のカラムを足す(動いているアプリの INSERT が失敗する)。Ridgepole が NOT NULL にする `t.timestamps` も含む |
| `drop-table` | warning | テーブルの削除 |
| `change-column-type` | warning | カラムの型の変更 |
| `change-column` | warning | テーブルのコピーになるその他のカラムの変更(`unsigned`、`charset`、`collation`、`precision` を広げる、生成列の式など)。`default`、`comment`、`null: true`、並び順の変更は報告しない |
| `change-table-options` | warning | `create_table` のオプション(`id:`、`primary_key:`、`charset:`、`collation:` など)の変更(`comment:` は報告しない) |
| `add-not-null` | warning | 既存のカラムに `null: false` を付ける |
| `add-index` | warning | インデックスの追加 |
| `wide-index` | warning | 列が 4 つ以上の非ユニークのインデックスの追加(性能がよくなることは少ない) |
| `add-column-rebuild` | warning | MySQL がテーブルを作り直して足す列の追加。MySQL 8.0.12 より前はすべての列、8.0.29 より前は既存の列より前に入れる列(Ridgepole は列を `after:` 付きで足す)。書き込みは止まらないが、大きいテーブルでは時間がかかる。8.0.29 以降は報告しない |
| `add-auto-increment-column` | warning | 自動採番の列の追加(`auto_increment: true`) |
| `add-stored-generated-column` | warning | STORED の生成列の追加(`t.virtual ..., stored: true`) |
| `add-expression-default-column` | warning | 式の既定値の列の追加(`default: -> { "(now())" }`)。括弧のない `-> { "CURRENT_TIMESTAMP(6)" }` は対象外。式の既定値を扱えない MySQL 8.0.13 より前では、どこで使っても(列の追加、既定値の変更、テーブルの作成)error |
| `add-foreign-key` | warning | 外部キーの追加(`t.references ..., foreign_key: true`、`t.foreign_key`、`add_foreign_key`) |
| `add-check-constraint` | warning | CHECK 制約の追加(`t.check_constraint`、`add_check_constraint`)。CHECK 制約を無視する MySQL 8.0.16 より前では報告しない |
| `unknown-change` | 判定できない | miglint が読めない文が増えた・消えた。人の目で確かめる |

読めないものを黙って通すことはせず、`unknown-change` として報告する。

### カラムの削除と `ignored_columns`

カラムの削除を見つけたら、**分岐点の時点の**(=動いているコードの)`app/models` を読み、そのテーブルを使うすべてのモデルの `ignored_columns` を確かめる。ブランチで消したり移したりしたモデルも確かめ、ブランチで新しく作ったモデルは対象にしない。`app/models` は、スキーマのファイルがある `db/` の隣で探す(`<app>/db/Schemafile` や `<app>/db/schemata/Schemafile` なら `<app>/app/models`)ので、モノレポの中の Rails アプリでも使える。`app/models` の中のシンボリックリンクは、ファイルへのものもディレクトリへのものもたどる。

| 状態 | 結果 |
|---|---|
| 分岐点の `ignored_columns` にある | 報告しない |
| この変更で足しただけ | エラー(`ignored_columns` の変更を先にデプロイする) |
| どこにもない | エラー |
| モデルの `ignored_columns` や `table_name` を動的に組み立てていて読めない、モデルのファイルが Ruby として読めない | エラー |
| モデルが見つからない、`--old` で比べている | エラー |

- 読める書き方: `self.ignored_columns = [...]`、`self.ignored_columns += [...]`、`self.only_columns = [...]`(`%w[]`、`%i[]`、`.freeze` 付きも可)。クラスの本体に書いたものと、クラスが `include` する `app/models` の concern の `included do ... end` に書いたものを読む。メソッドの中で読むだけのものや、文字列やコメントの中の言葉は問題にしない
- モデルは `class` で定義したクラスと、`Foo = Class.new(ApplicationRecord) do ... end` で作ったクラス
- テーブル名は Rails と同じに決める。`self.table_name`、ActiveSupport の規則で複数形にしたクラス名(`self.pluralize_table_names = false` なら複数形にしない。子クラスにも引き継ぐ)、STI の子クラスは親のテーブル、モデルの中に入れ子にしたクラスは親の単数形のテーブル名を前に付ける。`ignored_columns` は親から引き継ぐ(`=` は置き換え、`+=` は追加)
- `abstract_class` のクラスは対象外。同じテーブルを使うモデルが複数あれば、すべてで確かめる
- まだ扱わないもの: `table_name_prefix` / `table_name_suffix`、`config/` で設定した `pluralize_table_names`(`config.active_record.pluralize_table_names = false` など)、`app/models` の外(engine や packs)のモデル

## 対象の版

| | 版 |
|---|---|
| MySQL | 8.0、8.4、9.x |
| ActiveRecord(Rails) | 7.0 以降 |
| Ridgepole | 2.x、3.x |

Ruby の版は関係しない(Ruby として実行せず、ファイルの構文だけを読むため)。

版によって判定が変わるものがあるので、使っている版を `.miglint.yml` に書く([設定](#設定)を参照)。書かなければ、上の範囲で最も新しい版の振る舞いとみなす。

- MySQL: INSTANT での列の追加(8.0.12 から。テーブルの途中に入れる列は 8.0.29 から)、式の既定値(8.0.13 から)、CHECK 制約(8.0.16 から)。規則ごとの MySQL の振る舞いは、これらの版の前後と、最新の 8.0、8.4、9.x の実物のサーバーで CI が確かめる(`tests/mysql.rs`)
- ActiveRecord: `precision:` のない `datetime` は 7.0 から精度 6(それより前は 0)、長いインデックス名をハッシュで縮めるのは 7.1 から。schema.rb には書き出した版が残る(`ActiveRecord::Schema[7.1]`)ので、設定より優先する。版のない schema.rb(ActiveRecord 6.x のもの)は 6.x の `datetime` の精度で読む

## 設定

使っている版と、承知の上で通す結果を、リポジトリの根の `.miglint.yml` に書く。

```yaml
mysql_version: "8.0.30"
activerecord_version: "7.1"
ignore:
  - rule: remove-column
    target: users.nickname
    reason: 管理画面でしか使っておらず、デプロイ中のエラーを許容する
```

- `mysql_version` と `activerecord_version` は引用符で囲んだ文字列で書く(YAML は `8.10` を数の 8.1 として読むため)。省いた部分はその系列の最新とみなす(`"8.0"` は 8.0 の最新)。対象より古い版はエラーになる

- `target` は各結果に `target to ignore` として表示される。カラムなら `テーブル.カラム`、テーブルなら `テーブル`、インデックスなら `テーブル.インデックスの名前`(名前がなければカラムを `,` でつないだもの)、外部キーなら `テーブル.外部キーの名前`(名前がなければカラム、それもなければ参照先のテーブル)、CHECK 制約なら `テーブル.制約の名前`(名前がなければ式)
- `reason` は必須。なぜ止めたかをレビューで見えるようにするため
- 知らない規則の ID、知らない項目、`reason` の書き忘れ、文字列でない値、同じ規則と対象の重複はエラーになる(終了コード 2)
- `unknown-change` は止められない
- `--config <FILE>` で別の場所の設定ファイルを使える。この指定のファイルは、ないとエラーになる

## GitHub Actions

`--format github` で、PR の差分の行に注釈を付ける。

```yaml
on: pull_request
jobs:
  miglint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0 # 分岐点を求めるため、履歴をすべて取る
      - run: cargo install miglint --locked
      - run: miglint --base ${{ github.event.pull_request.base.sha }} --format github
```

- エラーは `::error`、警告は `::warning`、判定できないものは `::notice` になる
- 注釈は変更後のファイルにしか付けられないので、消したカラムやインデックスはそのテーブルの `create_table` の行に、消したテーブルはファイル全体に付ける

## 制限

- 読むのはスキーマのファイルだけ。Rails のマイグレーションのファイル(`db/migrate`)はまだ扱わない。Schemafile が `require` するファイルは読む
- `varchar` を広げたときにテーブルのコピーになるかはバイト数で決まる。文字コードはカラムの `charset:` か `collation:`、なければテーブルのものを使い、どちらもなければ utf8mb4 とみなす
- CHECK 制約と生成列の式は、空白の違いだけを無視して、書かれたとおりに比べる。MySQL は式を書き換えて保存するので、Ridgepole で export し直したスキーマでは変更として出ることがある。例えば MySQL 8.0 は `age >= 0` を ``(`age` >= 0)`` に、`upper(name)` を ``upper(`name`)`` に書き換え、miglint はそれぞれ `add-check-constraint` と `change-column` として報告する。これは意図した動き: 書き換えと本当の変更を見分けるには MySQL の文法をすべて扱う必要があり、見分け損なうと変更を見逃すため。人の目で確かめ、式が実際には変わっていなければ、`.miglint.yml` で無視する([設定](#設定)を参照)か、スキーマのファイルに MySQL が保存する形で書く
- 規則はテーブルの大きさを考えない。例えば `add-index` は常に警告になる
- 本番の DB とスキーマのファイルのずれは対象外。`ridgepole --dry-run` などを使う

## ライセンス

次のどちらかを選んで使える。

- Apache License, Version 2.0([LICENSE-APACHE](LICENSE-APACHE))
- MIT license([LICENSE-MIT](LICENSE-MIT))

特に断らない限り、miglint に取り込むために送った貢献(Apache-2.0 の定義による)は、追加の条件なしに上の 2 つのライセンスの下で提供したものとする。
