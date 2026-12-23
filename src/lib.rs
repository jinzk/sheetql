//! SheetQL: run SQL-like queries on xls, xlsx and csv files.
//!
//! The binary is a thin wrapper around this library, which also lets
//! integration tests and benchmarks drive the engine directly.

mod arguments;
pub mod cli;
mod completion;
pub mod database;
pub mod engine;
pub mod error;
mod evaluator;
mod functions;
mod highlight;
pub mod loader;
mod naming;
pub mod printer;
mod server;
mod ui;
pub mod value;
