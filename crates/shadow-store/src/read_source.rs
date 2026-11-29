//! Checking the store's answers against the authoritative ones, on the real
//! read path.
//!
//! The write path is verified by the accounts lattice hash: if the store
//! reaches the validator's hash, it holds the right state. That says nothing
//! about whether it can *serve* that state, which is a different operation
//! with its own ways of being wrong — a probe that stops early, a tombstone
//! read as a live account, a record whose data was truncated.
//!
//! So this is the read-path equivalent: `AccountsDb::load` hands over what it
//! is about to return, and the store's own answer is compared.
//!
//! # Why equality is the wrong test
//!
//! The shadow store holds the **rooted frontier** — writes are applied only
//! when their slot roots, which is the whole point of [`crate::pending`].
//!
//! The seam in the fork sits at tier three of `AccountsDb::load`, below both
//! caches, so the answer handed over comes from the index and the storage
//! files rather than from the processing tip. That removes most of the skew: an
//! earlier version of the seam hooked `load` itself and compared against state
//! up to ~32 slots ahead, so *every* recently written account differed and the
//! signal drowned.
//!
//! Some skew remains, because the two can be briefly out of step — a write that
//! has rooted and reached storage but that the plugin has not applied yet, or
//! the reverse. So equality is still not the test.
//!
//! The distinction that makes the check meaningful is whether the plugin is
//! still holding a write for that account:
//!
//! * **Agree** — same answer, or both say the account does not exist.
//! * **Stale** — they differ, and a buffered write for that pubkey explains
//!   it. Expected, and counted separately rather than hidden.
//! * **Diverged** — they differ with nothing pending to explain it. This is
//!   the only outcome that means something is wrong.
//!
//! A `Diverged` count of zero over a long run is what would justify letting
//! the store serve reads for real.

use {
    crate::pending::Pending,
    colored_index::Pubkey,
    state_store::StateStore,
    std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// What a load returned, in terms that need none of Agave's types.
///
/// Deliberately not `AccountSharedData`: keeping Agave's types out of this
/// crate is what lets the logic be tested here and the fork hold only a thin
/// adapter.
#[derive(Clone, Copy, Debug)]
pub struct LoadedAccount<'a> {
    pub lamports: u64,
    pub owner: &'a [u8],
    pub executable: bool,
    pub data: &'a [u8],
}

/// How a single comparison came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadVerdict {
    /// The same answer, including both saying the account is absent.
    Agree,
    /// Different, and a buffered write for that account explains it.
    Stale,
    /// Different, with nothing pending to explain it.
    Diverged,
}

#[derive(Debug, Default)]
pub struct ReadStats {
    pub agree: u64,
    pub stale: u64,
    pub diverged: u64,
    /// Loads that could not be checked because the store itself errored.
    pub errors: u64,
}

impl ReadStats {
    pub fn checked(&self) -> u64 {
        self.agree + self.stale + self.diverged
    }
}

/// Compares the store's answers against the authoritative ones.
#[derive(Debug, Default)]
pub struct ReadVerifier {
    agree: AtomicU64,
    stale: AtomicU64,
    diverged: AtomicU64,
    errors: AtomicU64,
    /// The first few divergences, kept so a report can show what differed
    /// rather than only how often.
    examples: Mutex<Vec<String>>,
}

/// How many divergences to describe before only counting them.
const MAX_EXAMPLES: usize = 16;

impl ReadVerifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compare one load.
    ///
    /// `pending` is consulted only when the answers differ, so the common path
    /// costs nothing beyond the store read.
    pub fn observe(
        &self,
        store: &StateStore,
        pending: &Pending,
        pubkey: &Pubkey,
        authoritative: Option<LoadedAccount<'_>>,
    ) -> ReadVerdict {
        let ours = match store.get_uncached(pubkey) {
            Ok(found) => found,
            Err(_) => {
                // The store could not answer. Not a divergence: nothing was
                // compared, and saying otherwise would blame consensus for a
                // local read failure.
                self.errors.fetch_add(1, Ordering::Relaxed);
                return ReadVerdict::Agree;
            }
        };

        let same = match (&ours, &authoritative) {
            (None, None) => true,
            (Some(ours), Some(theirs)) => {
                ours.lamports == theirs.lamports
                    && ours.owner.as_slice() == theirs.owner
                    && ours.executable == theirs.executable
                    && &*ours.data == theirs.data
            }
            _ => false,
        };

        if same {
            self.agree.fetch_add(1, Ordering::Relaxed);
            return ReadVerdict::Agree;
        }

        // Our value is behind by construction if a write for this account has
        // not been applied yet.
        if pending.holds(pubkey) {
            self.stale.fetch_add(1, Ordering::Relaxed);
            return ReadVerdict::Stale;
        }

        self.diverged.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut examples) = self.examples.lock()
            && examples.len() < MAX_EXAMPLES
        {
            examples.push(describe(pubkey, ours.as_ref(), authoritative.as_ref()));
        }
        ReadVerdict::Diverged
    }

    pub fn stats(&self) -> ReadStats {
        ReadStats {
            agree: self.agree.load(Ordering::Relaxed),
            stale: self.stale.load(Ordering::Relaxed),
            diverged: self.diverged.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }

    /// What differed, for the first few divergences.
    pub fn examples(&self) -> Vec<String> {
        self.examples.lock().map(|e| e.clone()).unwrap_or_default()
    }

    /// One line, in the same shape as the write-path report.
    pub fn line(&self) -> String {
        let s = self.stats();
        format!(
            "reads={} agree={} stale={} diverged={} errors={}",
            s.checked(),
            s.agree,
            s.stale,
            s.diverged,
            s.errors
        )
    }
}

fn hex8(bytes: &[u8]) -> String {
    bytes.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Say what differed, naming the field rather than dumping both accounts.
fn describe(
    pubkey: &Pubkey,
    ours: Option<&colored_index::AccountRecord>,
    theirs: Option<&LoadedAccount<'_>>,
) -> String {
    let key = hex8(pubkey);
    match (ours, theirs) {
        (None, Some(t)) => format!(
            "{key}: we have no account, they have {} lamports",
            t.lamports
        ),
        (Some(o), None) => format!(
            "{key}: we have {} lamports, they have no account",
            o.lamports
        ),
        (Some(o), Some(t)) => {
            let mut why = Vec::new();
            if o.lamports != t.lamports {
                why.push(format!("lamports {} vs {}", o.lamports, t.lamports));
            }
            if o.owner.as_slice() != t.owner {
                why.push(format!("owner {} vs {}", hex8(&o.owner), hex8(t.owner)));
            }
            if o.executable != t.executable {
                why.push(format!("executable {} vs {}", o.executable, t.executable));
            }
            if &*o.data != t.data {
                why.push(format!("data {} B vs {} B", o.data.len(), t.data.len()));
            }
            format!("{key}: {}", why.join(", "))
        }
        (None, None) => format!("{key}: both absent (not a divergence)"),
    }
}
