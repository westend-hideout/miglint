//! Rails のスキーマ変更を、DB に接続せずに静的に検査する。
//!
//! 流れ: スキーマのファイルを読む(`schema`) → 前後の差分を操作の並びにする(`diff`)
//! → 操作ごとに危険かを判定する(`rules`) → 結果を出す(`report`)。

pub mod diff;
pub mod git;
pub mod report;
pub mod rules;
pub mod schema;
