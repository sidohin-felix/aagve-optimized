//! `zmq-transfers` — an Agave Geyser plugin that publishes finalized SOL,
//! SPL Token and Token-2022 transfers on a ZMQ `PUB` socket and stores
//! nothing.
//!
//! # How it works
//!
//! The validator calls [`GeyserPlugin::notify_transaction_for_bank`] after
//! each transaction is replayed, with the full transaction and the
//! `TransactionStatusMeta` the runtime built. Transfers are extracted there
//! and buffered against the `bank_id` that produced them. When that bank is
//! reported `Rooted` — finalized, under Alpenglow — the buffer is handed to a
//! sender thread; when it is reported `Dead`, the buffer is dropped. A
//! subscriber therefore never sees a transaction from an abandoned fork.
//!
//! # What it guarantees
//!
//! Nothing, by design. `PUB` drops when its high-water mark is reached and has
//! no replay for late joiners; the queue between the callback and the socket is
//! bounded and also drops. Replay is never blocked for the sake of a
//! subscriber. Every message carries a monotonic `seq`, and each slot ends with
//! a marker giving the `seq` range and the number dropped, so a client can
//! always tell what it missed and refetch it over RPC.
//!
//! # Rules this plugin lives by
//!
//! It runs in the validator's own process, so it must not block and must not
//! panic. Both the callback path and the sender thread are written to drop work
//! rather than stall, and every fallible conversion returns `Ok(())` to the
//! validator after logging.

pub mod adapter;
pub mod config;
pub mod event;
pub mod extract;
pub mod programs;
pub mod publisher;
pub mod view;

use agave_geyser_plugin_interface::geyser_plugin_interface::{
    GeyserPlugin, GeyserPluginError, ReplicaBlockInfoVersions, ReplicaTransactionInfoVersions,
    Result as PluginResult, SlotStatus,
};
use solana_clock::{BankId, Slot};

use config::{Document, PluginConfig};
use event::{SlotMarker, TxTransfers};
use extract::ExtractOptions;
use publisher::{Counters, Outbound, Publisher};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

/// A transaction's transfers on one topic, waiting for its bank to finalize.
struct Pending {
    mint: Option<String>,
    tx: Box<TxTransfers>,
}

/// Everything buffered for one bank.
#[derive(Default)]
struct BankBuffer {
    slot: Slot,
    messages: Vec<Pending>,
    /// Transactions that were examined and carried nothing to publish.
    skipped: u64,
    /// Transactions dropped because this buffer hit its cap.
    dropped: u64,
}

pub struct ZmqTransfers {
    config: Option<PluginConfig>,
    publisher: Option<Publisher>,
    /// Buffered banks, keyed by `bank_id`. A `Mutex` rather than a lock-free
    /// map because the critical sections are short and the contention is a
    /// handful of replay threads, not thousands.
    pending: Mutex<HashMap<BankId, BankBuffer>>,
    /// Block times learned from `notify_block_metadata_for_bank`, keyed by slot.
    block_times: Mutex<HashMap<Slot, i64>>,
    counters: Option<std::sync::Arc<Counters>>,
    slots_seen: AtomicU64,
}

impl std::fmt::Debug for ZmqTransfers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZmqTransfers")
            .field("endpoint", &self.config.as_ref().map(|c| &c.endpoint))
            .finish_non_exhaustive()
    }
}

impl Default for ZmqTransfers {
    fn default() -> Self {
        Self::new()
    }
}

impl ZmqTransfers {
    pub fn new() -> Self {
        Self {
            config: None,
            publisher: None,
            pending: Mutex::new(HashMap::new()),
            block_times: Mutex::new(HashMap::new()),
            counters: None,
            slots_seen: AtomicU64::new(0),
        }
    }

    fn cfg(&self) -> Option<&PluginConfig> {
        self.config.as_ref()
    }

    /// Hand a bank's buffer to the sender thread and emit its slot marker.
    fn flush(&self, bank_id: BankId, slot: Slot, unconfirmed: bool) {
        let (publisher, cfg) = match (self.publisher.as_ref(), self.cfg()) {
            (Some(p), Some(c)) => (p, c),
            _ => return,
        };

        let buffer = match self.pending.lock() {
            Ok(mut map) => map.remove(&bank_id),
            Err(e) => {
                // A poisoned lock means another thread panicked while holding
                // it. Recover rather than propagate: a panic here would take
                // the validator down.
                log::error!("zmq-transfers: pending lock poisoned, recovering: {e}");
                e.into_inner().remove(&bank_id)
            }
        };
        let buffer = match buffer {
            Some(b) => b,
            None => return,
        };

        let block_time = self.block_time(slot);
        let before = publisher.counters().sent.load(Ordering::Relaxed);
        let mut dropped = buffer.dropped;
        let mut published = 0u64;

        for Pending { mint, tx } in buffer.messages {
            let ok = publisher.try_send(Outbound::Tx {
                mint,
                block_time,
                unconfirmed,
                tx,
            });
            if ok {
                published = published.saturating_add(1);
            } else {
                dropped = dropped.saturating_add(1);
            }
        }

        let seq_first = before.saturating_add(1);
        let seq_last = before.saturating_add(published);
        let _ = publisher.try_send(Outbound::Marker(Box::new(SlotMarker {
            slot,
            block_time,
            published,
            skipped: buffer.skipped,
            dropped,
            seq_first,
            seq_last,
        })));

        self.forget_block_time(slot);
        self.maybe_log_stats(cfg);
    }

