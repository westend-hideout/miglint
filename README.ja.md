# miglint

[English](README.md) | 日本語

Rails のスキーマ変更を、**DB に接続せずに**静的に検査する linter。Rust で作り、gem として配る。

> まだ設計の段階で、コードはない。この README は「何を目指すか」と「次に何から始めるか」のメモを兼ねる。

## 目指すもの

strong_migrations のように危険なスキーマ変更を止めたい。ただし次の点で違うものにする。

- **DB につながない**: 差分(コード)だけで判定する。同じ差分なら、いつ誰が流しても同じ結果になる。CI に DB の認証情報を渡さなくてよい。数秒で終わる
- **マイグレーションを実行しない**: strong_migrations はマイグレーションの実行中に検出するので、Ridgepole のような「スキーマの差分で適用する」ツールでは使えない。miglint はファイルを読むだけなので、どちらにも対応できる
- **Rails に特化する**: 守備範囲を狭めて、確実に判定できるものだけを扱う。他のフレームワークや DB を網羅することは目指さない
- **コードまで見る**: 例えばカラムを消すときに、モデルの `ignored_columns` が**デプロイ済みか**(PR の元のブランチにあるか)まで確かめる。同じ PR で足しただけなら危険と判定する

### 想定する使い方

同じ CLI を手元と CI の両方で使う。

```
$ miglint                      # 手元: origin の既定のブランチとの分岐点と、作業中のファイルを比べる
$ miglint db/schema.rb         # ファイルを指定する(省略すると Schemafile → db/Schemafile → db/schema.rb の順に探す)
$ miglint --base <sha>         # CI: PR の元(<sha> と HEAD の分岐点)と比べる。問題があれば終了コード 1
$ miglint --old a.rb b.rb      # git を使わず、ファイル同士で比べる
```

- 終了コード: 0 = エラーなし(警告と「判定できない」だけなら 0)、1 = エラーあり、2 = ファイルを読めない・git の操作に失敗した
- `--base` は指定した ref そのものではなく、HEAD との分岐点と比べる。ブランチを切った後に base 側に入った変更を、取り消しとして数えないため
- 分岐点にスキーマのファイルがなければ、空のスキーマから作ったものとして扱う

### CI(GitHub Actions)で使う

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
      # miglint を入れる手順は、配り方(gem など)ができたら書く
      - run: miglint --base ${{ github.event.pull_request.base.sha }} --format github
```

- 注釈は変更後のファイルにしか付けられないので、消したカラムやインデックスはそのテーブルの `create_table` の行に、消したテーブルはファイル全体に付ける
- エラーは `::error`、警告は `::warning`、判定できないものは `::notice` になる。最後に端末向けと同じまとめの行を出す

### カラムの削除と ignored_columns

カラムの削除を見つけたら、そのテーブルを使うモデルを `app/models` から探し、分岐点(デプロイ済み)の時点のモデルの `ignored_columns` にそのカラムがあるかを確かめる。

| 状態 | 結果 |
|---|---|
| 分岐点のモデルにある | 報告しない |
| この変更で足しただけ | エラー(ignored_columns の変更だけを先にデプロイする) |
| どこにもない | エラー |
| 動的に組み立てていて読めない | エラー(確かめられない) |
| モデルが見つからない、`--old` で比べている | エラー(案内だけ) |

- 読める書き方: `self.ignored_columns = [...]`、`self.ignored_columns += [...]`(`%w[]`、`%i[]`、`.freeze` 付きも可)
- モデルの探し方: `self.table_name` があればそれを使い、なければクラス名から Rails の規則で推測する(よく使う規則だけを真似ている)。外れる場合は `self.table_name` を書けば見つけられる
- `abstract_class` のクラスは対象外。同じテーブルを使うモデルが複数あれば、すべてで確かめる
- まだ扱わないもの: `table_name_prefix`、engine や packs の中のモデル(`app/models` 以外)

### 結果を止める

承知の上で危険な操作をするときは、リポジトリの根の `.miglint.yml` に書いて、結果を 1 つずつ止める。

```yaml
ignore:
  - rule: remove-column
    target: users.nickname
    reason: 管理画面でしか使っておらず、デプロイ中のエラーを許容する
```

- `target` は、カラムなら `テーブル.カラム`、テーブルなら `テーブル`、インデックスなら `テーブル.インデックスの名前`(名前がなければカラムを `,` でつないだもの)。各結果に「止めるときの target」として表示される
- `reason` は必須。なぜ止めたかがレビューで見えるようにするため
- 規則の ID の書き間違い、知らない項目、`reason` の書き忘れは、終了コード 2 で止める
- `unknown-change`(読めない文)は止められない。人の目で確かめる
- 止めた件数は、最後の行に「設定で止めた N 件」と出る
- `--config <FILE>` で別の場所の設定ファイルを使える
- Schemafile にコメントで書く方式は作っていない。カラムの削除では消した行が変更後のファイルにないので、コメントを置く場所がないため
- 主な使い方は CI(確実に止める)。手元は早く気付くため

## 判定の考え方

規則を 3 つに分ける。

| 区分 | 例 | 判定 | 出し方 |
|---|---|---|---|
| A. データの量に関係なく危険 | `ignored_columns` なしでのカラムの削除・名前の変更、テーブル名の変更、型を狭める変更、ALTER の前に `lock_wait_timeout` を短くしていない | 確実 | エラー |
| B. DB の版で決まる | カラムの追加が INSTANT で済むか、型の変更でテーブルを作り直すか | 設定の版で確実 | エラーまたは警告 |
| C. データの量で決まる | インデックスの追加、テーブルを作り直す ALTER、`update_all` などのデータの書き換え | 「危険かもしれない」まで | 警告+行数の確かめ方(SQL)を示す |

- 大きいと分かっているテーブルは設定の `large_tables` に書けば、C をエラーにできる
- テーブルが小さくても、長いトランザクションがメタデータロックを持っていると ALTER で全体が止まる。これは事前には分からないので、A の `lock_wait_timeout` の規則で防ぐ
- 判定できないもの(`execute` の生の SQL が読めない、ループで操作を組み立てている、など)は黙って通さず、「判定できない」と出す

### DB の版

本番の版を、リポジトリの設定ファイルに書いてもらう。

```yaml
# .miglint.yml(database と large_tables はまだ読まない。今読めるのは ignore だけ)
database:
  engine: aurora-mysql
  version: "3.08"
