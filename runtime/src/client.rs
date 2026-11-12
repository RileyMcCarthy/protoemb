//! Protocol client — request/response orchestration over a transport.
//!
//! The [`Client`] manages the full lifecycle:
//! 1. Accept read/write requests into a [`PriorityQueue`]
//! 2. Send one message at a time on the wire
//! 3. Parse incoming bytes via [`FrameParser`]
//! 4. Match responses to the pending request by command **and** reply kind
//!    (READ and query expect DATA, WRITE expects ACK, NACK ends any of them)
//! 5. Emit parsed events via a callback
//!
//! The client runs a **single-threaded poll loop** — call [`Client::poll`]
//! from your event loop, or use [`Client::run`] to spin in a dedicated thread.
//!
//! This module is protocol-agnostic: it works with raw `u8` command IDs
//! and `Vec<u8>` payloads. Project-specific decoding happens in the caller.

use std::io;
use std::time::Duration;

// `Instant` needs a monotonic clock. On wasm32 `std::time::Instant` panics, so
// use `web_time::Instant` (backed by `performance.now()`) there instead.
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use protoemb_framing::{self, build_read_frame, build_write_frame, FrameParser, ParsedFrame};

use crate::queue::{ExpectedReply, Priority, PriorityQueue, QueuedMessage};
use crate::storage::DataStore;
use crate::transport::Transport;

/// Default timeout for pending responses (ms).
const DEFAULT_TIMEOUT_MS: u64 = 2000;

/// Read buffer size for serial reads.
const READ_BUF_SIZE: usize = 4096;

/// Events emitted by the client to the caller.
///
/// On wasm the enum is serialized to a tagged JS object (`{ event, ... }`)
/// via `serde-wasm-bindgen`, matching the shape the TypeScript layer expects.
#[derive(Debug, Clone)]
#[cfg_attr(target_arch = "wasm32", derive(serde::Serialize))]
#[cfg_attr(target_arch = "wasm32", serde(tag = "event", rename_all = "lowercase"))]
pub enum Event {
    /// ACK received for a write command.
    Ack { command: u8 },
    /// NACK received for a command, with the device's reason code (a value
    /// from the protocol's NACK reason table).
    Nack { command: u8, reason: u8 },
    /// DATA response received (command + decoded payload bytes).
    Data {
        command: u8,
        // serialize as a JS `Uint8Array` (not a boxed `number[]`) on wasm — far
        // cheaper to marshal at the ~100 Hz sample rate.
        #[cfg_attr(target_arch = "wasm32", serde(with = "serde_bytes"))]
        payload: Vec<u8>,
    },
    /// Unsolicited NOTIFICATION received.
    Notification {
        #[cfg_attr(target_arch = "wasm32", serde(with = "serde_bytes"))]
        payload: Vec<u8>,
    },
    /// The pending request timed out waiting for a response.
    Timeout {
        #[cfg_attr(target_arch = "wasm32", serde(with = "serde_bytes"))]
        frame: Vec<u8>,
    },
    /// Transport error occurred.
    Error { message: String },
}

/// Configuration for the client.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Timeout for pending responses. A periodic read registered with
    /// [`Client::register_periodic_with_timeout`] uses its own timeout instead.
    pub response_timeout: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            response_timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }
}

/// Protocol client that orchestrates request/response communication
/// over a [`Transport`] using the ProtoEmb framing layer.
pub struct Client {
    transport: Box<dyn Transport>,
    parser: FrameParser,
    queue: PriorityQueue,
    config: ClientConfig,

    /// The frame currently in-flight (waiting for response).
    pending: Option<PendingRequest>,

    /// Per-command periodic read scheduling.
    periodic: Vec<PeriodicEntry>,

    /// Storage for periodic data responses.
    store: DataStore,
}

struct PendingRequest {
    frame: Vec<u8>,
    command: u8,
    sent_at: Instant,
    /// How long to wait for the response before giving up on it.
    timeout: Duration,
    /// The reply kind that completes this request (a NACK completes any).
    expect: ExpectedReply,
}

/// A periodic read registration.
struct PeriodicEntry {
    /// Command ID to read.
    command: u8,
    /// Interval between reads.
    interval: Duration,
    /// Coalesce key for the priority queue.
    coalesce_key: String,
    /// When the next read is due. Advanced by `interval` on a fixed grid, so
    /// lateness in when `poll` is called does not accumulate into the rate.
    next_due: Option<Instant>,
    /// Response timeout for these reads; `None` uses the client's.
    response_timeout: Option<Duration>,
}

