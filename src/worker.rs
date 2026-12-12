//! Wisp v1.2 (TCP-only) server engine for Cloudflare Workers — PORTING.md §6.
//!
//! Everything lives in this file as inline modules:
//! `consts` · `util` · `codec` · `errors` · `limits` · `queue` · `session` · `connect_head`.
//!
//! Design summary:
//! * One `Session` per WebSocket, owned through `Rc` — no global or static mutable state.
//! * Every TCP stream is passed through raw over `connect()`. The optional `PYIP` endpoint is
//!   retried when a direct connection fails or closes before its first downstream byte.
//! * A fixed set of head tasks (spawned once per session) pull jobs from one bounded queue.
//!   `CONNECT_HEADS` is capped at Workers' limit of 6 simultaneous connections; further
//!   streams wait in the queue and time out with 0x43 after `QUEUE_WAIT_MS`.
//! * Every stream has its own FIFO with CONTINUE-based flow control. A stream is "closed" exactly
//!   when its entry is removed from the stream table; removal happens once, so at most one CLOSE
//!   is ever sent per stream.

pub use consts::Config;
pub use session::run_session;

// ---------------------------------------------------------------------------------------------
pub mod consts {
    /// Per-stream buffer advertised in CONTINUE (packets).
    pub const STREAM_BUFFER_PACKETS: u32 = 128;
    /// Hard cap on bytes queued per stream (isolate memory is 128 MB).
    pub const MAX_STREAM_QUEUED_BYTES: usize = 4 * 1024 * 1024;
    /// Per-session raw TCP concurrency. Workers allows at most 6 simultaneous connections.
    pub const CONNECT_HEADS: u32 = 6;
    pub const MAX_CONNECT_HEADS: u32 = 6;
    pub const CONNECT_QUEUE_DEPTH: usize = 32;
    pub const QUEUE_WAIT_MS: u64 = 15_000;
    /// Same direct/proxy dial timeout used by dowss.
    pub const DIAL_TIMEOUT_MS: u64 = 1_000;
    /// Direct dial racing: two attempts run in parallel and the first open socket wins.
    pub const CONCURRENT_DIALS: u32 = 2;
    pub const STREAM_IDLE_MS: u64 = 60_000;
    pub const SUBREQUEST_HARD: u32 = 50;
    pub const SUBREQUEST_SOFT: u32 = 47;
    pub const DRAIN_GRACE_MS: u64 = 3_000;
    /// "Try again later" — allowed by Workers' close-code rules.
    pub const WS_DRAIN_CLOSE_CODE: u16 = 1013;
    /// Heuristic CPU-unit ceiling; calibrated against Error 1102 (see README). Tunable via env.
    pub const CPU_UNITS_SOFT: u64 = 16_000;
    /// While raw-TCP jobs are waiting for a connect head, an active raw stream that has been
    /// silent this long is closed with 0x47 (idle) to free its head. Clients' connection pools
    /// (hyper in epoxy-tls) keep idle TLS connections open, which would otherwise block every
    /// other HTTPS host behind CONNECT_HEADS for up to STREAM_IDLE_MS.
    pub const PRESSURE_IDLE_MS: u64 = 5_000;
    /// Keep sent bytes until the first downstream byte so a failed connection can be retried
    /// through PYIP. Beyond this cap the stream cannot be replayed safely and fails normally.
    pub const PYIP_REPLAY_LIMIT: usize = 256 * 1024;
    /// Total proxy retry attempts after the initial direct connection.
    pub const PYIP_RETRIES: u32 = 3;
    /// Coalesce consecutive client DATA payloads up to this size before one socket write.
    pub const UPLINK_PACK_TARGET: usize = 20 * 1024;
    pub const DOWNLINK_READ_CHUNK: usize = 64 * 1024;
    pub const DOWNLINK_PACK_LIMIT: usize = 32 * 1024;
    pub const DOWNLINK_TAIL: usize = 512;
    pub const DOWNLINK_LOW_WATER: usize = 6 * 1024;
    pub const DOWNLINK_QUIET_ROUNDS: u32 = 4;
    pub const DOWNLINK_BUFFER_HIGH: u32 = 4 * 1024 * 1024;
    pub const DOWNLINK_BUFFER_LOW: u32 = 1024 * 1024;
    pub const DOWNLINK_BUFFER_POLL_MS: u64 = 5;
    pub const DOWNLINK_MAX_STALL_MS: u64 = 5_000;
    pub const DOWNLINK_YIELD_BYTES: usize = 1024 * 1024;

    // Packet types.
    pub const PKT_CONNECT: u8 = 0x01;
    pub const PKT_DATA: u8 = 0x02;
    pub const PKT_CONTINUE: u8 = 0x03;
    pub const PKT_CLOSE: u8 = 0x04;
    // Stream types.
    pub const STREAM_TCP: u8 = 0x01;
    pub const STREAM_UDP: u8 = 0x02;

    // Close reasons (server → client).
    pub const REASON_VOLUNTARY: u8 = 0x02;
    pub const REASON_NETWORK_ERROR: u8 = 0x03;
    pub const REASON_INVALID: u8 = 0x41;
    pub const REASON_UNREACHABLE: u8 = 0x42;
    pub const REASON_TIMEOUT: u8 = 0x43;
    pub const REASON_REFUSED: u8 = 0x44;
    pub const REASON_DATA_TIMEOUT: u8 = 0x47;
    pub const REASON_BLOCKED: u8 = 0x48;
    pub const REASON_THROTTLED: u8 = 0x49;
    /// Answer to UDP CONNECTs. The brief's "0x04 Not Allowed" is the CLOSE *packet type*; the
    /// closest *reason* in the spec is 0x48 (blocked by the proxy). Change it here only.
    pub const CLOSE_NOT_ALLOWED: u8 = REASON_BLOCKED;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ProxyEndpoint {
        pub host: String,
        pub port: u16,
    }

    /// Parse `host`, `host:port`, `[ipv6]`, `[ipv6]:port`, or a `.tp<port>` domain suffix.
    pub fn parse_proxy_endpoint(raw: &str) -> Option<ProxyEndpoint> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        fn valid_port(value: &str) -> Option<u16> {
            value.parse::<u16>().ok().filter(|port| *port > 0)
        }
        let (host, explicit_port) = if let Some(after_open) = raw.strip_prefix('[') {
            let end = after_open.find(']')?;
            let host = format!("[{}]", &after_open[..end]);
            let rest = &after_open[end + 1..];
            let port = rest
                .strip_prefix(':')
                .and_then(valid_port)
                .or_else(|| rest.is_empty().then_some(443))
                .unwrap_or(443);
            (host, port)
        } else {
            let colon_count = raw.bytes().filter(|b| *b == b':').count();
            match raw.rsplit_once(':') {
                Some((host, port)) if colon_count == 1 && !host.is_empty() => (
                    host.to_string(),
                    valid_port(port).unwrap_or(443),
                ),
                _ => (raw.to_string(), 443),
            }
        };
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let lower = raw.to_ascii_lowercase();
        let tp_port = lower.find(".tp").and_then(|start| {
            let digits = lower[start + 3..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            (digits > 0)
                .then(|| valid_port(&lower[start + 3..start + 3 + digits]).unwrap_or(443))
        });
        Some(ProxyEndpoint {
            host,
            port: tp_port.unwrap_or(explicit_port),
        })
    }

