//! The ZMQ side: a bounded queue the validator callback pushes to, and one
//! thread that encodes and sends.
//!
//! The validator's transaction-status channel is unbounded, so a slow plugin
//! does not apply backpressure to replay — it grows memory until the node
//! dies. The queue here is therefore bounded and lossy by design: on overflow
//! the message is dropped and counted, and the count is reported in that
//! slot's marker so a subscriber knows its view is incomplete.
//!
//! The socket is `ZMQ_PUB`, which drops on its own high-water mark and has no
//! late-joiner replay. That is the fire-and-forget contract: `seq` and the
//! per-slot markers are how a client detects what it missed.

use crate::{
    config::{PluginConfig, WireFormat},
    event::{self, Header, SlotMarker, TxTransfers},
};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread::JoinHandle,
};

/// One thing to send.
pub enum Outbound {
    /// A transaction's transfers on one topic. `mint` is `None` for SOL.
    Tx {
        mint: Option<String>,
        block_time: Option<i64>,
        unconfirmed: bool,
        tx: Box<TxTransfers>,
    },
    /// End of a slot.
    Marker(Box<SlotMarker>),
}

/// Counters, read by the stats log and by tests.
#[derive(Debug, Default)]
pub struct Counters {
    /// Messages handed to the socket.
    pub sent: AtomicU64,
    /// Messages dropped because the queue was full.
    pub dropped_queue: AtomicU64,
    /// Messages dropped because the socket refused them (`EAGAIN` at SNDHWM).
    pub dropped_socket: AtomicU64,
    /// Messages dropped because encoding failed.
    pub dropped_encode: AtomicU64,
    /// Banks evicted without publishing, because too many were pending.
    pub evicted_banks: AtomicU64,
    /// Transactions dropped because one bank's buffer hit its cap.
    pub dropped_overflow: AtomicU64,
    pub slots_published: AtomicU64,
}

impl Counters {
    pub fn total_dropped(&self) -> u64 {
        self.dropped_queue
            .load(Ordering::Relaxed)
            .saturating_add(self.dropped_socket.load(Ordering::Relaxed))
            .saturating_add(self.dropped_encode.load(Ordering::Relaxed))
            .saturating_add(self.dropped_overflow.load(Ordering::Relaxed))
    }

    pub fn summary(&self) -> String {
        format!(
            "sent={} dropped_queue={} dropped_socket={} dropped_encode={} \
             dropped_overflow={} evicted_banks={} slots={}",
            self.sent.load(Ordering::Relaxed),
            self.dropped_queue.load(Ordering::Relaxed),
            self.dropped_socket.load(Ordering::Relaxed),
            self.dropped_encode.load(Ordering::Relaxed),
            self.dropped_overflow.load(Ordering::Relaxed),
            self.evicted_banks.load(Ordering::Relaxed),
            self.slots_published.load(Ordering::Relaxed),
        )
    }
}

/// Handle held by the plugin: push messages, read counters, shut down.
pub struct Publisher {
    tx: Sender<Outbound>,
    counters: Arc<Counters>,
    worker: Option<JoinHandle<()>>,
}

impl Publisher {
    /// Bind the PUB socket and start the sender thread.
    ///
    /// Binding happens on the worker thread because a `zmq::Socket` is not
    /// `Send`; the bind result is handed back over a one-shot channel so a bad
    /// endpoint still fails `on_load` rather than being discovered later.
    pub fn start(cfg: &PluginConfig) -> Result<Self, PublishError> {
        let (tx, rx) = bounded::<Outbound>(cfg.queue_capacity);
        let counters = Arc::new(Counters::default());
        let (ready_tx, ready_rx) = bounded::<Result<(), String>>(1);

        let endpoint = cfg.endpoint.clone();
        let sndhwm = cfg.sndhwm;
        let format = cfg.wire_format;
        let worker_counters = Arc::clone(&counters);

        let worker = std::thread::Builder::new()
            .name("zmqXferPub".to_string())
            .spawn(move || {
                let socket = match bind(&endpoint, sndhwm) {
                    Ok(s) => {
                        let _ = ready_tx.send(Ok(()));
                        s
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                run(socket, rx, format, worker_counters);
            })
            .map_err(|e| PublishError::Thread(e.to_string()))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                counters,
                worker: Some(worker),
            }),
            Ok(Err(e)) => Err(PublishError::Bind(e)),
            Err(_) => Err(PublishError::Bind("sender thread died on startup".into())),
        }
    }

    /// Enqueue without blocking. Returns false if the message was dropped.
    #[must_use]
    pub fn try_send(&self, msg: Outbound) -> bool {
        match self.tx.try_send(msg) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.counters.dropped_queue.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.counters.dropped_queue.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }
}

