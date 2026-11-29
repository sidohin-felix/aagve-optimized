//! What the shadow store says about itself.
//!
//! One line per report, appended, so a run leaves a file that can be diffed
//! against the validator's snapshot archives after the fact rather than only
//! scrolled past in a log.

use std::path::Path;

/// Whether the hash was checked, and what came of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Equal to the hash the validator recorded.
    Match,
    /// Not equal. The shadow store's state differs from the validator's.
    Mismatch,
    /// Nothing to compare against at this point.
    Unchecked,
    /// A write was lost, so this store's state is incomplete and no verdict
    /// about it would mean anything. Reported instead of a mismatch, because
    /// the two have completely different causes: one says consensus state
    /// diverged, the other says this plugin dropped something.
    Untrusted,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Match => "match",
            Verdict::Mismatch => "MISMATCH",
            Verdict::Unchecked => "unchecked",
            Verdict::Untrusted => "UNTRUSTED",
        }
    }
}

/// One observation.
#[derive(Clone, Debug)]
pub struct Report {
    pub slot: u64,
    /// Base58 of our accounts-lattice-hash checksum, the same encoding Agave
    /// puts in a snapshot archive's filename.
    pub checksum: String,
    pub accounts_from_snapshot: u64,
    pub accounts_from_replay: u64,
    /// The validator's hash, when one was available to compare against.
    pub expected: Option<String>,
    pub verdict: Verdict,
}

impl Report {
    /// A single line, stable enough to grep and to diff.
    pub fn line(&self) -> String {
        format!(
            "slot={} verdict={} ours={} theirs={} snapshot_accounts={} replay_accounts={}",
            self.slot,
            self.verdict.as_str(),
            self.checksum,
            self.expected.as_deref().unwrap_or("-"),
            self.accounts_from_snapshot,
            self.accounts_from_replay,
        )
    }

    /// Append to `path`, if one was configured.
    ///
    /// Failures are logged and swallowed: a shadow store that cannot write its
    /// report must not be the reason a validator stops.
    pub fn write(&self, path: Option<&Path>) {
        let Some(path) = path else { return };
        use std::io::Write;
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        match opened {
            Ok(mut file) => {
                if let Err(e) = writeln!(file, "{}", self.line()) {
                    log::warn!("shadow-store: cannot write {path:?}: {e}");
                }
            }
            Err(e) => log::warn!("shadow-store: cannot open {path:?}: {e}"),
        }
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.line())
    }
}

// So a mismatch can be returned as a plugin error when the operator asked for
// that, carrying the detail rather than a bare string.
impl std::error::Error for Report {}

/// The highest-slot `snapshot-<slot>-<hash>.tar.*` in `dir`, as (slot, hash).
///
/// The hash in that filename is the bank's recorded accounts-lattice-hash
/// checksum — Agave's `SnapshotHash::new` takes an `AccountsLtHashChecksum`,
/// and `snapshot_package.rs` builds it from
/// `bank_fields_to_serialize.accounts_lt_hash.0.checksum()`. So reading the
/// name is reading the validator's own answer, with no bank file parsed.
pub fn newest_snapshot_hash(dir: &Path) -> Option<(u64, String)> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            crate::parse_snapshot_archive_name(&name)
        })
        .max_by_key(|(slot, _)| *slot)
}
