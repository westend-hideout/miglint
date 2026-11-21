//! Statically checks Rails schema changes without connecting to a database.
//!
//! Flow: parse schema files (`schema`) -> turn the diff into operations (`diff`)
//! -> check each operation (`rules`) -> print the results (`report`).

pub mod config;
pub mod diff;
pub mod git;
pub mod inflector;
pub mod models;
pub mod report;
mod ruby;
pub mod rules;
pub mod schema;
pub mod sql;
pub mod version;
