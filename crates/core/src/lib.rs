//! qfind core: name folding, chosung shadows, index storage and search.
//! Everything here is pure computation: no file system, no Win32, so it is
//! testable and can never block on an outside process.

mod columns;
pub mod efu;
pub mod proto;
pub mod query;
pub mod search;
pub mod segment;
pub mod store;
pub mod text;
pub mod volume;