    /// Drop a dead bank's buffer without publishing.
    fn discard(&self, bank_id: BankId) {
        let mut map = match self.pending.lock() {
            Ok(m) => m,
            Err(e) => e.into_inner(),
        };
        map.remove(&bank_id);
    }

    fn block_time(&self, slot: Slot) -> Option<i64> {
        match self.block_times.lock() {
            Ok(m) => m.get(&slot).copied(),
            Err(e) => e.into_inner().get(&slot).copied(),
        }
    }

    fn forget_block_time(&self, slot: Slot) {
        let mut map = match self.block_times.lock() {
            Ok(m) => m,
            Err(e) => e.into_inner(),
        };
        map.remove(&slot);
        // A slot whose bank died never gets flushed, so prune anything far
        // behind rather than let the map grow for the life of the process.
        if map.len() > 1024 {
            map.retain(|s, _| s.saturating_add(512) >= slot);
        }
    }

    fn maybe_log_stats(&self, cfg: &PluginConfig) {
        if cfg.stats_every_slots == 0 {
            return;
        }
        let n = self
            .slots_seen
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if n.is_multiple_of(cfg.stats_every_slots) {
            if let Some(counters) = self.counters.as_ref() {
                let pending = self.pending.lock().map(|m| m.len()).unwrap_or(0);
                log::info!(
                    "zmq-transfers: {} pending_banks={pending}",
                    counters.summary()
                );
            }
        }
    }

    /// Evict the oldest banks if too many are waiting for finalization.
    ///
    /// Under normal operation a few banks are unrooted at any moment. A large
    /// number means `Rooted`/`Dead` notifications stopped arriving, and
    /// without a cap the buffer would grow until the node is killed. Evicting
    /// silently loses those transactions, so it is counted and logged.
    fn evict_if_needed(&self, map: &mut HashMap<BankId, BankBuffer>, limit: usize) {
        if map.len() <= limit {
            return;
        }
        let mut by_slot: Vec<(BankId, Slot)> = map.iter().map(|(id, b)| (*id, b.slot)).collect();
        by_slot.sort_unstable_by_key(|(_, slot)| *slot);
        let excess = map.len().saturating_sub(limit);
        for (bank_id, slot) in by_slot.into_iter().take(excess) {
            map.remove(&bank_id);
            if let Some(counters) = self.counters.as_ref() {
                counters.evicted_banks.fetch_add(1, Ordering::Relaxed);
            }
            log::warn!(
                "zmq-transfers: evicted unfinalized bank {bank_id} at slot {slot}; \
                 {} banks pending, limit {limit}",
                map.len()
            );
        }
    }
}