large_tables: [orders]
```

- 優先順位: 引数 `--db-version` > 設定ファイル > Terraform の `engine_version` > compose.yaml や CI の image
- compose.yaml などから読んだ版は手元の版で、本番とずれることが多い(手元は本家の `mysql:8.0`、本番は Aurora など)。推測として扱い、出所を必ず表示する
- 版が分からないときは、対応している中で一番古い版として保守的に判定する
- `miglint init` で、推測した版から設定ファイルを作れるようにしたい

## 対象外にすること

- 本番の DB と Schemafile のずれ。これは `ridgepole --dry-run` などに任せる
- テーブルの行数を DB から取ること。将来 `--database-url` で任意に取りに行く機能を足すかもしれないが、MVP ではやらない

## 構成の案

```
入力                                   共通の中間表現          規則                  出力
Rails のマイグレーション ─┐                                 ┌ MySQL / Aurora(版ごと)┐
Ridgepole などの差分 ─────┴─▶ enum Operation { ... } ──▶ ┤                         ├──▶ 端末 / GitHub の注釈
                                                           └ (PostgreSQL は後で)    ┘
```

- 入力ごとに共通の Operation に変換し、規則は Operation だけを見る。入力を足しても規則は書き直さない
- Ruby のコードは Prism の Rust バインディング(`ruby-prism` crate)で読む
- 宣言型(Ridgepole など)は、PR の元と変更後のスキーマのファイルを両方読んで、差分を自分で計算する
- 作る側で手入れし続ける必要があるもの: Aurora の版と MySQL 8.0 の版の対応表、版ごとに各操作が INSTANT / INPLACE / COPY のどれになるかの表(どちらも一次資料で確かめる)

## 既存のツール(2026-11-10 に調べた範囲)

| ツール | 方式 | miglint との違い |
|---|---|---|
| [strong_migrations](https://github.com/ankane/strong_migrations) | マイグレーションの実行中に検出する | Ridgepole などでは使えない |
| [strong_schema](https://github.com/shoma07/strong_schema) | Ridgepole の apply に組み込む gem | Ruby と DB 接続が要る。★1 |
| [Squawk](https://github.com/sbdchd/squawk) | SQL を静的に検査する(Rust 製) | PostgreSQL だけ、SQL だけ |
| [Atlas](https://atlasgo.io/versioned/lint) `migrate lint` | SQL を静的に検査する | v0.38 から有料プランのみ |

Rails の DSL を DB なしで読み、MySQL(Aurora)まで扱うものは見つからなかった。調べたのは Web の検索と GitHub の検索だけなので、実装に入る前にもう一度探す。

## 配り方

- 本命は **gem**。中身はビルド済みの Rust のバイナリにする(rubric と同じ形)。Rails の人は Gemfile に書いて `bundle exec miglint` で使える
- crates.io(`cargo install`)と GitHub Releases も出す。Homebrew の tap は後で
- 名前の確認: GitHub、RubyGems、crates.io で空いていた(GitHub に ★1 の同名が 1 つ。2026-11-11 に確認)

## 次にやること

できたもの: スキーマのファイルの比較と規則 9 個(PR #1)、git の分岐点との比較(PR #2)、ignored_columns の検査(PR #3)、設定ファイルで結果を止める(PR #4)、`--format github`(PR #5)。

残り(上ほど優先):

1. **業務で試す**: 業務のスキーマ管理のツールが何かを確かめ(Ridgepole を別の名前で使っている可能性が高い)、実際の Schemafile で流してみる。読めない書き方があれば足す

   ```
   rg -n "ridgepole|sqldef|mysqldef|skeema|atlas" Gemfile Gemfile.lock lib/tasks bin Makefile .github
   ```

   あわせて、Schemafile とアプリ(`app/models`)が同じリポジトリにあるかも確かめる。別なら `ignored_columns` の検査はできない
2. **DB の版の設定と B 区分の規則**: `.miglint.yml` の `database`。業務の版は `SELECT AURORA_VERSION();` で確かめる。規則は MySQL の一次資料で確かめてから書く
3. **読める書き方を増やす**: `add_foreign_key`、`t.check_constraint` など
4. **gem で配る**: プラットフォームごとの gem にビルド済みのバイナリを入れる。あわせて CI(GitHub Actions)で test と clippy を流す

## 未決のこと

- メッセージの言語(OSS として英語にするか。README は英語を既定にし、日本語版を README.ja.md に置いた)
- ライセンス
- 公開の時期(今は非公開)
