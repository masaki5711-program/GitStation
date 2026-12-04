//! The export listing (plan 16 §10.2): what a download of a build holds —
//! the server's ZIP and `gstn agent export` write exactly these files, in
//! this order, so both carry the same bytes as the build and its lock.

use crate::{hex, sha256, Compiled};

/// One file of an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEntry {
    /// The repository path (a part's install path, or the lock's).
    pub path: String,
    /// Lower-case hex SHA-256 of the bytes (the lock's `sha256` form).
    pub sha256: String,
    pub size: usize,
}

/// Every file `compiled` writes — the parts' files and
/// `.gitstation/agent.lock.json` — sorted by path.
pub fn export_listing(compiled: &Compiled) -> Vec<ExportEntry> {
    compiled
        .written()
        .into_iter()
        .map(|(path, bytes)| ExportEntry {
            sha256: hex(&sha256(&bytes)),
            size: bytes.len(),
            path,
        })
        .collect()
}