    /// Runtime configuration from `[vars]` (all optional, parsed, clamped, defaulted).
    #[derive(Clone, Debug)]
    pub struct Config {
        pub connect_heads: u32,
        pub buffer_packets: u32,
        pub subrequest_soft: u32,
        pub cpu_units_soft: u64,
        /// Always starts and ends with "/".
        pub path_prefix: String,
        pub pyip: Option<ProxyEndpoint>,
        /// `DEBUG_STATS=1`: log one stats line per session (subrequests and CPU units).
        pub debug_stats: bool,
    }

    impl Config {
        pub fn from_vars(get: impl Fn(&str) -> Option<String>) -> Config {
            fn num<T: std::str::FromStr>(v: Option<String>) -> Option<T> {
                v?.trim().parse().ok()
            }
            let mut prefix = get("PATH_PREFIX")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/".to_string());
            if !prefix.starts_with('/') {
                prefix.insert(0, '/');
            }
            if !prefix.ends_with('/') {
                prefix.push('/');
            }
            Config {
                connect_heads: num(get("CONNECT_HEADS"))
                    .unwrap_or(CONNECT_HEADS)
                    .clamp(1, MAX_CONNECT_HEADS),
                buffer_packets: num(get("STREAM_BUFFER_PACKETS"))
                    .unwrap_or(STREAM_BUFFER_PACKETS)
                    .clamp(2, 1024),
                subrequest_soft: num(get("SUBREQUEST_SOFT_LIMIT"))
                    .unwrap_or(SUBREQUEST_SOFT)
                    .clamp(1, SUBREQUEST_HARD - 1),
                cpu_units_soft: num(get("CPU_UNITS_SOFT")).unwrap_or(CPU_UNITS_SOFT).max(100),
                path_prefix: prefix,
                pyip: get("PYIP").as_deref().and_then(parse_proxy_endpoint),
                debug_stats: get("DEBUG_STATS")
                    .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                    .unwrap_or(false),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
/// Small single-threaded async helpers (wasm32 on Workers has no threads).
pub mod util {
    use futures_util::future::{select, Either};
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::{pin, Pin};
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    pub fn now_ms() -> u64 {
        ::worker::Date::now().as_millis()
    }

    pub async fn sleep_ms(ms: u64) {
        ::worker::Delay::from(Duration::from_millis(ms.min(i32::MAX as u64))).await
    }

    /// Cooperative yield: a zero-length timer lets the event loop deliver other events.
    pub async fn yield_now() {
        ::worker::Delay::from(Duration::from_millis(0)).await
    }

    /// Polls both futures; returns whichever finishes first (the other is dropped).
    pub async fn race<A: Future, B: Future>(a: A, b: B) -> Either<A::Output, B::Output> {
        let a = pin!(a);
        let b = pin!(b);
        match select(a, b).await {
            Either::Left((x, _)) => Either::Left(x),
            Either::Right((y, _)) => Either::Right(y),
        }
    }

    #[derive(Default)]
    struct NotifyInner {
        notified: bool,
        waker: Option<Waker>,
    }

    /// Single-waiter wake-up flag. A notification sent while nobody waits is remembered.
    #[derive(Clone, Default)]
    pub struct Notify(Rc<RefCell<NotifyInner>>);

    impl Notify {
        pub fn notify(&self) {
            let waker = {
                let mut i = self.0.borrow_mut();
                i.notified = true;
                i.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }
        pub fn notified(&self) -> Notified {
            Notified(self.clone())
        }
    }

    pub struct Notified(Notify);

    impl Future for Notified {
        type Output = ();
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let mut i = (self.0).0.borrow_mut();
            if i.notified {
                i.notified = false;
                Poll::Ready(())
            } else {
                i.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
/// Packet encode/decode. Every packet is one binary WebSocket message:
/// `type: u8 | stream_id: u32 LE | payload`. All multi-byte fields are little-endian.
pub mod codec {
    use super::consts::*;

    pub const HEADER_LEN: usize = 5;

    pub struct Frame<'a> {
        pub kind: u8,
        pub sid: u32,
        pub payload: &'a [u8],
    }

    /// `None` for messages shorter than 5 bytes (which are ignored).
    pub fn decode(m: &[u8]) -> Option<Frame<'_>> {
        if m.len() < HEADER_LEN {
            return None;
        }
        Some(Frame {
            kind: m[0],
            sid: u32::from_le_bytes([m[1], m[2], m[3], m[4]]),
            payload: &m[HEADER_LEN..],
        })
    }

    fn packet(kind: u8, sid: u32, payload_len: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(HEADER_LEN + payload_len);
        v.push(kind);
        v.extend_from_slice(&sid.to_le_bytes());
        v
    }

    pub fn continue_packet(sid: u32, buffer_remaining: u32) -> Vec<u8> {
        let mut v = packet(PKT_CONTINUE, sid, 4);
        v.extend_from_slice(&buffer_remaining.to_le_bytes());
        v
    }

    pub fn close_packet(sid: u32, reason: u8) -> Vec<u8> {
        let mut v = packet(PKT_CLOSE, sid, 1);
        v.push(reason);
        v
    }

    pub struct Connect<'a> {
        pub stream_type: u8,
        pub port: u16,
        pub host: &'a [u8],
    }

    /// CONNECT payload: `stream_type: u8 | port: u16 LE | hostname (rest, no terminator)`.
    pub fn decode_connect(p: &[u8]) -> Option<Connect<'_>> {
        if p.len() < 1 + 2 + 1 {
            return None;
        }
        Some(Connect {
            stream_type: p[0],
            port: u16::from_le_bytes([p[1], p[2]]),
            host: &p[3..],
        })
    }
}

// ---------------------------------------------------------------------------------------------
/// `connect()` errors arrive as strings; map them to close reasons (PORTING §7).
pub mod errors {
    use super::consts::*;

    pub fn is_subrequest_limit(msg: &str) -> bool {
        let s = msg.to_ascii_lowercase();
        s.contains("too many subrequests") || (s.contains("subrequest") && s.contains("limit"))
    }

    pub fn map(msg: &str) -> u8 {
        let s = msg.to_ascii_lowercase();
        if is_subrequest_limit(&s) {
            REASON_THROTTLED
        } else if s.contains("refused") {
            REASON_REFUSED
        } else if s.contains("timed out") || s.contains("timeout") {
            REASON_TIMEOUT
        } else if s.contains("resolve")
            || s.contains("dns")
            || s.contains("not found")
            || s.contains("no route")
            || s.contains("unreachable")
        {
            REASON_UNREACHABLE
        } else if s.contains("not allowed")
            || s.contains("cloudflare")
            || s.contains("loop")
            || s.contains("prohibited")
            || s.contains("proxy request failed")
            || s.contains("cannot connect to the specified address")
        {
            REASON_BLOCKED
        } else {
            REASON_NETWORK_ERROR
        }
    }
}

// ---------------------------------------------------------------------------------------------
/// Subrequest and CPU accounting plus drain state (PORTING §6.11).
pub mod limits {
    use super::util::Notify;
    use std::cell::Cell;

    /// CPU-unit weights (heuristic; the CPU clock is unreadable on Workers).
    pub const UNITS_DISPATCH: u64 = 5;

    /// 1 per packet, +1 per 4 KiB moved.
    pub fn packet_units(len: usize) -> u64 {
        1 + (len / 4096) as u64
    }

    pub struct Limits {
        used: Cell<u32>,
        soft: u32,
        cpu: Cell<u64>,
        cpu_soft: u64,
        draining: Cell<bool>,
        reason: Cell<&'static str>,
        pub drain_wake: Notify,
    }

    impl Limits {
        pub fn new(subrequest_soft: u32, cpu_soft: u64) -> Limits {
            Limits {
                used: Cell::new(0),
                soft: subrequest_soft,
                cpu: Cell::new(0),
                cpu_soft,
                draining: Cell::new(false),
                reason: Cell::new(""),
                drain_wake: Notify::default(),
            }
        }
        pub fn draining(&self) -> bool {
            self.draining.get()
        }
        pub fn reason(&self) -> &'static str {
            self.reason.get()
        }
        pub fn used(&self) -> u32 {
            self.used.get()
        }
        pub fn cpu(&self) -> u64 {
            self.cpu.get()
        }
        /// Would a new subrequest be allowed right now?
        pub fn can_reserve(&self) -> bool {
            !self.draining.get() && self.used.get() < self.soft
        }
        /// Charge one connect subrequest. Once the soft limit is reached the session drains and
        /// later calls never reach the runtime.
        pub fn reserve(&self) -> bool {
            if !self.can_reserve() {
                return false;
            }
            self.used.set(self.used.get() + 1);
            if self.used.get() >= self.soft {
                self.start_drain("subrequest budget exhausted");
            }
            true
        }
        pub fn charge(&self, units: u64) {
            self.cpu.set(self.cpu.get() + units);
            if self.cpu.get() >= self.cpu_soft {
                self.start_drain("cpu budget exhausted");
            }
        }
        pub fn start_drain(&self, why: &'static str) {
            if !self.draining.get() {
                self.draining.set(true);
                self.reason.set(why);
                self.drain_wake.notify();
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
/// Bounded connect-job queue (PORTING §6.8).
pub mod queue {
    use super::consts::*;
    use super::util::Notify;
    use async_channel::{bounded, Receiver, Sender};
    use std::cell::Cell;
    use std::rc::Rc;

    /// A queued unit of work for one stream.
    pub struct Job {
        pub sid: u32,
        pub host: Rc<str>,
        pub port: u16,
        pub queued_at: u64,
        /// Set when the stream is closed (either side). Shared with the stream table entry.
        pub cancel: Rc<Cell<bool>>,
        /// Woken on new DATA and on cancel. Exactly one task waits on it at a time.
        pub wake: Notify,
    }

    pub struct JobQueue {
        pub connect_tx: Sender<Job>,
        pub connect_rx: Receiver<Job>,
    }

    impl JobQueue {
        pub fn new() -> JobQueue {
            let (connect_tx, connect_rx) = bounded(CONNECT_QUEUE_DEPTH);
            JobQueue {
                connect_tx,
                connect_rx,
            }
        }

        /// Closing the channels makes every head's `recv()` fail, so heads exit.
        pub fn close(&self) {
            self.connect_tx.close();
        }
    }
}

// ---------------------------------------------------------------------------------------------
/// Stream table, WebSocket send/recv loop, CONNECT validation, flow control, drain, teardown.
pub mod session {
    use super::codec;
    use super::consts::*;
    use super::limits::{self, Limits};
    use super::queue::{Job, JobQueue};
    use super::util::{now_ms, race, sleep_ms, Notify};
    use super::connect_head;
    use ::worker::{WebSocket, WebsocketEvent};
    use futures_util::future::Either;
    use futures_util::StreamExt;
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, VecDeque};
    use std::rc::Rc;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum State {
        /// Waiting in the connect queue.
        Queued,
        /// A head owns it.
        Active,
    }
    // `New` is transient inside `on_connect`; `Closing`/`Closed` == removed from the table.

    pub struct Stream {
        pub state: State,
        pub host: Rc<str>,
        pub port: u16,
        fifo: VecDeque<Vec<u8>>,
        /// Packets received and not yet handed upstream (in the FIFO or in flight to upstream).
        queued_packets: u32,
        queued_bytes: usize,
        /// Upper bound on packets the client may still send under windows we have advertised
        /// (including packets already in flight). Invariant: `queued_packets + credit <= buf`,
        /// so a compliant client can never overrun the buffer and CONTINUE never overstates.
        credit: u32,
        pub cancel: Rc<Cell<bool>>,
        pub wake: Notify,
    }

    pub enum Pop {
        Packet(Vec<u8>),
        Empty,
        Gone,
    }

    pub struct Session {
        pub ws: WebSocket,
        pub cfg: super::Config,
        pub dead: Cell<bool>,
        pub streams: RefCell<HashMap<u32, Stream>>,
        pub limits: Limits,
        pub jobs: JobQueue,
        /// Wakes the main loop to end the session (drain finished or socket failed).
        pub end: Notify,
    }

    pub async fn run_session(ws: WebSocket, cfg: super::Config) {
        // Recent compatibility dates give WebSockets the standard `binaryType = "blob"`, and
        // `MessageEvent::bytes()` reads a Blob as zero bytes, so every packet would be dropped.
        // Ask for ArrayBuffers explicitly so this works for any compatibility date.
        ws.as_ref().set_binary_type(::worker::web_sys::BinaryType::Arraybuffer);
        let sess = Rc::new(Session {
            ws: ws.clone(),
            limits: Limits::new(cfg.subrequest_soft, cfg.cpu_units_soft),
            cfg,
            dead: Cell::new(false),
            streams: RefCell::new(HashMap::new()),
            jobs: JobQueue::new(),
            end: Notify::default(),
        });

        // 1. The only unsolicited CONTINUE: stream 0 announces Wisp v1 and the per-stream buffer.
        sess.send(&codec::continue_packet(0, sess.cfg.buffer_packets));

        // 2. Head tasks are spawned once per session; their count is the concurrency limit.
        for _ in 0..sess.cfg.connect_heads {
            wasm_bindgen_futures::spawn_local(connect_head::run(sess.clone()));
        }
        wasm_bindgen_futures::spawn_local(drain_task(sess.clone()));

        // 3. Event loop.
        let mut client_closed = false;
        let mut exit = "events-unavailable";
        match ws.events() {
            Ok(mut events) => loop {
                let ev = race(events.next(), sess.end.notified()).await;
                match ev {
                    Either::Left(Some(Ok(WebsocketEvent::Message(msg)))) => {
                        if let Some(bytes) = msg.bytes() {
                            sess.limits.charge(limits::packet_units(bytes.len()));
                            sess.on_message(&bytes);
                        } else if msg.text().is_some() {
                            let _ = ws.close(Some(1003), Some("binary frames only"));
                            exit = "text-frame";
                            break;
                        }
                    }
                    Either::Left(Some(Ok(WebsocketEvent::Close(_)))) => {
                        client_closed = true;
                        exit = "client-close";
                        break;
                    }
                    Either::Left(Some(Err(_))) => {
                        exit = "ws-error";
                        break;
                    }
                    Either::Left(None) => {
                        exit = "events-ended";
                        break;
                    }
                    Either::Right(()) => {
                        exit = if sess.limits.draining() { "drained" } else { "ended" };
                        break;
                    }
                }
                if sess.dead.get() {
                    exit = "send-failed";
                    break;
                }
            },
            Err(_) => {}
        }

        // 4. Teardown.
        sess.teardown();
        if client_closed {
            let _ = ws.close(Some(1000), Some("bye"));
        }
        if cfg!(debug_assertions) || sess.cfg.debug_stats {
            ::worker::console_log!(
                "[wisp] session end ({}): subrequests={} cpu_units={} drained={}",
                exit,
                sess.limits.used(),
                sess.limits.cpu(),
                sess.limits.draining()
            );
        }
    }

    async fn drain_task(sess: Rc<Session>) {
        sess.limits.drain_wake.notified().await;
        if sess.dead.get() {
            return;
        }
        // Not-yet-started streams are refused now.
        let pending: Vec<u32> = sess
            .streams
            .borrow()
            .iter()
            .filter(|(_, s)| s.state != State::Active)
            .map(|(id, _)| *id)
            .collect();
        for sid in pending {
            sess.close_stream(sid, REASON_THROTTLED);
        }
        // Active streams get a grace period to finish.
        let deadline = now_ms() + DRAIN_GRACE_MS;
        while !sess.dead.get() && !sess.streams.borrow().is_empty() && now_ms() < deadline {
            sleep_ms(50).await;
        }
        if sess.dead.get() {
            return;
        }
        let rest: Vec<u32> = sess.streams.borrow().keys().copied().collect();
        for sid in rest {
            sess.close_stream(sid, REASON_THROTTLED);
        }
        let why = format!("draining: {}; reconnect", sess.limits.reason());
        let _ = sess.ws.close(Some(WS_DRAIN_CLOSE_CODE), Some(why.as_str()));
        sess.dead.set(true);
        sess.end.notify();
    }

    impl Session {
        /// Sends one packet as one binary message. Never sends after the session died.
        pub fn send(&self, pkt: &[u8]) -> bool {
            if self.dead.get() {
                return false;
            }
            self.limits.charge(limits::packet_units(pkt.len()));
            match self.ws.send_with_bytes(pkt) {
                Ok(()) => true,
                Err(_) => {
                    self.dead.set(true);
                    self.end.notify();
                    false
                }
            }
        }

        fn is_live(&self, sid: u32) -> bool {
            self.streams.borrow().contains_key(&sid)
        }

        /// Sends a pre-built DATA packet, but only while the stream is still open.
        pub fn send_stream_packet(&self, sid: u32, pkt: &[u8]) -> bool {
            self.is_live(sid) && self.send(pkt)
        }

        fn remove(&self, sid: u32) -> Option<Stream> {
            let s = self.streams.borrow_mut().remove(&sid)?;
            s.cancel.set(true);
            s.wake.notify();
            Some(s)
        }

        /// Server-initiated close: at most once per stream (removal is the `close_sent` flag).
        pub fn close_stream(&self, sid: u32, reason: u8) {
            if self.remove(sid).is_some() {
                self.send(&codec::close_packet(sid, reason));
            }
        }

        /// Client-initiated close: cancel immediately, never echo a CLOSE.
        fn drop_stream(&self, sid: u32) {
            self.remove(sid);
        }

        pub fn set_state(&self, sid: u32, state: State) {
            if let Some(s) = self.streams.borrow_mut().get_mut(&sid) {
                s.state = state;
            }
        }

        /// Takes the next client packet without acknowledging it (see `ack`).
        pub fn pop(&self, sid: u32) -> Pop {
            match self.streams.borrow_mut().get_mut(&sid) {
                None => Pop::Gone,
                Some(s) => match s.fifo.pop_front() {
                    Some(p) => Pop::Packet(p),
                    None => Pop::Empty,
                },
            }
        }

        pub fn push_front(&self, sid: u32, payload: Vec<u8>) {
            if let Some(stream) = self.streams.borrow_mut().get_mut(&sid) {
                stream.fifo.push_front(payload);
            }
        }

        /// Waits for the next client packet (no timeout). `None` once the stream is gone.
        pub async fn next_packet(&self, job: &Job) -> Option<Vec<u8>> {
            loop {
                match self.pop(job.sid) {
                    Pop::Packet(p) => return Some(p),
                    Pop::Gone => return None,
                    Pop::Empty => {}
                }
                if job.cancel.get() {
                    return None;
                }
                job.wake.notified().await;
            }
        }

        /// A popped packet has been handed upstream: release its buffer slot and, if the free
        /// window grew by at least half the buffer, send CONTINUE.
        pub fn ack(&self, sid: u32, len: usize) {
            let pkt = {
                let mut map = self.streams.borrow_mut();
                let Some(s) = map.get_mut(&sid) else { return };
                s.queued_packets = s.queued_packets.saturating_sub(1);
                s.queued_bytes = s.queued_bytes.saturating_sub(len);
                continue_due(self.cfg.buffer_packets, s.queued_packets, &mut s.credit)
                    .map(|v| codec::continue_packet(sid, v))
            };
            if let Some(p) = pkt {
                self.send(&p);
            }
        }

        /// Queues a job for a head. Queue full → CLOSE 0x49.
        pub fn enqueue(&self, job: Job) {
            let sid = job.sid;
            self.set_state(sid, State::Queued);
            if self.jobs.connect_tx.try_send(job).is_err() {
                self.close_stream(sid, REASON_THROTTLED);
            }
        }

        /// Head-side admission: cancelled → skip; waited too long → 0x43; budget gone → 0x49.
        pub fn admit(&self, job: &Job) -> bool {
            if job.cancel.get() {
                return false;
            }
            if now_ms().saturating_sub(job.queued_at) > QUEUE_WAIT_MS {
                self.close_stream(job.sid, REASON_TIMEOUT);
                return false;
            }
            if !self.limits.can_reserve() {
                self.close_stream(job.sid, REASON_THROTTLED);
                return false;
            }
            self.limits.charge(limits::UNITS_DISPATCH);
            true
        }

        fn job_for(&self, sid: u32) -> Option<Job> {
            let map = self.streams.borrow();
            let s = map.get(&sid)?;
            Some(Job {
                sid,
                host: s.host.clone(),
                port: s.port,
                queued_at: now_ms(),
                cancel: s.cancel.clone(),
                wake: s.wake.clone(),
            })
        }

        fn on_message(self: &Rc<Self>, bytes: &[u8]) {
            let Some(f) = codec::decode(bytes) else {
                return; // shorter than 5 bytes: ignore
            };
            match f.kind {
                PKT_CONNECT => self.on_connect(f.sid, f.payload),
                PKT_DATA => self.on_data(f.sid, f.payload),
                PKT_CLOSE => self.drop_stream(f.sid),
                PKT_CONTINUE => {} // not meaningful client → server in v1
                _ => {}            // unknown (e.g. Wisp v2 INFO 0x05): ignore, never answer
            }
        }

        /// CONNECT validation in the exact order of PORTING §6.5. Each failure sends one CLOSE
        /// and allocates no state.
        fn on_connect(self: &Rc<Self>, sid: u32, payload: &[u8]) {
            // 1. too short / not UTF-8
            let Some(c) = codec::decode_connect(payload) else {
                self.send(&codec::close_packet(sid, REASON_INVALID));
                return;
            };
            let Ok(host) = std::str::from_utf8(c.host) else {
                self.send(&codec::close_packet(sid, REASON_INVALID));
                return;
            };
            // 2. UDP: no state, no queueing, no subrequest.
            if c.stream_type == STREAM_UDP {
                self.send(&codec::close_packet(sid, CLOSE_NOT_ALLOWED));
                return;
            }
            // 3. unknown stream type
            if c.stream_type != STREAM_TCP {
                self.send(&codec::close_packet(sid, REASON_INVALID));
                return;
            }
            // 4. port / hostname shape
            if c.port == 0 || !policy::host_shape_ok(host) {
                self.send(&codec::close_packet(sid, REASON_INVALID));
                return;
            }
            // 5. policy
            let host = policy::normalize(host);
            match policy::check(&host, c.port) {
                Ok(()) => {}
                Err(reason) => {
                    self.send(&codec::close_packet(sid, reason));
                    return;
                }
            }
            // 6. duplicate live stream: ignore, don't disturb it
            if self.is_live(sid) {
                return;
            }
            // 7. draining / budget exhausted
            if self.dead.get() || !self.limits.can_reserve() {
                self.send(&codec::close_packet(sid, REASON_THROTTLED));
                return;
            }

            let stream = Stream {
                state: State::Queued,
                host: Rc::from(host.as_str()),
                port: c.port,
                fifo: VecDeque::new(),
                queued_packets: 0,
                queued_bytes: 0,
                credit: self.cfg.buffer_packets,
                cancel: Rc::new(Cell::new(false)),
                wake: Notify::default(),
            };
            self.streams.borrow_mut().insert(sid, stream);
            if let Some(job) = self.job_for(sid) {
                self.enqueue(job);
            }
        }

        fn on_data(self: &Rc<Self>, sid: u32, payload: &[u8]) {
            let buf = self.cfg.buffer_packets;
            let (overrun, cont) = {
                let mut map = self.streams.borrow_mut();
                let Some(s) = map.get_mut(&sid) else {
                    return; // unknown or closed stream: ignore silently
                };
                s.credit = s.credit.saturating_sub(1);
                if payload.is_empty() {
                    // Consumes window but carries nothing: acknowledge at once.
                    let c = continue_due(buf, s.queued_packets, &mut s.credit);
                    (false, c)
                } else {
                    s.queued_packets += 1;
                    s.queued_bytes += payload.len();
                    s.fifo.push_back(payload.to_vec());
                    s.wake.notify();
                    let over = s.queued_packets > buf || s.queued_bytes > MAX_STREAM_QUEUED_BYTES;
                    (over, None)
                }
            };
            if let Some(v) = cont {
                self.send(&codec::continue_packet(sid, v));
            }
            if overrun {
                self.close_stream(sid, REASON_THROTTLED);
            }
        }

        /// Session death: cancel every stream, close the queues so heads exit, drop all state.
        fn teardown(&self) {
            self.dead.set(true);
            let streams: Vec<Stream> = self.streams.borrow_mut().drain().map(|(_, s)| s).collect();
            for s in streams {
                s.cancel.set(true);
                s.wake.notify();
            }
            self.jobs.close();
            self.limits.drain_wake.notify();
            self.end.notify();
        }
    }

    /// CONTINUE rule. Returns the window to advertise when the free window has grown by at
    /// least half the buffer, and accounts for it in `credit`.
    ///
    /// `credit` bounds what the client may still send (including in-flight packets), so the
    /// advertised value `buf − queued − credit` never overstates capacity (it is ≤ the spec's
    /// `buf − still_queued`) and a compliant client can never overrun the FIFO.
    pub fn continue_due(buf: u32, queued: u32, credit: &mut u32) -> Option<u32> {
        let free = buf.saturating_sub(queued.saturating_add(*credit));
        if free >= (buf / 2).max(1) {
            *credit += free;
            Some(free)
        } else {
            None
        }
    }

    /// Destination policy (PORTING §6.5 step 4–5).
    pub mod policy {
        use super::super::consts::*;

        pub fn host_shape_ok(host: &str) -> bool {
            !host.is_empty()
                && host.len() <= 253
                && !host.chars().any(|c| c.is_whitespace() || c.is_control())
        }

        /// Lowercase, strip IPv6 brackets and one trailing dot.
        pub fn normalize(host: &str) -> String {
            let h = host.trim_start_matches('[').trim_end_matches(']');
            let h = h.strip_suffix('.').unwrap_or(h);
            h.to_ascii_lowercase()
        }

        pub fn check(host: &str, port: u16) -> Result<(), u8> {
            if port == 25 {
                return Err(REASON_BLOCKED);
            }
            if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".internal") {
                return Err(REASON_BLOCKED);
            }
            if let Some(v4) = parse_ipv4(host) {
                return if is_private_v4(v4) { Err(REASON_BLOCKED) } else { Ok(()) };
            }
            if host.contains(':') {
                return match parse_ipv6(host) {
                    Some(v6) if is_private_v6(&v6) => Err(REASON_BLOCKED),
                    Some(_) => Ok(()),
                    None => Err(REASON_INVALID),
                };
            }
            Ok(())
        }

        pub fn is_private_v4(o: [u8; 4]) -> bool {
            let [a, b, _, _] = o;
            a == 0 // "this" network
                || a == 10
                || a == 127 // loopback
                || (a == 100 && (64..=127).contains(&b)) // CGNAT 100.64/10
                || (a == 169 && b == 254) // link-local
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
                || (a == 192 && b == 0) // 192.0.0/24 (incl. 192.0.0.0/29 IETF)
                || (a == 198 && (18..=19).contains(&b)) // benchmarking
                || a >= 224 // multicast + reserved + broadcast
        }

        pub fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
            let mut out = [0u8; 4];
            let mut it = s.split('.');
            for slot in out.iter_mut() {
                let part = it.next()?;
                if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let v: u32 = part.parse().ok()?;
                if v > 255 {
                    return None;
                }
                *slot = v as u8;
            }
            if it.next().is_some() {
                return None;
            }
            Some(out)
        }

        pub fn parse_ipv6(s: &str) -> Option<[u16; 8]> {
            let s = s.split('%').next()?; // drop zone id
            // Embedded IPv4 tail (e.g. ::ffff:10.0.0.1).
            let (s, tail4) = match s.rfind(':') {
                Some(i) if s[i + 1..].contains('.') => (&s[..i + 1], Some(parse_ipv4(&s[i + 1..])?)),
                _ => (s, None),
            };
            let owned;
            let s = if tail4.is_some() {
                // Replace the v4 tail with a placeholder group pair so the rest parses uniformly.
                owned = format!("{s}0:0");
                owned.as_str()
            } else {
                s
            };
            let parse_groups = |part: &str| -> Option<Vec<u16>> {
                if part.is_empty() {
                    return Some(Vec::new());
                }
                part.split(':')
                    .map(|g| {
                        if g.is_empty() || g.len() > 4 {
                            None
                        } else {
                            u16::from_str_radix(g, 16).ok()
                        }
                    })
                    .collect()
            };
            let mut out = [0u16; 8];
            match s.split_once("::") {
                Some((h, t)) => {
                    let left = parse_groups(h)?;
                    let right = parse_groups(t)?;
                    if left.len() + right.len() > 7 {
                        return None;
                    }
                    out[..left.len()].copy_from_slice(&left);
                    out[8 - right.len()..].copy_from_slice(&right);
                }
                None => {
                    let all = parse_groups(s)?;
                    if all.len() != 8 {
                        return None;
                    }
                    out.copy_from_slice(&all);
                }
            }
            if let Some([a, b, c, d]) = tail4 {
                out[6] = u16::from_be_bytes([a, b]);
                out[7] = u16::from_be_bytes([c, d]);
            }
            Some(out)
        }

        pub fn is_private_v6(g: &[u16; 8]) -> bool {
            let unspecified_or_loopback = g[..7].iter().all(|&x| x == 0) && g[7] <= 1;
            let unique_local = (g[0] & 0xfe00) == 0xfc00; // fc00::/7
            let link_local = (g[0] & 0xffc0) == 0xfe80; // fe80::/10
            let multicast = (g[0] & 0xff00) == 0xff00;
            let v4 = [(g[6] >> 8) as u8, g[6] as u8, (g[7] >> 8) as u8, g[7] as u8];
            let mapped = g[..5].iter().all(|&x| x == 0) && g[5] == 0xffff && is_private_v4(v4);
            let compat = g[..6].iter().all(|&x| x == 0) && g[6] != 0 && is_private_v4(v4);
            unspecified_or_loopback || unique_local || link_local || multicast || mapped || compat
        }
    }
}

pub mod connect_head {
    use super::codec;
    use super::consts::*;
    use super::errors;
    use super::queue::Job;
    use super::session::{Session, State};
    use super::util::{now_ms, race, sleep_ms, yield_now};
    use ::worker::{SecureTransport, Socket};
    use futures_util::future::{select, Either};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn cancelled(job: &Job) {
        while !job.cancel.get() {
            job.wake.notified().await;
        }
    }

    pub async fn run(sess: Rc<Session>) {
        while let Ok(job) = sess.jobs.connect_rx.recv().await {
            if sess.dead.get() {
                break;
            }
            if !sess.admit(&job) {
                continue;
            }
            sess.set_state(job.sid, State::Active);
            run_job(&sess, &job).await;
        }
    }

    #[derive(Clone, Copy)]
    enum End {
        Eof,
        Error,
        Idle,
        Cancelled,
    }

    struct Attempt {
        end: End,
        replay: Vec<u8>,
        confirmed: bool,
        replayable: bool,
        error: Option<String>,
    }

    async fn close_socket(sock: &mut Socket) {
        let _ = race(sock.close(), sleep_ms(1_000)).await;
    }

    pub(super) fn connect_host(host: &str) -> String {
        if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        }
    }

    async fn next_uplink_batch(sess: &Session, job: &Job) -> Option<(Vec<u8>, Vec<usize>)> {
        let first = sess.next_packet(job).await?;
        let mut sizes = vec![first.len()];
        let mut data = first;
        // Give already-delivered WebSocket messages one event-loop turn to join this write.
        yield_now().await;
        while data.len() < UPLINK_PACK_TARGET && job.cancel.get() == false {
            match sess.pop(job.sid) {
                super::session::Pop::Packet(packet) => {
                    if data.len() + packet.len() > UPLINK_PACK_TARGET {
                        // Put it back at the front to preserve stream order.
                        sess.push_front(job.sid, packet);
                        break;
                    }
                    sizes.push(packet.len());
                    data.extend_from_slice(&packet);
                }
                super::session::Pop::Empty | super::session::Pop::Gone => break,
            }
        }
        Some((data, sizes))
    }

    fn remember_replay(
        pending: &RefCell<Vec<u8>>,
        replayable: &Cell<bool>,
        bytes: &[u8],
    ) {
        if bytes.is_empty() || !replayable.get() {
            return;
        }
        let mut pending = pending.borrow_mut();
        if pending.len() + bytes.len() <= PYIP_REPLAY_LIMIT {
            pending.extend_from_slice(bytes);
        } else {
            replayable.set(false);
            pending.clear();
        }
    }

    async fn wait_downlink_room(sess: &Session, job: &Job) -> bool {
        let mut buffered = sess.ws.as_ref().buffered_amount();
        if buffered <= DOWNLINK_BUFFER_HIGH {
            return true;
        }
        let deadline = now_ms() + DOWNLINK_MAX_STALL_MS;
        while buffered > DOWNLINK_BUFFER_LOW {
            if job.cancel.get() || sess.dead.get() {
                return false;
            }
            if now_ms() >= deadline {
                break;
            }
            sleep_ms(DOWNLINK_BUFFER_POLL_MS).await;
            buffered = sess.ws.as_ref().buffered_amount();
        }
        true
    }

    fn send_downlink(sess: &Session, sid: u32, payload: &[u8]) -> bool {
        let mut packet = Vec::with_capacity(codec::HEADER_LEN + payload.len());
        packet.extend_from_slice(&[PKT_DATA, 0, 0, 0, 0]);
        packet[1..5].copy_from_slice(&sid.to_le_bytes());
        packet.extend_from_slice(payload);
        sess.send_stream_packet(sid, &packet)
    }

    fn flush_downlink_gate(sess: &Session, sid: u32, gate: &mut Vec<u8>) -> bool {
        if gate.is_empty() {
            return true;
        }
        let ok = send_downlink(sess, sid, gate);
        gate.clear();
        ok
    }

    enum DownlinkRead {
        Data(usize),
        Eof,
        Error,
        Quiet,
    }

    async fn run_job(sess: &Session, job: &Job) {
        let sid = job.sid;
        let mut replay = Vec::new();
        let mut proxy_attempts = 0u32;
        let mut use_proxy = false;

        loop {
            let (host, port) = if use_proxy {
                let Some(proxy) = sess.cfg.pyip.as_ref() else {
                    break;
                };
                (proxy.host.as_str(), proxy.port)
            } else {
                (job.host.as_ref(), job.port)
            };

            let requested_dials = if use_proxy { 1 } else { CONCURRENT_DIALS };
            let mut dials = 0;
            while dials < requested_dials && sess.limits.reserve() {
                dials += 1;
            }
            if dials == 0 {
                sess.close_stream(sid, REASON_THROTTLED);
                return;
            }
            let attempt = run_attempt(sess, job, host, port, dials, &replay).await;
            match attempt.end {
                End::Cancelled => return,
                End::Idle => {
                    sess.close_stream(sid, REASON_DATA_TIMEOUT);
                    return;
                }
                End::Eof | End::Error if !attempt.confirmed && attempt.replayable => {
                    replay = attempt.replay;
                    if sess.cfg.pyip.is_none() {
                        close_attempt(sess, sid, attempt.end, attempt.error.as_deref());
                        return;
                    }
                    if proxy_attempts >= PYIP_RETRIES {
                        close_attempt(sess, sid, attempt.end, attempt.error.as_deref());
                        return;
                    }
                    use_proxy = true;
                    proxy_attempts += 1;
                    if let Some(proxy) = sess.cfg.pyip.as_ref() {
                        ::worker::console_log!(
                            "[wisp] retry {}/{} via PYIP {}:{}",
                            proxy_attempts,
                            PYIP_RETRIES,
                            proxy.host,
                            proxy.port
                        );
                    }
                }
                End::Eof | End::Error => {
                    close_attempt(sess, sid, attempt.end, attempt.error.as_deref());
                    return;
                }
            }
        }

        sess.close_stream(sid, REASON_NETWORK_ERROR);
    }

    fn close_attempt(sess: &Session, sid: u32, end: End, error: Option<&str>) {
        let reason = match (end, error) {
            (End::Error, Some(message)) => {
                if errors::is_subrequest_limit(message) {
                    sess.limits.start_drain("subrequest budget exhausted");
                }
                errors::map(message)
            }
            (End::Error, None) => REASON_NETWORK_ERROR,
            _ => REASON_VOLUNTARY,
        };
        sess.close_stream(sid, reason);
    }

    enum DialError {
        Error(String),
        Cancelled,
    }

    async fn dial_once(job: &Job, host: &str, port: u16) -> Result<Socket, DialError> {
        let mut sock = Socket::builder()
            .secure_transport(SecureTransport::Off) // the client's TLS runs end to end
            .allow_half_open(false)
            .connect(connect_host(host), port)
            .map_err(|e| DialError::Error(e.to_string()))?;
        match race(
            sock.opened(),
            race(cancelled(job), sleep_ms(DIAL_TIMEOUT_MS)),
        )
        .await
        {
            Either::Left(Ok(_)) => Ok(sock),
            Either::Left(Err(e)) => {
                close_socket(&mut sock).await;
                Err(DialError::Error(e.to_string()))
            }
            Either::Right(Either::Left(())) => {
                close_socket(&mut sock).await;
                Err(DialError::Cancelled)
            }
            Either::Right(Either::Right(())) => {
                close_socket(&mut sock).await;
                Err(DialError::Error("connect timed out".to_string()))
            }
        }
    }

    async fn dial_socket(
        job: &Job,
        host: &str,
        port: u16,
        attempts: u32,
    ) -> Result<Socket, DialError> {
        let attempts = attempts.max(1);
        if attempts == 1 {
            return dial_once(job, host, port).await;
        }
        let mut first = Box::pin(dial_once(job, host, port));
        let mut second = Box::pin(dial_once(job, host, port));
        match select(first.as_mut(), second.as_mut()).await {
            Either::Left((Ok(sock), _)) => Ok(sock),
            Either::Left((Err(DialError::Cancelled), _)) => Err(DialError::Cancelled),
            Either::Left((Err(first_error), _)) => match second.await {
                Ok(sock) => Ok(sock),
                Err(DialError::Cancelled) => Err(DialError::Cancelled),
                Err(DialError::Error(_)) => Err(first_error),
            },
            Either::Right((Ok(sock), _)) => Ok(sock),
            Either::Right((Err(DialError::Cancelled), _)) => Err(DialError::Cancelled),
            Either::Right((Err(second_error), _)) => match first.await {
                Ok(sock) => Ok(sock),
                Err(DialError::Cancelled) => Err(DialError::Cancelled),
                Err(DialError::Error(_)) => Err(second_error),
            },
        }
    }

    async fn run_attempt(
        sess: &Session,
        job: &Job,
        host: &str,
        port: u16,
        dials: u32,
        initial_replay: &[u8],
    ) -> Attempt {
        let sid = job.sid;
        let mut sock = match dial_socket(job, host, port, dials).await {
            Ok(sock) => sock,
            Err(DialError::Error(error)) => {
                return Attempt {
                    end: End::Error,
                    replay: initial_replay.to_vec(),
                    confirmed: false,
                    replayable: initial_replay.len() <= PYIP_REPLAY_LIMIT,
                    error: Some(error),
                };
            }
            Err(DialError::Cancelled) => {
                return Attempt {
                    end: End::Cancelled,
                    replay: Vec::new(),
                    confirmed: false,
                    replayable: false,
                    error: None,
                };
            }
        };

        if !initial_replay.is_empty() && sock.write_all(initial_replay).await.is_err() {
            close_socket(&mut sock).await;
            return Attempt {
                end: End::Error,
                replay: initial_replay.to_vec(),
                confirmed: false,
                replayable: initial_replay.len() <= PYIP_REPLAY_LIMIT,
                error: Some("initial replay write failed".to_string()),
            };
        }

        let (mut rd, mut wr) = tokio::io::split(sock);
        let confirmed = Cell::new(false);
        let replayable = Cell::new(initial_replay.len() <= PYIP_REPLAY_LIMIT);
        let pending = RefCell::new(initial_replay.to_vec());
        let last = Cell::new(now_ms());
        let end = {
            let c2u = async {
                loop {
                    let Some((batch, sizes)) = next_uplink_batch(sess, job).await else {
                        return End::Cancelled;
                    };
                    if wr.write_all(&batch).await.is_err() {
                        if !confirmed.get() {
                            remember_replay(&pending, &replayable, &batch);
                        }
                        for size in sizes {
                            sess.ack(sid, size);
                        }
                        return End::Error;
                    }
                    for size in sizes {
                        sess.ack(sid, size);
                    }
                    if !confirmed.get() {
                        remember_replay(&pending, &replayable, &batch);
                    }
                    last.set(now_ms());
                }
            };
            let u2c = async {
                let mut read_buf = vec![0u8; DOWNLINK_READ_CHUNK];
                let mut gate = Vec::with_capacity(DOWNLINK_PACK_LIMIT);
                let mut quiet_rounds = 0u32;
                let mut bytes_since_yield = 0usize;
                loop {
                    if !wait_downlink_room(sess, job).await {
                        return End::Cancelled;
                    }
                    let step = if gate.is_empty() {
                        match rd.read(&mut read_buf).await {
                            Ok(0) => DownlinkRead::Eof,
                            Ok(n) => DownlinkRead::Data(n),
                            Err(_) => DownlinkRead::Error,
                        }
                    } else {
                        match race(rd.read(&mut read_buf), sleep_ms(1)).await {
                            Either::Left(Ok(0)) => DownlinkRead::Eof,
                            Either::Left(Ok(n)) => DownlinkRead::Data(n),
                            Either::Left(Err(_)) => DownlinkRead::Error,
                            Either::Right(()) => DownlinkRead::Quiet,
                        }
                    };
                    match step {
                        DownlinkRead::Quiet => {
                            quiet_rounds += 1;
                            if gate.len() < DOWNLINK_LOW_WATER
                                && quiet_rounds < DOWNLINK_QUIET_ROUNDS
                            {
                                continue;
                            }
                            if !flush_downlink_gate(sess, sid, &mut gate) {
                                return End::Cancelled;
                            }
                            quiet_rounds = 0;
                        }
                        DownlinkRead::Data(n) => {
                            if !confirmed.replace(true) {
                                pending.borrow_mut().clear();
                            }
                            let chunk = &read_buf[..n];
                            if n >= DOWNLINK_PACK_LIMIT {
                                if !flush_downlink_gate(sess, sid, &mut gate) {
                                    return End::Cancelled;
                                }
                                for piece in chunk.chunks(DOWNLINK_PACK_LIMIT) {
                                    if !send_downlink(sess, sid, piece) {
                                        return End::Cancelled;
                                    }
                                }
                            } else {
                                if gate.len() + n > DOWNLINK_PACK_LIMIT
                                    && !flush_downlink_gate(sess, sid, &mut gate)
                                {
                                    return End::Cancelled;
                                }
                                gate.extend_from_slice(chunk);
                                if gate.len() >= DOWNLINK_PACK_LIMIT
                                    || DOWNLINK_PACK_LIMIT - gate.len() < DOWNLINK_TAIL
                                {
                                    if !flush_downlink_gate(sess, sid, &mut gate) {
                                        return End::Cancelled;
                                    }
                                }
                            }
                            quiet_rounds = 0;
                            last.set(now_ms());
                            bytes_since_yield += n;
                            if bytes_since_yield >= DOWNLINK_YIELD_BYTES {
                                bytes_since_yield = 0;
                                yield_now().await;
                            }
                        }
                        DownlinkRead::Eof => {
                            if !flush_downlink_gate(sess, sid, &mut gate) {
                                return End::Cancelled;
                            }
                            return End::Eof;
                        }
                        DownlinkRead::Error => {
                            if !flush_downlink_gate(sess, sid, &mut gate) {
                                return End::Cancelled;
                            }
                            return End::Error;
                        }
                    }
                }
            };
            let idle = async {
                loop {
                    let quiet = now_ms().saturating_sub(last.get());
                    if quiet >= STREAM_IDLE_MS {
                        return End::Idle;
                    }
                    // Under pressure (jobs waiting for a head) a silent stream yields early.
                    if quiet >= PRESSURE_IDLE_MS && !sess.jobs.connect_rx.is_empty() {
                        return End::Idle;
                    }
                    sleep_ms((STREAM_IDLE_MS - quiet).min(1_000)).await;
                }
            };
            match race(c2u, race(u2c, idle)).await {
                Either::Left(e) | Either::Right(Either::Left(e)) | Either::Right(Either::Right(e)) => e,
            }
        };
        let mut sock = rd.unsplit(wr);
        close_socket(&mut sock).await;
        Attempt {
            end,
            replay: if confirmed.get() || !replayable.get() {
                Vec::new()
            } else {
                pending.into_inner()
            },
            confirmed: confirmed.get(),
            replayable: replayable.get(),
            error: None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::connect_head;
    use super::codec::*;
    use super::consts::*;
    use super::errors;
    use super::limits::Limits;
    use super::session::{continue_due, policy};

    #[test]
    fn handshake_continue_bytes() {
        assert_eq!(continue_packet(0, 128), vec![0x03, 0, 0, 0, 0, 0x80, 0, 0, 0]);
    }

    #[test]
    fn packet_layout_little_endian() {
        assert_eq!(close_packet(0x0102_0304, 0x48), vec![0x04, 4, 3, 2, 1, 0x48]);
        let f = decode(&[0x01, 9, 0, 0, 0, 1, 0x50, 0x00, b'a']).unwrap();
        assert_eq!((f.kind, f.sid), (0x01, 9));
        let c = decode_connect(f.payload).unwrap();
        assert_eq!((c.stream_type, c.port, c.host), (1, 80, &b"a"[..]));
        assert!(decode(&[1, 2, 3, 4]).is_none());
        assert!(decode_connect(&[1, 80, 0]).is_none());
    }

    #[test]
    fn continue_never_overstates() {
        let buf = 128;
        let mut credit = buf; // initial window from the stream-0 CONTINUE
        let mut queued = 0u32;
        // client sends its whole window
        for _ in 0..128 {
            credit -= 1;
            queued += 1;
        }
        assert!(queued + credit <= buf);
        // drain 63: not yet half
        for _ in 0..63 {
            queued -= 1;
            assert_eq!(continue_due(buf, queued, &mut credit), None);
        }
        queued -= 1; // 64 freed
        assert_eq!(continue_due(buf, queued, &mut credit), Some(64));
        assert_eq!(queued + credit, buf);
        // with packets still in flight (credit > 0) the advertisement shrinks accordingly
        let mut credit = 40;
        assert_eq!(continue_due(buf, 0, &mut credit), Some(88));
        assert_eq!(credit, 128);
    }

    #[test]
    fn subrequest_drain() {
        let l = Limits::new(47, 1_000_000);
        for _ in 0..46 {
            assert!(l.reserve());
            assert!(!l.draining());
        }
        assert!(l.reserve()); // the 47th still runs
        assert!(l.draining());
        assert!(!l.reserve());
        assert_eq!(l.used(), 47);
    }

    #[test]
    fn cpu_drain() {
        let l = Limits::new(47, 100);
        l.charge(99);
        assert!(!l.draining());
        l.charge(1);
        assert!(l.draining());
    }

    #[test]
    fn policy_checks() {
        assert_eq!(policy::check("localhost", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("a.b.localhost", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("metadata.google.internal", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("10.0.0.1", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("100.64.1.1", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("169.254.169.254", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("::1", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("::ffff:192.168.1.1", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("fe80::1", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("fd00::1", 80), Err(REASON_BLOCKED));
        assert_eq!(policy::check("example.com", 25), Err(REASON_BLOCKED));
        assert_eq!(policy::check("example.com", 443), Ok(()));
        assert_eq!(policy::check("8.8.8.8", 53), Ok(()));
        assert_eq!(policy::check("2606:4700::1111", 443), Ok(()));
        assert_eq!(policy::check("::ffff:8.8.8.8", 443), Ok(()));
        assert_eq!(policy::check("1::2::3", 80), Err(REASON_INVALID));
        assert_eq!(policy::normalize("[::1]"), "::1");
        assert_eq!(policy::normalize("Example.COM."), "example.com");
        assert!(!policy::host_shape_ok("a b"));
        assert!(!policy::host_shape_ok(""));
        assert!(!policy::host_shape_ok(&"a".repeat(254)));
        assert!(policy::host_shape_ok("example.com"));
    }

    #[test]
    fn error_mapping() {
        assert_eq!(errors::map("connect ECONNREFUSED: connection refused"), REASON_REFUSED);
        assert_eq!(errors::map("Connection timed out"), REASON_TIMEOUT);
        assert_eq!(errors::map("DNS lookup failed: could not resolve host"), REASON_UNREACHABLE);
        assert_eq!(
            errors::map("proxy request failed, cannot connect to the specified address"),
            REASON_BLOCKED
        );
        assert_eq!(errors::map("TCP Loop detected"), REASON_BLOCKED);
        assert_eq!(errors::map("Too many subrequests."), REASON_THROTTLED);
        assert_eq!(errors::map("Network connection lost."), REASON_NETWORK_ERROR);
    }

    #[test]
    fn parses_pyip_endpoints() {
        assert_eq!(parse_proxy_endpoint("proxy.example"), Some(ProxyEndpoint {
            host: "proxy.example".into(),
            port: 443,
        }));
        assert_eq!(parse_proxy_endpoint("proxy.example:8443"), Some(ProxyEndpoint {
            host: "proxy.example".into(),
            port: 8443,
        }));
        assert_eq!(parse_proxy_endpoint("proxy.example.tp2053"), Some(ProxyEndpoint {
            host: "proxy.example.tp2053".into(),
            port: 2053,
        }));
        assert_eq!(parse_proxy_endpoint("[2001:db8::1]"), Some(ProxyEndpoint {
            host: "[2001:db8::1]".into(),
            port: 443,
        }));
        assert_eq!(parse_proxy_endpoint("[2001:db8::1]:8443"), Some(ProxyEndpoint {
            host: "[2001:db8::1]".into(),
            port: 8443,
        }));
        assert_eq!(parse_proxy_endpoint("2001:db8::1"), Some(ProxyEndpoint {
            host: "2001:db8::1".into(),
            port: 443,
        }));
        assert_eq!(parse_proxy_endpoint(""), None);
    }

    #[test]
    fn brackets_bare_ipv6_for_connect() {
        assert_eq!(connect_head::connect_host("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(connect_head::connect_host("[2001:db8::1]"), "[2001:db8::1]");
        assert_eq!(connect_head::connect_host("example.com"), "example.com");
    }

    #[test]
    fn config_clamps() {
        let c = super::Config::from_vars(|k| match k {
            "CONNECT_HEADS" => Some("7".into()),
            "SUBREQUEST_SOFT_LIMIT" => Some("80".into()),
            "PATH_PREFIX" => Some("secret".into()),
            "PYIP" => Some("proxy.example.tp2053".into()),
            _ => None,
        });
        assert_eq!((c.connect_heads, c.subrequest_soft), (6, 49));
        assert_eq!(c.path_prefix, "/secret/");
        assert_eq!(c.pyip.unwrap().port, 2053);
        let d = super::Config::from_vars(|_| None);
        assert_eq!((d.connect_heads, d.buffer_packets, d.subrequest_soft), (6, 128, 47));
        assert_eq!(d.path_prefix, "/");
        assert!(d.pyip.is_none());
    }
}