impl GeyserPlugin for ZmqTransfers {
    fn name(&self) -> &'static str {
        "zmq-transfers"
    }

    fn on_load(&mut self, config_file: &str, is_reload: bool) -> PluginResult<()> {
        // Agave passes the path it was given in --geyser-plugin-config. That
        // file is the whole config document; the plugin takes its own section
        // and ignores the rest.
        let cfg = Document::load(config_file)
            .map_err(|e| GeyserPluginError::ConfigFileReadError { msg: e.to_string() })?
            .plugin;

        let publisher = Publisher::start(&cfg).map_err(|e| {
            GeyserPluginError::Custom(Box::new(std::io::Error::other(e.to_string())))
        })?;

        log::info!(
            "zmq-transfers: bound {} format={:?} mints={} publish_sol={} \
             publish_unconfirmed={} reload={is_reload}",
            cfg.endpoint,
            cfg.wire_format,
            if cfg.mints.is_empty() {
                "<all>".to_string()
            } else {
                cfg.mints.join(",")
            },
            cfg.publish_sol,
            cfg.publish_unconfirmed,
        );

        self.counters = Some(std::sync::Arc::clone(publisher.counters()));
        self.publisher = Some(publisher);
        self.config = Some(cfg);
        Ok(())
    }

    fn on_unload(&mut self) {
        if let Some(counters) = self.counters.as_ref() {
            log::info!("zmq-transfers: unloading, {}", counters.summary());
        }
        // Dropping the publisher drains the queue and joins the sender thread.
        self.publisher = None;
        self.config = None;
    }

    fn transaction_notifications_enabled(&self) -> bool {
        true
    }

    /// Account notifications are the most expensive hook the validator offers
    /// and this plugin needs none of them: balance changes arrive with the
    /// transaction.
    fn account_data_notifications_enabled(&self) -> bool {
        false
    }

    fn account_data_snapshot_notifications_enabled(&self) -> bool {
        false
    }

    fn entry_notifications_enabled(&self) -> bool {
        false
    }

    fn block_footer_notifications_enabled(&self) -> bool {
        false
    }

    fn contact_info_notifications_enabled(&self) -> bool {
        false
    }

    fn deshred_transaction_notifications_enabled(&self) -> bool {
        false
    }

    fn notify_transaction_for_bank(
        &self,
        transaction: ReplicaTransactionInfoVersions,
        slot: Slot,
        bank_id: BankId,
    ) -> PluginResult<()> {
        let cfg = match self.cfg() {
            Some(c) => c,
            None => return Ok(()),
        };

        let v5 = match adapter::as_v5(&transaction) {
            Some(v) => v,
            None => return Ok(()),
        };

        // Vote transactions never carry token balances, so the token-program
        // test below already excludes them. When the older V0_0_4 payload is
        // in use the explicit flag is a cheaper check, so use it first.
        if v5.is_vote == Some(true) {
            return Ok(());
        }

        let wants_sol = cfg.publish_sol;
        if !wants_sol && !adapter::touches_token_program(&v5) {
            return Ok(());
        }

        let mut scratch = adapter::Scratch::default();
        // SAFETY-free borrow juggling: `scratch` and `v5` both live until the
        // end of this function, and `view` borrows from both.
        let view = adapter::to_view(&v5, slot, &mut scratch, cfg.decode_instructions);
        let messages = extract::extract(&view, &ExtractOptions::from(cfg));

        let mut map = match self.pending.lock() {
            Ok(m) => m,
            Err(e) => {
                log::error!("zmq-transfers: pending lock poisoned, recovering");
                e.into_inner()
            }
        };

        let buffer = map.entry(bank_id).or_insert_with(|| BankBuffer {
            slot,
            ..Default::default()
        });
        buffer.slot = slot;

        if messages.is_empty() {
            buffer.skipped = buffer.skipped.saturating_add(1);
        }
        for (mint, tx) in messages {
            if buffer.messages.len() >= cfg.max_pending_messages_per_bank {
                buffer.dropped = buffer.dropped.saturating_add(1);
                if let Some(counters) = self.counters.as_ref() {
                    counters.dropped_overflow.fetch_add(1, Ordering::Relaxed);
                }
                break;
            }
            buffer.messages.push(Pending {
                mint,
                tx: Box::new(tx),
            });
        }

        self.evict_if_needed(&mut map, cfg.max_pending_banks);

        // Nothing is sent from here, even with `publish_unconfirmed`: flushing
        // per transaction would emit one slot marker per transaction. The
        // flush point is a bank status, in `update_bank_status`.
        Ok(())
    }

    fn update_bank_status(
        &self,
        slot: Slot,
        _parent: Option<u64>,
        status: &SlotStatus,
        bank_id: BankId,
    ) -> PluginResult<()> {
        let publish_unconfirmed = self.cfg().is_some_and(|c| c.publish_unconfirmed);
        match status {
            // Under Alpenglow a rooted slot is a finalized one, carried by the
            // block footer's finalization certificate.
            SlotStatus::Rooted => self.flush(bank_id, slot, false),
            SlotStatus::Processed if publish_unconfirmed => self.flush(bank_id, slot, true),
            SlotStatus::Dead(reason) => {
                log::debug!("zmq-transfers: dropping dead bank {bank_id} at slot {slot}: {reason}");
                self.discard(bank_id);
            }
            _ => {}
        }
        Ok(())
    }

    fn notify_block_metadata_for_bank(
        &self,
        blockinfo: ReplicaBlockInfoVersions,
        _bank_id: BankId,
    ) -> PluginResult<()> {
        let ReplicaBlockInfoVersions::V0_0_5(info) = blockinfo;
        if let Some(block_time) = info.block_time {
            let mut map = match self.block_times.lock() {
                Ok(m) => m,
                Err(e) => e.into_inner(),
            };
            map.insert(info.slot, block_time);
        }
        Ok(())
    }
}

/// # Safety
///
/// The validator calls this once per configured plugin and takes ownership of
/// the returned box, which it leaks for the life of the process. The pointer
/// must come from `Box::into_raw` on a `GeyserPlugin` built by this crate.
#[no_mangle]
#[allow(improper_ctypes_definitions)]
pub unsafe extern "C" fn _create_plugin() -> *mut dyn GeyserPlugin {
    let plugin: Box<dyn GeyserPlugin> = Box::new(ZmqTransfers::new());
    Box::into_raw(plugin)
}
