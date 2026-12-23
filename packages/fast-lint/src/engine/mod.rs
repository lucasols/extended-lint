//! The rule engine: what a rule implements and reports (`rule`), and running rules over a program's files (`runner`).
//!
//! Derived from tsrslint (MIT, see `THIRD-PARTY-LICENSES`), reduced to what fast-lint uses.

pub mod rule;
pub mod runner;
