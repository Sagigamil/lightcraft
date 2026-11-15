//! Portable album metadata and verified, append-only destination commits.
//! No credentials or device URIs belong in this format. Android owns SAF grants.
mod model;
mod storage;
pub use model::*;
pub use storage::*;
#[cfg(test)]
mod tests;