impl Client {
    /// Create a new client with the given transport and default config.
    pub fn new(transport: Box<dyn Transport>) -> Self {
        Self::with_config(transport, ClientConfig::default())
    }

    /// Create a new client with custom configuration.
    pub fn with_config(transport: Box<dyn Transport>, config: ClientConfig) -> Self {
        Self {
            transport,
            parser: FrameParser::new(),
            queue: PriorityQueue::new(),
            config,
            pending: None,
            periodic: Vec::new(),
            store: DataStore::new(),
        }
    }

    /// Enqueue a READ request for the given command ID.
    ///
    /// - `command`: the read command byte
    /// - `priority`: HIGH for on-demand, LOW for periodic polling
    /// - `coalesce_key`: if set, replaces any queued message with the same key
    pub fn read(&mut self, command: u8, priority: Priority, coalesce_key: Option<String>) {
        let frame = build_read_frame(command);
        self.queue.push(QueuedMessage {
            frame,
            priority,
            coalesce_key,
            response_timeout: None,
            expect: ExpectedReply::Data,
        });
    }

    /// Enqueue a WRITE request for the given command ID with payload data.
    ///
    /// Writes are always HIGH priority. The write completes on a matching
    /// ACK or NACK; a DATA frame for the same command does not complete it
    /// (it is a late reply to an earlier read). For a WRITE frame the device
    /// answers with DATA, use [`Client::query`].
    pub fn write(&mut self, command: u8, data: &[u8]) {
        self.push_write(command, data, ExpectedReply::Ack);
    }

    /// Enqueue a query: a WRITE frame carrying a request payload that the
    /// device answers with DATA (or NACK), e.g. a chunked file download.
    ///
    /// Queries are HIGH priority like writes, and complete on a matching DATA
    /// or NACK. A matching ACK does not complete a query.
    pub fn query(&mut self, command: u8, data: &[u8]) {
        self.push_write(command, data, ExpectedReply::Data);
    }

    fn push_write(&mut self, command: u8, data: &[u8], expect: ExpectedReply) {
        let frame = build_write_frame(command, data);
        self.queue.push(QueuedMessage {
            frame,
            priority: Priority::High,
            coalesce_key: None,
            response_timeout: None,
            expect,
        });
    }

    /// Perform one poll cycle:
    /// 1. Read available bytes from transport and parse frames
    /// 2. Check for response timeout
    /// 3. Enqueue any due periodic reads
    /// 4. Send next queued message if nothing is pending
    ///
    /// Returns a vector of events that occurred during this poll.
    /// Call this repeatedly from your event loop.
    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = Vec::new();

