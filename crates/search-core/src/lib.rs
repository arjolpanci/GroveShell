//! The platform-independent half of GroveShell's search: query parsing,
//! matching and ranking, the in-memory file index, journal application,
//! snapshots, and the wire protocols between the UI, the search process
//! and the indexer service. Everything here is pure and unit-tested; the
//! Windows-specific parts live in `apps/indexer` and `apps/search`.

pub mod query;
pub mod rank;
pub mod index;
pub mod journal;
pub mod snapshot;
pub mod protocol;