impl std::fmt::Debug for Publisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Publisher")
            .field("queued", &self.tx.len())
            .field("counters", &self.counters.summary())
            .finish()
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        // Dropping the sender closes the channel, which ends `run`'s loop
        // after it drains what is queued.
        let (dead, _) = bounded::<Outbound>(1);
        let live = std::mem::replace(&mut self.tx, dead);
        drop(live);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn bind(endpoint: &str, sndhwm: i32) -> Result<zmq::Socket, zmq::Error> {
    let ctx = zmq::Context::new();
    let socket = ctx.socket(zmq::PUB)?;
    socket.set_sndhwm(sndhwm)?;
    // Discard anything still queued when the socket closes; a validator
    // shutting down should not wait on a subscriber.
    socket.set_linger(0)?;
    socket.bind(endpoint)?;
    Ok(socket)
}

/// Sender loop: drain the queue, encode, send with `DONTWAIT`.
fn run(socket: zmq::Socket, rx: Receiver<Outbound>, format: WireFormat, counters: Arc<Counters>) {
    let mut seq: u64 = 0;
    // Set on the next message after anything was dropped, so a subscriber can
    // see a gap even if it missed the slot marker that reports the count.
    let mut after_drop = false;

    for msg in rx.iter() {
        seq = seq.saturating_add(1);
        let (topic, mut flags, slot, block_time, payload) = match encode(&msg, format) {
            Ok(parts) => parts,
            Err(e) => {
                counters.dropped_encode.fetch_add(1, Ordering::Relaxed);
                after_drop = true;
                log::warn!("zmq-transfers: dropping message, encode failed: {e}");
                continue;
            }
        };
        if after_drop {
            flags |= event::flags::AFTER_DROP;
        }

        let header = Header::new(seq, slot, block_time, flags).encode();
        match send_multipart(&socket, topic.as_bytes(), &header, &payload) {
            Ok(()) => {
                counters.sent.fetch_add(1, Ordering::Relaxed);
                after_drop = false;
                if flags & event::flags::SLOT_MARKER != 0 {
                    counters.slots_published.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(e) => {
                counters.dropped_socket.fetch_add(1, Ordering::Relaxed);
                after_drop = true;
                // At SNDHWM this is the expected, designed-for case, so it is
                // debug rather than warn: warning on every drop would itself
                // become the bottleneck.
                log::debug!("zmq-transfers: send failed on topic {topic}: {e}");
            }
        }
    }
}

/// Send the three frames. A partial send cannot be retried usefully, so a
/// failure mid-message abandons it; the subscriber sees the `seq` gap.
fn send_multipart(
    socket: &zmq::Socket,
    topic: &[u8],
    header: &[u8],
    payload: &[u8],
) -> Result<(), zmq::Error> {
    socket.send(topic, zmq::SNDMORE | zmq::DONTWAIT)?;
    socket.send(header, zmq::SNDMORE | zmq::DONTWAIT)?;
    socket.send(payload, zmq::DONTWAIT)?;
    Ok(())
}

type Encoded = (String, u16, u64, Option<i64>, Vec<u8>);

fn encode(msg: &Outbound, format: WireFormat) -> Result<Encoded, String> {
    match msg {
        Outbound::Tx {
            mint,
            block_time,
            unconfirmed,
            tx,
        } => {
            let topic = match mint {
                Some(m) => format!("{}{m}/", event::TOPIC_SPL_PREFIX),
                None => event::TOPIC_SOL.to_string(),
            };
            let flags = if *unconfirmed {
                event::flags::UNCONFIRMED
            } else {
                0
            };
            let payload = encode_payload(tx.as_ref(), format)?;
            Ok((topic, flags, tx.slot, *block_time, payload))
        }
        Outbound::Marker(marker) => {
            let payload = encode_payload(marker.as_ref(), format)?;
            Ok((
                event::TOPIC_SLOT.to_string(),
                event::flags::SLOT_MARKER,
                marker.slot,
                marker.block_time,
                payload,
            ))
        }
    }
}

fn encode_payload<T: serde::Serialize>(value: &T, format: WireFormat) -> Result<Vec<u8>, String> {
    match format {
        // `to_vec_named` keeps field names, so a subscriber does not have to
        // track field order across schema versions.
        WireFormat::Msgpack => rmp_serde::to_vec_named(value).map_err(|e| e.to_string()),
        WireFormat::Json => serde_json::to_vec(value).map_err(|e| e.to_string()),
    }
}

/// Decode a payload produced by [`encode_payload`]. Used by the test
/// subscriber and by the round-trip tests.
pub fn decode_payload<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    format: WireFormat,
) -> Result<T, String> {
    match format {
        WireFormat::Msgpack => rmp_serde::from_slice(bytes).map_err(|e| e.to_string()),
        WireFormat::Json => serde_json::from_slice(bytes).map_err(|e| e.to_string()),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("cannot bind ZMQ socket: {0}")]
    Bind(String),
    #[error("cannot start publisher thread: {0}")]
    Thread(String),
}