        // ── 1. Read incoming bytes and parse frames ──
        // Drain everything available this cycle (loop until a short read). A
        // single fixed read left a backlog if the input arrived faster than the
        // poll cadence (e.g. a throttled background tab on the wasm transport) —
        // the deque then grew and bled off slowly. Reads are non-blocking
        // (Ok(0) on no-data/timeout), so this never stalls the poll.
        let mut buf = [0u8; READ_BUF_SIZE];
        loop {
            match self.transport.read(&mut buf) {
                Ok(0) => break, // nothing more available
                Ok(n) => {
                    let frames = self.parser.feed_bytes(&buf[..n]);
                    for frame in frames {
                        let event = self.handle_frame(frame);
                        events.push(event);
                    }
                    if n < buf.len() {
                        break; // partial fill ⇒ input drained
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
                Err(e) => {
                    events.push(Event::Error {
                        message: format!("Transport read error: {}", e),
                    });
                    break;
                }
            }
        }

        // ── 2. Check for response timeout ──
        // A timeout ends the exchange. Whatever frame the parser is part-way
        // through is the rest of that exchange (a reply that lost bytes on the
        // wire), so it is dropped with it: the next request's reply starts on
        // a parser waiting for a sync byte.
        if let Some(ref pending) = self.pending {
            if pending.sent_at.elapsed() >= pending.timeout {
                let frame = pending.frame.clone();
                log::warn!("Response timeout — clearing pending flag");
                self.pending = None;
                self.parser.reset();
                events.push(Event::Timeout { frame });
            }
        }

        // ── 3. Enqueue due periodic reads ──
        self.enqueue_periodic();

        // ── 4. Flush next queued message ──
        self.try_flush(&mut events);

        events
    }

    /// Handle a parsed frame, match it to the pending request, and emit an event.
    ///
    /// A reply clears `pending` only when both its command and its kind fit
    /// the in-flight request: DATA completes a READ or query, ACK completes a
    /// WRITE, and NACK completes any of them. A DATA with the right command
    /// but the wrong kind (a late reply to a timed-out read on a command ID
    /// that is also written) is handled like a late DATA for another command.
    fn handle_frame(&mut self, frame: ParsedFrame) -> Event {
        match frame {
            ParsedFrame::Ack(cmd) => {
                if let Some((expected, expect)) = self.pending.as_ref().map(|p| (p.command, p.expect)) {
                    if expected != cmd {
                        return Event::Error {
                            message: format!(
                                "Mismatched ACK command: expected {}, got {}",
                                expected, cmd
                            ),
                        };
                    }
                    if expect != ExpectedReply::Ack {
                        return Event::Error {
                            message: format!(
                                "Unexpected ACK for command {}: awaiting DATA",
                                cmd
                            ),
                        };
                    }
                    self.pending = None;
                }
                Event::Ack { command: cmd }
            }
            ParsedFrame::Nack { command: cmd, reason } => {
                if let Some(expected) = self.pending.as_ref().map(|p| p.command) {
                    if expected != cmd {
                        return Event::Error {
                            message: format!(
                                "Mismatched NACK command: expected {}, got {}",
                                expected, cmd
                            ),
                        };
                    }
                    // A NACK ends a READ, WRITE or query alike: the device
                    // rejected the request, so no other reply is coming.
                    self.pending = None;
                }
                Event::Nack { command: cmd, reason }
            }
            ParsedFrame::Data { command, payload } => {
                if let Some(ref pending_req) = self.pending {
                    let completes =
                        pending_req.command == command && pending_req.expect == ExpectedReply::Data;
                    if !completes {
                        // Usually a late periodic DATA after we timed out the prior read and
                        // advanced the queue — still useful for registered ring buffers. That
                        // includes a WRITE on the same command ID, which waits for its ACK.
                        if self.store.is_registered(command) {
                            self.store.store(command, payload.clone());
                            return Event::Data { command, payload };
                        }
                        let message = if pending_req.command != command {
                            format!(
                                "Mismatched DATA command: expected {}, got {}",
                                pending_req.command, command
                            )
                        } else {
                            format!("Unexpected DATA for command {}: awaiting ACK", command)
                        };
                        return Event::Error { message };
                    }
                    self.pending = None;
                }

                // Auto-store if this command has registered storage
                if self.store.is_registered(command) {
                    self.store.store(command, payload.clone());
                }
                Event::Data { command, payload }
            }
            ParsedFrame::Notification(payload) => Event::Notification { payload },
        }
    }

    /// If nothing is pending, send the next queued message.
    fn try_flush(&mut self, events: &mut Vec<Event>) {
        if self.pending.is_some() {
            return;
        }

        if let Some(msg) = self.queue.pop() {
            match self.transport.write_all(&msg.frame) {
                Ok(()) => {
                    let command = msg.frame.get(2).copied().unwrap_or_default();
                    self.pending = Some(PendingRequest {
                        frame: msg.frame,
                        command,
                        sent_at: Instant::now(),
                        timeout: msg.response_timeout.unwrap_or(self.config.response_timeout),
                        expect: msg.expect,
                    });
                }
                Err(e) => {
                    events.push(Event::Error {
                        message: format!("Transport write error: {}", e),
                    });
                }
            }
        }
    }

    /// Get a reference to the priority queue (for inspection/stats).
    pub fn queue(&self) -> &PriorityQueue {
        &self.queue
    }

    /// Clear all queued messages.
    pub fn clear_queue(&mut self) {
        self.queue.clear();
    }

    /// Whether a request is currently in-flight awaiting a response.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Get the transport name (e.g. serial port path).
    pub fn transport_name(&self) -> &str {
        self.transport.name()
    }

    // ── Periodic read scheduling ──

    /// Register a command for automatic periodic reading.
    ///
    /// - `command`: command ID to read periodically
    /// - `interval`: time between reads
    /// - `storage_count`: number of DATA payloads to retain in the ring buffer
    ///
    /// The client will automatically enqueue LOW-priority read requests
    /// at the given interval, with coalescing to avoid queue buildup.
    /// Incoming DATA responses are stored in a ring buffer of `storage_count`
    /// entries, queryable via [`Client::store`].
    ///
    /// The reads wait the client's [`ClientConfig::response_timeout`] for a
    /// response; use [`Client::register_periodic_with_timeout`] to wait less.
    pub fn register_periodic(&mut self, command: u8, interval: Duration, storage_count: usize) {
        self.add_periodic(command, interval, storage_count, None);
    }

    /// Like [`Client::register_periodic`], but each read gives up after
    /// `response_timeout` instead of the client's (usually much longer) one.
    ///
    /// The link is stop-and-wait, so a read the device never answers blocks
    /// every other request until it times out. A short timeout on frequent
    /// reads turns one lost exchange into a short gap; writes and on-demand
    /// reads keep the client's timeout, so a slow write is not cut short.
    /// Keep `response_timeout` above the device's worst reply latency, and
    /// above its partial-frame timeout so a resend lands on a reset parser.
    pub fn register_periodic_with_timeout(
        &mut self,
        command: u8,
        interval: Duration,
        storage_count: usize,
        response_timeout: Duration,
    ) {
        self.add_periodic(command, interval, storage_count, Some(response_timeout));
    }

    fn add_periodic(
        &mut self,
        command: u8,
        interval: Duration,
        storage_count: usize,
        response_timeout: Option<Duration>,
    ) {
        // Remove any existing registration for this command
        self.periodic.retain(|e| e.command != command);

        let coalesce_key = format!("periodic_{}", command);
        self.periodic.push(PeriodicEntry {
            command,
            interval,
            coalesce_key,
            next_due: None,
            response_timeout,
        });

        // Register storage
        self.store.register(command, storage_count);
    }

    /// Unregister a command from periodic reading.
    ///
    /// Storage is preserved — call [`DataStore::clear_all`] on the store
    /// if you want to discard stored data.
    pub fn unregister_periodic(&mut self, command: u8) {
        self.periodic.retain(|e| e.command != command);
    }

    /// Enqueue reads for any periodic entries that are due.
    fn enqueue_periodic(&mut self) {
        self.enqueue_periodic_at(Instant::now());
    }

    /// Reads are due on a fixed grid, `interval` apart, so a read enqueued late
    /// (`poll` runs on a coarse tick) leaves the next one due on schedule rather
    /// than `interval` after the late one, and the rate holds at 1/`interval`.
    /// After a stall longer than one interval the grid restarts from `now`, so
    /// the missed reads are not sent back to back.
    fn enqueue_periodic_at(&mut self, now: Instant) {
        for entry in &mut self.periodic {
            let due = match entry.next_due {
                Some(next) => now >= next,
                None => true, // First time — immediately due
            };
            if due {
                let next = entry.next_due.map_or(now, |n| n + entry.interval);
                entry.next_due = Some(if now >= next { now + entry.interval } else { next });
                let frame = build_read_frame(entry.command);
                self.queue.push(QueuedMessage {
                    frame,
                    priority: Priority::Low,
                    coalesce_key: Some(entry.coalesce_key.clone()),
                    response_timeout: entry.response_timeout,
                    expect: ExpectedReply::Data,
                });
            }
        }
    }

    // ── Data store access ──

    /// Get a reference to the data store (for reading stored periodic data).
    pub fn store(&self) -> &DataStore {
        &self.store
    }

    /// Get a mutable reference to the data store.
    pub fn store_mut(&mut self) -> &mut DataStore {
        &mut self.store
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::MemoryTransport;
    use protoemb_framing::ParsedFrame;

    #[test]
    fn test_write_enqueues_and_sends() {
        let transport = Box::new(MemoryTransport::new());
        // We need to inspect tx after the client uses it.
        // Since Client owns the transport, we'll check via poll behavior.
        let mut client = Client::new(transport);

        client.write(0x03, &[0xAA, 0xBB]);
        assert!(!client.queue().is_empty() || client.is_pending());

        // Poll should send the message
        let events = client.poll();
        assert!(client.is_pending());
        // No events yet (no response)
        assert!(events.is_empty());
    }

    #[test]
    fn test_read_enqueue() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        client.read(0x01, Priority::Low, Some("sample".to_string()));
        client.read(0x02, Priority::High, None);

        // High goes first
        let events = client.poll();
        assert!(client.is_pending());
        assert!(events.is_empty());
    }

    #[test]
    fn test_priority_ordering() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        // Enqueue low, then high
        client.read(0x00, Priority::Low, Some("sample".to_string()));
        client.read(0x01, Priority::High, None);

        // First poll sends high-priority
        client.poll();
        assert!(client.is_pending());

        // Queue should have the low-priority one left
        assert_eq!(client.queue().low_len(), 1);
        assert_eq!(client.queue().high_len(), 0);
    }

