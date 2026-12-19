//! A copy-on-write B-tree of byte keys and values, stored in a `PageStore`.

// TODO: remove this `allow` once write transactions use the builders.
#[allow(dead_code)]
mod node;
mod snapshot;

pub use snapshot::Snapshot;