    #[test]
    fn test_register_periodic_enqueues_reads() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        // Register command 0 at 100ms interval with 10-entry storage
        client.register_periodic(0, Duration::from_millis(100), 10);

        // First poll should enqueue and send a periodic read
        let _events = client.poll();
        assert!(client.is_pending());

        // Storage should be registered
        assert!(client.store().is_registered(0));
    }

    #[test]
    fn test_periodic_data_auto_stored() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        // Register storage for command 5 (without periodic — just storage)
        client.store_mut().register(5, 3);

        // Simulate receiving a DATA frame by calling handle_frame directly
        let event = client.handle_frame(ParsedFrame::Data {
            command: 5,
            payload: vec![0xAA, 0xBB],
        });

        assert!(matches!(event, Event::Data { command: 5, .. }));
        assert_eq!(client.store().latest(5).unwrap(), &vec![0xAA, 0xBB]);
        assert_eq!(client.store().seq(5), 1);
    }

    #[test]
    fn test_unregister_periodic() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        client.register_periodic(0, Duration::from_millis(100), 10);
        client.unregister_periodic(0);

        // Poll should NOT enqueue any periodic reads
        let _events = client.poll();
        // Nothing should be pending (no reads enqueued)
        assert!(!client.is_pending());
    }

    #[test]
    fn test_notification_does_not_clear_pending() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        client.write(0x03, &[0xAA, 0xBB]);
        let _ = client.poll();
        assert!(client.is_pending());

        let event = client.handle_frame(ParsedFrame::Notification(vec![1, 2, 3]));
        assert!(matches!(event, Event::Notification { .. }));
        assert!(client.is_pending());
    }

    #[test]
    fn test_mismatched_response_command_is_rejected_and_keeps_pending() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        client.write(0x03, &[0xAA]);
        let _ = client.poll();
        assert!(client.is_pending());

        let event = client.handle_frame(ParsedFrame::Ack(0x04));
        assert!(matches!(event, Event::Error { .. }));
        assert!(client.is_pending());
    }

    #[test]
    fn test_matching_response_command_clears_pending() {
        let transport = Box::new(MemoryTransport::new());
        let mut client = Client::new(transport);

        client.write(0x07, &[0x01]);
        let _ = client.poll();
        assert!(client.is_pending());

        let event = client.handle_frame(ParsedFrame::Ack(0x07));
        assert!(matches!(event, Event::Ack { command: 0x07 }));
        assert!(!client.is_pending());
    }

    // ── Reply kind must match the in-flight request (#30) ──

    /// Put one request on the wire and return the client with it pending.
    fn client_with_pending(enqueue: impl FnOnce(&mut Client)) -> Client {
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        enqueue(&mut client);
        let _ = client.poll();
        assert!(client.is_pending());
        client
    }

    #[test]
    fn test_query_completes_on_matching_data() {
        let mut client = client_with_pending(|c| c.query(9, &[0x01, 0x02]));

        let event = client.handle_frame(ParsedFrame::Data {
            command: 9,
            payload: vec![0xAB],
        });
        assert!(matches!(event, Event::Data { command: 9, ref payload } if *payload == vec![0xAB]));
        assert!(!client.is_pending());
    }

    #[test]
    fn test_query_completes_on_matching_nack() {
        let mut client = client_with_pending(|c| c.query(9, &[0x01]));

        let event = client.handle_frame(ParsedFrame::Nack { command: 9, reason: 0x03 });
        assert!(matches!(event, Event::Nack { command: 9, reason: 0x03 }));
        assert!(!client.is_pending());
    }

    #[test]
    fn test_query_is_not_completed_by_ack() {
        let mut client = client_with_pending(|c| c.query(9, &[0x01]));

        let event = client.handle_frame(ParsedFrame::Ack(9));
        assert!(matches!(event, Event::Error { .. }), "event: {:?}", event);
        assert!(client.is_pending());
    }

    #[test]
    fn test_query_is_sent_as_a_write_frame() {
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        client.query(9, &[0x01]);
        let _ = client.poll();
        let frame = client.pending.as_ref().map(|p| p.frame.clone()).unwrap();
        assert_eq!(frame, build_write_frame(9, &[0x01]));
    }

    #[test]
    fn test_write_completes_on_matching_nack() {
        let mut client = client_with_pending(|c| c.write(0x07, &[0x01]));

        let event = client.handle_frame(ParsedFrame::Nack { command: 0x07, reason: 0x03 });
        assert!(matches!(event, Event::Nack { command: 0x07, reason: 0x03 }));
        assert!(!client.is_pending());
    }

    #[test]
    fn test_write_is_not_completed_by_matching_data() {
        // No storage registered for the command: the DATA is reported as an
        // error and the write keeps waiting for its ACK.
        let mut client = client_with_pending(|c| c.write(0, &[0xAA]));

        let event = client.handle_frame(ParsedFrame::Data {
            command: 0,
            payload: vec![1],
        });
        assert!(matches!(event, Event::Error { .. }), "event: {:?}", event);
        assert!(client.is_pending());

        let event = client.handle_frame(ParsedFrame::Ack(0));
        assert!(matches!(event, Event::Ack { command: 0 }));
        assert!(!client.is_pending());
    }

    #[test]
    fn test_late_data_after_timed_out_read_does_not_clear_pending_write_on_same_command() {
        // The issue's failure mode: a periodic READ on command 0 times out, a
        // WRITE to command 0 goes out, and the late DATA for the READ arrives.
        // The DATA is stored (command 0 has a ring buffer) but the write stays
        // pending until its own ACK.
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        client.register_periodic_with_timeout(0, Duration::from_secs(60), 10, Duration::from_millis(30));

        let _ = client.poll(); // periodic READ 0 on the wire
        assert!(client.is_pending());
        client.write(0, &[0xAA]);

        std::thread::sleep(Duration::from_millis(40));
        let events = client.poll(); // READ times out; the WRITE goes out
        assert_eq!(timeout_command(&events), Some(0), "events: {:?}", events);
        assert!(client.is_pending());
        assert_eq!(
            client.pending.as_ref().map(|p| p.frame.clone()),
            Some(build_write_frame(0, &[0xAA]))
        );

        let event = client.handle_frame(ParsedFrame::Data {
            command: 0,
            payload: vec![0x11, 0x22],
        });
        assert!(matches!(event, Event::Data { command: 0, .. }), "event: {:?}", event);
        assert_eq!(client.store().latest(0).unwrap(), &vec![0x11, 0x22]);
        assert!(client.is_pending(), "late DATA must not clear the pending WRITE");

        let event = client.handle_frame(ParsedFrame::Ack(0));
        assert!(matches!(event, Event::Ack { command: 0 }));
        assert!(!client.is_pending());
    }

    #[test]
    fn test_read_completes_on_matching_data() {
        let mut client = client_with_pending(|c| c.read(0x02, Priority::High, None));

        let event = client.handle_frame(ParsedFrame::Data {
            command: 0x02,
            payload: vec![7],
        });
        assert!(matches!(event, Event::Data { command: 0x02, .. }));
        assert!(!client.is_pending());
    }

    #[test]
    fn test_nacked_read_clears_pending_and_the_next_request_goes_out() {
        // A READ expects DATA, but a NACK (device rejected the read) must still
        // end it rather than leave the link stalled until the timeout.
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        client.read(0x02, Priority::High, None);
        client.read(0x03, Priority::High, None);
        let _ = client.poll();
        assert!(client.is_pending());

        let event = client.handle_frame(ParsedFrame::Nack { command: 0x02, reason: 0x03 });
        assert!(matches!(event, Event::Nack { command: 0x02, reason: 0x03 }));
        assert!(!client.is_pending());

        let events = client.poll();
        assert!(events.is_empty(), "events: {:?}", events);
        assert_eq!(client.pending.as_ref().map(|p| p.command), Some(0x03));
    }

    #[test]
    fn test_read_is_not_completed_by_ack() {
        let mut client = client_with_pending(|c| c.read(0x02, Priority::High, None));

        let event = client.handle_frame(ParsedFrame::Ack(0x02));
        assert!(matches!(event, Event::Error { .. }), "event: {:?}", event);
        assert!(client.is_pending());
    }

    fn timeout_command(events: &[Event]) -> Option<u8> {
        events.iter().find_map(|e| match e {
            Event::Timeout { frame } => frame.get(2).copied(),
            _ => None,
        })
    }

    #[test]
    fn test_lost_periodic_read_times_out_on_its_own_timeout_and_is_resent() {
        // The device never answers: the read gives up after the periodic
        // timeout (not the 2 s client default) and the next read goes out in
        // the same poll, so one lost exchange costs one short timeout.
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        client.register_periodic_with_timeout(0, Duration::from_millis(10), 10, Duration::from_millis(30));

        let events = client.poll();
        assert!(client.is_pending());
        assert_eq!(timeout_command(&events), None);

        std::thread::sleep(Duration::from_millis(40));
        let events = client.poll();
        assert_eq!(timeout_command(&events), Some(0), "events: {:?}", events);
        assert!(client.is_pending(), "the next periodic read should be on the wire");
    }

    #[test]
    fn test_write_keeps_client_timeout_when_periodic_reads_use_a_short_one() {
        // A write to the same command ID as the periodic read (MaD aliases
        // READ_SAMPLE and WRITE_MACHINE_CONFIGURATION on 0) still waits the
        // client timeout: the short timeout belongs to the periodic message,
        // not to the command ID.
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        client.register_periodic_with_timeout(0, Duration::from_millis(10), 10, Duration::from_millis(30));
        client.write(0, &[0xAA]);

        let _ = client.poll(); // HIGH write goes out ahead of the LOW periodic read
        assert!(client.is_pending());

        std::thread::sleep(Duration::from_millis(60));
        let events = client.poll();
        assert_eq!(timeout_command(&events), None, "events: {:?}", events);
        assert!(client.is_pending());

        let event = client.handle_frame(ParsedFrame::Ack(0));
        assert!(matches!(event, Event::Ack { command: 0 }));
        assert!(!client.is_pending());
    }

    #[test]
    fn test_register_periodic_without_timeout_uses_client_timeout() {
        let config = ClientConfig {
            response_timeout: Duration::from_millis(30),
        };
        let mut client = Client::with_config(Box::new(MemoryTransport::new()), config);
        client.register_periodic(1, Duration::from_millis(10), 10);

        let _ = client.poll();
        std::thread::sleep(Duration::from_millis(40));
        let events = client.poll();
        assert_eq!(timeout_command(&events), Some(1), "events: {:?}", events);
    }

    /// Run the periodic scheduler at `t` and report whether it queued a read,
    /// emptying the queue again so the next call starts clean.
    fn periodic_read_queued_at(client: &mut Client, t: Instant) -> bool {
        client.enqueue_periodic_at(t);
        let queued = client.queue().low_len() > 0;
        client.clear_queue();
        queued
    }

    #[test]
    fn test_periodic_reads_hold_their_rate_when_polled_on_a_coarse_tick() {
        // A 10 ms read polled on a 4 ms tick: every read is served a little
        // late, but the next one stays due on the 10 ms grid, so one second
        // holds 101 reads (t = 0, 10, ..., 1000 ms) rather than one per 12 ms.
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        client.register_periodic(0, Duration::from_millis(10), 10);
        let t0 = Instant::now();

        let mut sent_at = Vec::new();
        for tick in 0..=250u64 {
            let t = t0 + Duration::from_millis(tick * 4);
            if periodic_read_queued_at(&mut client, t) {
                sent_at.push(t);
            }
        }
        assert_eq!(sent_at.len(), 101);
        assert!(sent_at.windows(2).all(|w| w[1] - w[0] <= Duration::from_millis(12)));
    }

    #[test]
    fn test_periodic_schedule_restarts_after_a_stall_without_a_burst() {
        // Polling stalls for 55 ms (5 intervals). The read that is due goes
        // out once, and the next is due one interval later: the missed reads
        // are not sent back to back.
        let mut client = Client::new(Box::new(MemoryTransport::new()));
        client.register_periodic(0, Duration::from_millis(10), 10);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);

        assert!(periodic_read_queued_at(&mut client, at(0)));
        assert!(periodic_read_queued_at(&mut client, at(55)));
        for ms in 56..65 {
            assert!(!periodic_read_queued_at(&mut client, at(ms)), "burst read at {} ms", ms);
        }
        assert!(periodic_read_queued_at(&mut client, at(65)));
    }

    /// A transport whose receive side the test keeps a handle to, so bytes
    /// can arrive between polls the way they do from a serial port.
    struct SharedRxTransport {
        rx: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>,
    }

    impl Transport for SharedRxTransport {
        fn write_all(&mut self, _data: &[u8]) -> io::Result<()> {
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut rx = self.rx.lock().unwrap();
            let n = buf.len().min(rx.len());
            for slot in buf.iter_mut().take(n) {
                *slot = rx.pop_front().unwrap();
            }
            Ok(n)
        }

        fn set_read_timeout(&mut self, _timeout: Option<Duration>) -> io::Result<()> {
            Ok(())
        }

        fn close(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn name(&self) -> &str {
            "shared"
        }
    }

    type Rx = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>;

    fn client_with_shared_rx(response_timeout: Duration) -> (Client, Rx) {
        let rx: Rx = Default::default();
        let transport = Box::new(SharedRxTransport { rx: rx.clone() });
        let client = Client::with_config(transport, ClientConfig { response_timeout });
        (client, rx)
    }

    fn data_frame(command: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x55, 0x02, command, payload.len() as u8, (payload.len() >> 8) as u8];
        frame.extend_from_slice(payload);
        frame.push(protoemb_framing::crc8(payload));
        frame
    }

    fn data_events(events: &[Event]) -> Vec<(u8, Vec<u8>)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Data { command, payload } => Some((*command, payload.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_reply_after_a_truncated_reply_is_parsed_once_the_request_times_out() {
        // The device's reply to READ 2 loses its tail on the wire: the header
        // promises 100 bytes and 20 arrive. The read times out, READ 3 goes
        // out, and its complete reply must come through as DATA.
        let (mut client, rx) = client_with_shared_rx(Duration::from_millis(30));
        client.read(0x02, Priority::High, None);
        let _ = client.poll();
        assert!(client.is_pending());

        let truncated = data_frame(0x02, &[0xA5; 100]);
        rx.lock().unwrap().extend(&truncated[..25]);
        assert!(data_events(&client.poll()).is_empty());

        client.read(0x03, Priority::High, None);
        std::thread::sleep(Duration::from_millis(40));
        let events = client.poll();
        assert_eq!(timeout_command(&events), Some(0x02), "events: {:?}", events);
        assert_eq!(client.pending.as_ref().map(|p| p.command), Some(0x03));

        rx.lock().unwrap().extend(data_frame(0x03, &[1, 2, 3]));
        let events = client.poll();
        assert_eq!(data_events(&events), vec![(0x03, vec![1, 2, 3])], "events: {:?}", events);
        assert!(!client.is_pending());
    }

    #[test]
    fn test_reply_after_a_nack_that_lost_its_reason_is_parsed_once_the_request_times_out() {
        // A NACK arrives without its reason byte. Once its request times out,
        // the next reply's sync byte starts that reply and is not read as the
        // missing reason.
        let (mut client, rx) = client_with_shared_rx(Duration::from_millis(30));
        client.read(0x02, Priority::High, None);
        let _ = client.poll();

        rx.lock().unwrap().extend([0x55, 0x00, 0x02]);
        let _ = client.poll();

        client.read(0x03, Priority::High, None);
        std::thread::sleep(Duration::from_millis(40));
        let events = client.poll();
        assert_eq!(timeout_command(&events), Some(0x02), "events: {:?}", events);

        rx.lock().unwrap().extend(data_frame(0x03, &[7]));
        let events = client.poll();
        assert_eq!(data_events(&events), vec![(0x03, vec![7])], "events: {:?}", events);
    }

    #[test]
    fn test_poll_parses_a_wire_data_frame_into_an_event() {
        // Contract test: a real on-wire DATA frame fed through the transport must
        // come out of poll() as Event::Data{command,payload}. This is the path the
        // WasmClient exposes to JS (feed_bytes → poll), exercised here natively.
        let payload = vec![0xDE, 0xAD, 0xBE];
        let crc = protoemb_framing::crc8(&payload);
        let mut transport = Box::new(MemoryTransport::new());
        // [SYNC][TYPE=DATA(0x02)][COMMAND][LEN_LO][LEN_HI][DATA...][CRC]
        transport.push_rx(&[0x55, 0x02, 0x05, payload.len() as u8, 0, 0xDE, 0xAD, 0xBE, crc]);
        let mut client = Client::new(transport);

        let events = client.poll();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Data { command: 0x05, payload: p } if *p == vec![0xDE, 0xAD, 0xBE])),
            "expected a Data event, got {:?}",
            events
        );
    }
}
