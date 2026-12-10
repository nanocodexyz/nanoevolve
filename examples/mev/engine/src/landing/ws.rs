//! Zero-dependency dual-node RFC6455 WebSocket ingestion for `newHeads` and
//! `newPendingTransactions` over plain `ws://` TCP connections (no proxy).
//!
//! Spawns one background OS thread per configured WS endpoint (up to [MAX_WS_ENDPOINTS]),
//! automatically reconnecting with 1s backoff. Parsed headers and pending transactions are pushed
//! into bounded `std::sync::mpsc::SyncSender` channels via `try_send` so reader threads never
//! block. A fixed-size 2-way set-associative hash table deduplicates pending transaction hashes
//! across dual nodes before full JSON deserialization.

use alloy_primitives::{B256, keccak256};
use alloy_rpc_types_eth::Transaction;
use serde_json::Value;
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_WS_ENDPOINTS: usize = 8;
pub const HEAD_CHANNEL_CAP: usize = 64;
pub const PENDING_CHANNEL_CAP: usize = 2048;
/// Explicit upper bound on a single RFC6455 frame / reassembled message (8 MiB).
pub const MAX_WS_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Maximum continuation fragments allowed for one logical message.
pub const MAX_WS_FRAGMENTS: usize = 64;
/// Maximum HTTP upgrade response header size (16 KiB).
pub const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
/// Reconnect a quiet socket if no frames arrive for this long (30s > 2.5 Ethereum slots).
pub const IDLE_RECONNECT_MS: u64 = 30_000;

pub const OP_CONT: u8 = 0x0;
pub const OP_TEXT: u8 = 0x1;
pub const OP_BINARY: u8 = 0x2;
pub const OP_CLOSE: u8 = 0x8;
pub const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

/// Parsed `eth_subscribe("newHeads")` notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WsHeadEvent {
    pub number: u64,
    pub timestamp: u64,
    pub base_fee_per_gas: u128,
    pub received_ms: u64,
}

/// Decoded single RFC6455 frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsFrame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

/// Parsed plain `ws://` target endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsTarget {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Snapshot of live WS ingestion counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WsStatsSnapshot {
    pub endpoints: usize,
    pub connected_nodes: u64,
    pub heads_received: u64,
    pub pending_received: u64,
    pub pending_deduped: u64,
    pub pending_dropped: u64,
    pub reconnects: u64,
    pub last_event_ms: u64,
    pub latest_head: u64,
}

struct WsStats {
    connected_nodes: AtomicU64,
    heads_received: AtomicU64,
    pending_received: AtomicU64,
    pending_deduped: AtomicU64,
    pending_dropped: AtomicU64,
    reconnects: AtomicU64,
    last_event_ms: AtomicU64,
    latest_head: AtomicU64,
}

impl Default for WsStats {
    fn default() -> Self {
        Self {
            connected_nodes: AtomicU64::new(0),
            heads_received: AtomicU64::new(0),
            pending_received: AtomicU64::new(0),
            pending_deduped: AtomicU64::new(0),
            pending_dropped: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            last_event_ms: AtomicU64::new(0),
            latest_head: AtomicU64::new(0),
        }
    }
}

/// Bounded, zero-allocation O(1) 2-way set-associative pending tx hash deduplicator (8192 slots).
const DEDUP_SETS: usize = 4096;
struct SharedTxDedup {
    ways: [[B256; 2]; DEDUP_SETS],
    next_way: [u8; DEDUP_SETS],
}

impl SharedTxDedup {
    fn new_boxed() -> Box<Self> {
        Box::new(Self {
            ways: [[B256::ZERO; 2]; DEDUP_SETS],
            next_way: [0u8; DEDUP_SETS],
        })
    }

    /// Returns `true` if `hash` was not recently seen (and records it); `false` if duplicate.
    fn insert_if_new(&mut self, hash: B256) -> bool {
        if hash.is_zero() {
            return true;
        }
        let b = hash.as_slice();
        let idx = (((b[0] as usize) << 8) | (b[1] as usize)) & (DEDUP_SETS - 1);
        let slot = &mut self.ways[idx];
        if slot[0] == hash || slot[1] == hash {
            return false;
        }
        let w = (self.next_way[idx] & 1) as usize;
        slot[w] = hash;
        self.next_way[idx] = self.next_way[idx].wrapping_add(1);
        true
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn next_nonce_bytes() -> [u8; 32] {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut seed = [0u8; 24];
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    seed[0..8].copy_from_slice(&nanos.to_le_bytes());
    seed[8..16].copy_from_slice(&c.to_le_bytes());
    seed[16..24].copy_from_slice(&pid.to_le_bytes());
    keccak256(seed).0
}

fn next_mask_key() -> [u8; 4] {
    let h = next_nonce_bytes();
    [h[0], h[1], h[2], h[3]]
}

/// Parses a plain `ws://host[:port][/path]` URL. Rejects `wss://` or malformed URLs.
pub fn parse_ws_url(url: &str) -> Result<WsTarget, String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("ws://")
        .ok_or_else(|| format!("expected ws:// URL, got '{trimmed}'"))?;
    let (authority, path) = match rest.find('/') {
        Some(pos) => (&rest[..pos], rest[pos..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() {
        return Err(format!("empty host in WS URL '{trimmed}'"));
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| format!("unclosed IPv6 host in WS URL '{trimmed}'"))?;
        let h = &after_open[..close];
        let rem = &after_open[close + 1..];
        let p = if let Some(p_str) = rem.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|e| format!("invalid port in WS URL '{trimmed}': {e}"))?
        } else if rem.is_empty() {
            8546
        } else {
            return Err(format!("invalid authority in WS URL '{trimmed}'"));
        };
        (format!("[{h}]"), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|e| format!("invalid port in WS URL '{trimmed}': {e}"))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), 8546)
    };
    if host.is_empty() || port == 0 {
        return Err(format!("invalid host/port in WS URL '{trimmed}'"));
    }
    Ok(WsTarget { host, port, path })
}

/// Derives `ws://` URLs from comma-separated `--rpc` URLs (`http://host:8545` -> `ws://host:8546`),
/// unless explicitly overridden by `--ws-rpc`. Passing `--ws-rpc none` or `off` disables WS.
pub fn derive_ws_urls(rpc_urls: &str, ws_override: Option<&str>) -> Vec<String> {
    if let Some(ov) = ws_override {
        let t = ov.trim();
        if t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("off") {
            return Vec::new();
        }
        if !t.is_empty() {
            let mut out = Vec::new();
            for raw in t.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if parse_ws_url(raw).is_ok() && !out.iter().any(|u| u == raw) {
                    out.push(raw.to_string());
                    if out.len() >= MAX_WS_ENDPOINTS {
                        break;
                    }
                }
            }
            return out;
        }
    }

    let mut out = Vec::new();
    for raw in rpc_urls.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let derived = if raw.starts_with("ws://") {
            Some(raw.to_string())
        } else if let Some(rest) = raw.strip_prefix("http://") {
            let (authority, path) = match rest.find('/') {
                Some(pos) => (&rest[..pos], &rest[pos..]),
                None => (rest, ""),
            };
            if authority.is_empty() {
                None
            } else if let Some(after_open) = authority.strip_prefix('[') {
                after_open.find(']').map(|close| {
                    let h = &authority[..=close + 1];
                    let rem = &authority[close + 2..];
                    let new_port = match rem.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()) {
                        Some(8545) | None => 8546,
                        Some(p) => p,
                    };
                    format!("ws://{h}:{new_port}{path}")
                })
            } else if let Some((h, p_str)) = authority.rsplit_once(':') {
                let new_port = match p_str.parse::<u16>() {
                    Ok(8545) => 8546,
                    Ok(p) => p,
                    Err(_) => 8546,
                };
                Some(format!("ws://{h}:{new_port}{path}"))
            } else {
                Some(format!("ws://{authority}:8546{path}"))
            }
        } else {
            // Plain TcpStream client does not wrap TLS; https:// falls back cleanly to HTTP polling.
            None
        };

        if let Some(u) = derived
            && parse_ws_url(&u).is_ok()
            && !out.iter().any(|existing| existing == &u)
        {
            out.push(u);
            if out.len() >= MAX_WS_ENDPOINTS {
                break;
            }
        }
    }
    out
}

/// Encodes a client-to-server RFC6455 frame (always masked per RFC6455 section 5.1).
pub fn encode_frame(opcode: u8, payload: &[u8], mask_key: [u8; 4], fin: bool) -> Vec<u8> {
    assert!(opcode <= 0x0f, "invalid RFC6455 opcode");
    assert!(payload.len() <= MAX_WS_FRAME_BYTES, "WS frame exceeds MAX_WS_FRAME_BYTES");
    let len = payload.len();
    let header_len = 2 + if len < 126 { 0 } else if len <= 65_535 { 2 } else { 8 } + 4;
    let mut out = Vec::with_capacity(header_len + len);
    out.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0f));
    if len < 126 {
        out.push(0x80 | (len as u8));
    } else if len <= 65_535 {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask_key);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask_key[i & 3]);
    }
    out
}

/// Decodes one RFC6455 frame (supports short, 126-extended, and 127-extended lengths; masked or unmasked).
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<WsFrame> {
    let mut hdr = [0u8; 2];
    reader.read_exact(&mut hdr)?;
    let fin = (hdr[0] & 0x80) != 0;
    let opcode = hdr[0] & 0x0f;
    let masked = (hdr[1] & 0x80) != 0;
    let len_code = hdr[1] & 0x7f;
    let payload_len: usize = match len_code {
        0..=125 => len_code as usize,
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext)?;
            u16::from_be_bytes(ext) as usize
        }
        127 => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext)?;
            let raw = u64::from_be_bytes(ext);
            usize::try_from(raw).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "WS frame length overflow")
            })?
        }
        _ => unreachable!(),
    };
    if payload_len > MAX_WS_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("WS frame length {payload_len} exceeds max {MAX_WS_FRAME_BYTES}"),
        ));
    }
    let mask_key = if masked {
        let mut m = [0u8; 4];
        reader.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
        if let Some(m) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
    }
    Ok(WsFrame { fin, opcode, payload })
}

fn parse_hex_u64(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let s = v.as_str()?;
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u64::from_str_radix(hex, 16).ok()
}

fn parse_hex_u128(v: &Value) -> Option<u128> {
    if let Some(n) = v.as_u64() {
        return Some(n as u128);
    }
    let s = v.as_str()?;
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u128::from_str_radix(hex, 16).ok()
}

/// Parses a `newHeads` subscription `result` JSON object into [WsHeadEvent].
pub fn parse_new_head(result: &Value, received_ms: u64) -> Option<WsHeadEvent> {
    let number = parse_hex_u64(result.get("number")?)?;
    let timestamp = parse_hex_u64(result.get("timestamp")?)?;
    let base_fee_per_gas = result
        .get("baseFeePerGas")
        .and_then(parse_hex_u128)
        .unwrap_or(0);
    Some(WsHeadEvent {
        number,
        timestamp,
        base_fee_per_gas,
        received_ms,
    })
}

/// Parses a `newPendingTransactions` full-tx `result` JSON object into `alloy_rpc_types_eth::Transaction`.
pub fn parse_pending_tx(result: &Value) -> Option<Transaction> {
    if !result.is_object() {
        return None;
    }
    serde_json::from_value::<Transaction>(result.clone()).ok()
}

fn perform_handshake(target: &WsTarget) -> io::Result<BufReader<TcpStream>> {
    let addr_str = format!("{}:{}", target.host, target.port);
    let mut last_err = io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved addresses");
    let mut stream_opt = None;
    for sock_addr in addr_str.to_socket_addrs()? {
        match TcpStream::connect_timeout(&sock_addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(e) => last_err = e,
        }
    }
    let mut stream = stream_opt.ok_or(last_err)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

    let nonce = next_nonce_bytes();
    let ws_key = base64_encode(&nonce[..16]);
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        target.path, target.host, target.port, ws_key
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut header_buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while header_buf.len() < MAX_HTTP_HEADER_BYTES {
        reader.read_exact(&mut byte)?;
        header_buf.push(byte[0]);
        if header_buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !header_buf.ends_with(b"\r\n\r\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WS HTTP upgrade header exceeded limit or truncated",
        ));
    }
    let status_line_end = header_buf
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(header_buf.len());
    let status_line = std::str::from_utf8(&header_buf[..status_line_end]).unwrap_or("");
    if !status_line.contains(" 101 ") && !status_line.ends_with(" 101") {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("WS handshake rejected: {status_line}"),
        ));
    }
    Ok(reader)
}

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let encoded = encode_frame(opcode, payload, next_mask_key(), true);
    stream.write_all(&encoded)?;
    stream.flush()
}

/// Reads the next complete logical message (handling fragmentation and ping/pong/close control frames).
/// Returns `Ok(None)` on clean close or timeout so caller can check stop/idle flags.
fn read_next_message<R: Read>(
    reader: &mut R,
    write_pong: &mut impl FnMut(u8, &[u8]) -> io::Result<()>,
) -> io::Result<Option<Vec<u8>>> {
    let mut assembling: Option<Vec<u8>> = None;
    let mut fragments = 0usize;

    loop {
        let frame = read_frame(reader)?;
        match frame.opcode {
            OP_PING => {
                // RFC6455: control frames may be injected mid-fragment; reply immediately with Pong.
                write_pong(OP_PONG, &frame.payload)?;
                continue;
            }
            OP_PONG => continue,
            OP_CLOSE => {
                let _ = write_pong(OP_CLOSE, &frame.payload[..frame.payload.len().min(2)]);
                return Ok(None);
            }
            OP_TEXT | OP_BINARY => {
                if frame.fin {
                    return Ok(Some(frame.payload));
                }
                assembling = Some(frame.payload);
                fragments = 1;
            }
            OP_CONT => {
                let Some(buf) = assembling.as_mut() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected WS continuation frame",
                    ));
                };
                fragments += 1;
                if fragments > MAX_WS_FRAGMENTS
                    || buf.len().saturating_add(frame.payload.len()) > MAX_WS_FRAME_BYTES
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "fragmented WS message exceeds bounds",
                    ));
                }
                buf.extend_from_slice(&frame.payload);
                if frame.fin {
                    return Ok(assembling.take());
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown WS opcode 0x{:x}", frame.opcode),
                ));
            }
        }
    }
}

fn sleep_interruptible(total: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(100);
    let mut rem = total;
    while !rem.is_zero() && !stop.load(Ordering::Relaxed) {
        let d = rem.min(step);
        thread::sleep(d);
        rem = rem.saturating_sub(d);
    }
}

struct ConnectedGuard<'a>(&'a AtomicU64);
impl Drop for ConnectedGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ws_worker(
    url: String,
    target: WsTarget,
    stop: Arc<AtomicBool>,
    head_tx: SyncSender<WsHeadEvent>,
    pending_tx: SyncSender<Transaction>,
    dedup: Arc<Mutex<Box<SharedTxDedup>>>,
    stats: Arc<WsStats>,
) {
    let mut first_attempt = true;
    while !stop.load(Ordering::Relaxed) {
        if !first_attempt {
            stats.reconnects.fetch_add(1, Ordering::Relaxed);
            sleep_interruptible(RECONNECT_BACKOFF, &stop);
            if stop.load(Ordering::Relaxed) {
                break;
            }
        }
        first_attempt = false;

        let mut reader = match perform_handshake(&target) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("ws [{url}] connect failed: {e}");
                continue;
            }
        };

        // Subscribe to both newHeads (id=1) and full newPendingTransactions (id=2).
        let sub_heads = r#"{"jsonrpc":"2.0","id":1,"method":"eth_subscribe","params":["newHeads"]}"#;
        let sub_pending = r#"{"jsonrpc":"2.0","id":2,"method":"eth_subscribe","params":["newPendingTransactions",true]}"#;
        if write_ws_frame(reader.get_mut(), OP_TEXT, sub_heads.as_bytes()).is_err()
            || write_ws_frame(reader.get_mut(), OP_TEXT, sub_pending.as_bytes()).is_err()
        {
            continue;
        }

        stats.connected_nodes.fetch_add(1, Ordering::Relaxed);
        let _conn_guard = ConnectedGuard(&stats.connected_nodes);

        let mut head_sub_id: Option<String> = None;
        let mut pending_sub_id: Option<String> = None;
        let mut last_rx_ms = now_ms();

        while !stop.load(Ordering::Relaxed) {
            let mut writer = match reader.get_ref().try_clone() {
                Ok(w) => w,
                Err(_) => break,
            };
            let msg_res = read_next_message(&mut reader, &mut |op, data| {
                write_ws_frame(&mut writer, op, data)
            });

            match msg_res {
                Ok(Some(payload)) => {
                    let rx_ms = now_ms();
                    last_rx_ms = rx_ms;
                    stats.last_event_ms.store(rx_ms, Ordering::Relaxed);
                    handle_ws_payload(
                        &payload,
                        rx_ms,
                        &mut head_sub_id,
                        &mut pending_sub_id,
                        &head_tx,
                        &pending_tx,
                        &dedup,
                        &stats,
                    );
                }
                Ok(None) => break, // clean Close from server -> reconnect
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    if now_ms().saturating_sub(last_rx_ms) > IDLE_RECONNECT_MS {
                        break;
                    }
                    continue;
                }
                Err(_) => break,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_ws_payload(
    payload: &[u8],
    rx_ms: u64,
    head_sub_id: &mut Option<String>,
    pending_sub_id: &mut Option<String>,
    head_tx: &SyncSender<WsHeadEvent>,
    pending_tx: &SyncSender<Transaction>,
    dedup: &Mutex<Box<SharedTxDedup>>,
    stats: &WsStats,
) {
    let Ok(val) = serde_json::from_slice::<Value>(payload) else {
        return;
    };

    // Subscription confirmation: {"jsonrpc":"2.0","id":1,"result":"0x..."}
    if let Some(id) = val.get("id").and_then(Value::as_u64) {
        if let Some(sub_id) = val.get("result").and_then(Value::as_str) {
            if id == 1 {
                *head_sub_id = Some(sub_id.to_string());
            } else if id == 2 {
                *pending_sub_id = Some(sub_id.to_string());
            }
        }
        return;
    }

    if val.get("method").and_then(Value::as_str) != Some("eth_subscription") {
        return;
    }
    let Some(params) = val.get("params") else { return };
    let sub_id = params.get("subscription").and_then(Value::as_str);
    let Some(result) = params.get("result") else { return };

    let is_head = sub_id.is_some() && head_sub_id.as_deref() == sub_id;
    let is_pending = sub_id.is_some() && pending_sub_id.as_deref() == sub_id;

    if is_head || (!is_pending && result.get("number").is_some() && result.get("timestamp").is_some()) {
        if let Some(head) = parse_new_head(result, rx_ms) {
            stats.heads_received.fetch_add(1, Ordering::Relaxed);
            stats.latest_head.fetch_max(head.number, Ordering::Relaxed);
            let _ = head_tx.try_send(head);
        }
        return;
    }

    if is_pending || result.get("hash").is_some() {
        // Deduplicate across dual nodes on hash BEFORE full Transaction deserialization.
        if let Some(hash_str) = result.get("hash").and_then(Value::as_str)
            && let Ok(hash) = hash_str.parse::<B256>()
            && let Ok(mut ring) = dedup.lock()
            && !ring.insert_if_new(hash)
        {
            stats.pending_deduped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Some(tx) = parse_pending_tx(result) {
            stats.pending_received.fetch_add(1, Ordering::Relaxed);
            if matches!(pending_tx.try_send(tx), Err(TrySendError::Full(_))) {
                stats.pending_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Multi-node background WebSocket ingestor with bounded non-blocking channels.
pub struct WsIngestor {
    endpoints: usize,
    stop: Arc<AtomicBool>,
    head_rx: Receiver<WsHeadEvent>,
    pending_rx: Receiver<Transaction>,
    stats: Arc<WsStats>,
    workers: Vec<JoinHandle<()>>,
}

impl WsIngestor {
    /// Creates a disabled ingestor with zero background threads.
    pub fn empty() -> Self {
        let (_htx, head_rx) = mpsc::sync_channel(1);
        let (_ptx, pending_rx) = mpsc::sync_channel(1);
        Self {
            endpoints: 0,
            stop: Arc::new(AtomicBool::new(true)),
            head_rx,
            pending_rx,
            stats: Arc::new(WsStats::default()),
            workers: Vec::new(),
        }
    }

    /// Starts background WS reader threads for every valid `ws://` URL (capped at [MAX_WS_ENDPOINTS]).
    pub fn start(urls: Vec<String>) -> Self {
        let (head_tx, head_rx) = mpsc::sync_channel(HEAD_CHANNEL_CAP);
        let (pending_tx, pending_rx) = mpsc::sync_channel(PENDING_CHANNEL_CAP);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(WsStats::default());
        let dedup = Arc::new(Mutex::new(SharedTxDedup::new_boxed()));
        let mut workers = Vec::new();

        for (i, url) in urls.into_iter().take(MAX_WS_ENDPOINTS).enumerate() {
            let Ok(target) = parse_ws_url(&url) else {
                continue;
            };
            let stop_c = Arc::clone(&stop);
            let htx = head_tx.clone();
            let ptx = pending_tx.clone();
            let dedup_c = Arc::clone(&dedup);
            let stats_c = Arc::clone(&stats);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("mev-ws-{i}"))
                .spawn(move || run_ws_worker(url, target, stop_c, htx, ptx, dedup_c, stats_c))
            {
                workers.push(handle);
            }
        }

        let endpoints = workers.len();
        Self {
            endpoints,
            stop,
            head_rx,
            pending_rx,
            stats,
            workers,
        }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.endpoints > 0
    }

    /// Highest block number observed over WS so far (0 if none yet); lock-free.
    #[inline]
    pub fn latest_head(&self) -> u64 {
        self.stats.latest_head.load(Ordering::Relaxed)
    }

    /// True if at least one node is connected and delivered an event within `stale_ms`.
    #[inline]
    pub fn is_healthy(&self, now_ms: u64, stale_ms: u64) -> bool {
        if self.endpoints == 0 {
            return false;
        }
        let connected = self.stats.connected_nodes.load(Ordering::Relaxed) > 0;
        let last = self.stats.last_event_ms.load(Ordering::Relaxed);
        connected && last > 0 && now_ms.saturating_sub(last) <= stale_ms
    }

    /// Drains all queued `newHeads` events and returns the highest block number seen.
    pub fn drain_heads(&self) -> Option<WsHeadEvent> {
        let mut best: Option<WsHeadEvent> = None;
        loop {
            match self.head_rx.try_recv() {
                Ok(ev) => {
                    if best.is_none_or(|b| ev.number >= b.number) {
                        best = Some(ev);
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        best
    }

    /// Waits up to `timeout` for a WS head strictly greater than `last_head`, draining any newer heads.
    pub fn wait_next_head(&self, last_head: u64, timeout: Duration) -> Option<WsHeadEvent> {
        if let Some(ev) = self.drain_heads()
            && ev.number > last_head
        {
            return Some(ev);
        }
        match self.head_rx.recv_timeout(timeout) {
            Ok(mut ev) => {
                if let Some(newer) = self.drain_heads()
                    && newer.number >= ev.number
                {
                    ev = newer;
                }
                (ev.number > last_head).then_some(ev)
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        }
    }

    /// Non-blocking drain of up to `max` pending transactions into `out`.
    pub fn drain_pending(&self, out: &mut Vec<Transaction>, max: usize) -> usize {
        let mut n = 0usize;
        while n < max {
            match self.pending_rx.try_recv() {
                Ok(tx) => {
                    out.push(tx);
                    n += 1;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        n
    }

    /// Drains immediately available pending transactions, or waits up to `timeout` for the first one
    /// and then drains up to `max - 1` more without sleeping.
    pub fn recv_pending_timeout(
        &self,
        out: &mut Vec<Transaction>,
        max: usize,
        timeout: Duration,
    ) -> usize {
        if max == 0 {
            return 0;
        }
        let immediate = self.drain_pending(out, max);
        if immediate > 0 {
            return immediate;
        }
        match self.pending_rx.recv_timeout(timeout) {
            Ok(tx) => {
                out.push(tx);
                1 + self.drain_pending(out, max - 1)
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => 0,
        }
    }

    pub fn stats(&self) -> WsStatsSnapshot {
        WsStatsSnapshot {
            endpoints: self.endpoints,
            connected_nodes: self.stats.connected_nodes.load(Ordering::Relaxed),
            heads_received: self.stats.heads_received.load(Ordering::Relaxed),
            pending_received: self.stats.pending_received.load(Ordering::Relaxed),
            pending_deduped: self.stats.pending_deduped.load(Ordering::Relaxed),
            pending_dropped: self.stats.pending_dropped.load(Ordering::Relaxed),
            reconnects: self.stats.reconnects.load(Ordering::Relaxed),
            last_event_ms: self.stats.last_event_ms.load(Ordering::Relaxed),
            latest_head: self.stats.latest_head.load(Ordering::Relaxed),
        }
    }

    /// Signals all background worker threads to stop cleanly.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for WsIngestor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Do not block indefinitely on sockets in Drop; workers notice stop within READ_TIMEOUT.
        let _ = std::mem::take(&mut self.workers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encode_unmasked_server_frame(opcode: u8, payload: &[u8], fin: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            out.push(len as u8);
        } else if len <= 65_535 {
            out.push(126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn frame_encode_decode_short_126_and_127() {
        let mask = [0x37, 0xfa, 0x21, 0x3d];

        // Short (<126 bytes)
        let short = b"hello ethereum";
        let wire_short = encode_frame(OP_TEXT, short, mask, true);
        assert_eq!(wire_short[1] & 0x7f, short.len() as u8);
        let decoded = read_frame(&mut Cursor::new(&wire_short)).unwrap();
        assert!(decoded.fin);
        assert_eq!(decoded.opcode, OP_TEXT);
        assert_eq!(decoded.payload, short);

        // Medium (126..=65535 bytes -> 126 marker + 2-byte length)
        let med = vec![0xABu8; 300];
        let wire_med = encode_frame(OP_TEXT, &med, mask, true);
        assert_eq!(wire_med[1] & 0x7f, 126);
        let decoded_med = read_frame(&mut Cursor::new(&wire_med)).unwrap();
        assert_eq!(decoded_med.payload, med);

        // Large (>65535 bytes -> 127 marker + 8-byte length)
        let big = vec![0x42u8; 70_000];
        let wire_big = encode_frame(OP_BINARY, &big, mask, true);
        assert_eq!(wire_big[1] & 0x7f, 127);
        let decoded_big = read_frame(&mut Cursor::new(&wire_big)).unwrap();
        assert_eq!(decoded_big.opcode, OP_BINARY);
        assert_eq!(decoded_big.payload, big);
    }

    #[test]
    fn ping_pong_and_fragmentation_handling() {
        // Interleaved: Frag 1 -> Ping -> Frag 2 (FIN)
        let mut wire = Vec::new();
        wire.extend_from_slice(&encode_unmasked_server_frame(OP_TEXT, br#"{"hello":"#, false));
        wire.extend_from_slice(&encode_unmasked_server_frame(OP_PING, b"keepalive", true));
        wire.extend_from_slice(&encode_unmasked_server_frame(OP_CONT, br#""world"}"#, true));

        let mut pongs: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut cur = Cursor::new(&wire);
        let msg = read_next_message(&mut cur, &mut |op, data| {
            pongs.push((op, data.to_vec()));
            Ok(())
        })
        .unwrap()
        .unwrap();

        assert_eq!(msg, br#"{"hello":"world"}"#);
        assert_eq!(pongs.len(), 1);
        assert_eq!(pongs[0].0, OP_PONG);
        assert_eq!(pongs[0].1, b"keepalive");
    }

    #[test]
    fn url_derivation_and_override() {
        // Auto-derive dual HTTP endpoints :8545 -> :8546
        let derived = derive_ws_urls("http://192.0.2.1:8545, http://192.0.2.2:8545", None);
        assert_eq!(
            derived,
            vec![
                "ws://192.0.2.1:8546".to_string(),
                "ws://192.0.2.2:8546".to_string()
            ]
        );

        // Missing port defaults to 8546; https skipped cleanly
        let derived2 = derive_ws_urls("http://node.local/rpc,https://eth.example.com", None);
        assert_eq!(derived2, vec!["ws://node.local:8546/rpc".to_string()]);

        // Explicit --ws-rpc override takes precedence
        let overridden = derive_ws_urls(
            "http://192.0.2.1:8545",
            Some("ws://127.0.0.1:9546, ws://192.0.2.2:8546"),
        );
        assert_eq!(
            overridden,
            vec![
                "ws://127.0.0.1:9546".to_string(),
                "ws://192.0.2.2:8546".to_string()
            ]
        );

        // --ws-rpc none disables WS
        assert!(derive_ws_urls("http://192.0.2.1:8545", Some("none")).is_empty());

        // parse_ws_url checks
        let t = parse_ws_url("ws://192.0.2.1:8546/ws").unwrap();
        assert_eq!(t.host, "192.0.2.1");
        assert_eq!(t.port, 8546);
        assert_eq!(t.path, "/ws");
        assert!(parse_ws_url("wss://example.com").is_err());
    }

    #[test]
    fn parse_new_heads_and_pending_tx_json() {
        let head_json: Value = serde_json::json!({
            "number": "0x195d200",
            "timestamp": "0x6b19e0c3",
            "baseFeePerGas": "0x5deb60c"
        });
        let h = parse_new_head(&head_json, 123_456).unwrap();
        assert_eq!(h.number, 0x195d200);
        assert_eq!(h.timestamp, 0x6b19e0c3);
        assert_eq!(h.base_fee_per_gas, 0x5deb60c);
        assert_eq!(h.received_ms, 123_456);

        let tx_json: Value = serde_json::json!({
            "type": "0x2",
            "chainId": "0x1",
            "nonce": "0x2",
            "gas": "0x5208",
            "maxFeePerGas": "0x882b9db",
            "maxPriorityFeePerGas": "0x882b9db",
            "to": "0xf7c8da79da4cb294c4f55dfebb1b404e3e38d921",
            "value": "0x136da7a485dc328",
            "accessList": [],
            "input": "0x",
            "r": "0xcf50e4b05e2cf5dfd3e8bbe381dc660fd8553516889f8d5490a6db48daf9ed78",
            "s": "0x7573b4bae9d8f95ed8b3b00b9e560662617e5b0e20bc0d7019f47ff450201f3a",
            "yParity": "0x1",
            "v": "0x1",
            "from": "0x1111111111111111111111111111111111111111",
            "hash": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        });
        let tx = parse_pending_tx(&tx_json).expect("valid EIP-1559 pending tx");
        assert_eq!(
            tx.inner.hash(),
            &B256::repeat_byte(0xaa)
        );
        // Hash-only string notification returns None cleanly without error.
        assert!(parse_pending_tx(&serde_json::json!("0xabc")).is_none());
    }

    #[test]
    fn dedup_ring_drops_duplicate_pending_txs() {
        let mut dedup = SharedTxDedup::new_boxed();
        let h1 = B256::repeat_byte(0x11);
        let h2 = B256::repeat_byte(0x22);
        assert!(dedup.insert_if_new(h1));
        assert!(!dedup.insert_if_new(h1));
        assert!(dedup.insert_if_new(h2));
        assert!(!dedup.insert_if_new(h2));
    }

    #[test]
    #[ignore]
    fn live_dual_node_ws_15s_benchmark() {
        let raw = std::env::var("MEV_WS_RPC").unwrap_or_else(|_| "ws://127.0.0.1:8546".to_string());
        let urls: Vec<String> = raw.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        let ingestor = WsIngestor::start(urls);
        let start = std::time::Instant::now();
        let mut drained_txs = 0usize;
        let mut batch = Vec::with_capacity(256);
        let mut max_head = 0u64;
        while start.elapsed() < Duration::from_secs(15) {
            if let Some(h) = ingestor.drain_heads() {
                max_head = max_head.max(h.number);
            }
            batch.clear();
            drained_txs += ingestor.recv_pending_timeout(&mut batch, 256, Duration::from_millis(100));
        }
        let elapsed_s = start.elapsed().as_secs_f64();
        let st = ingestor.stats();
        ingestor.stop();
        eprintln!(
            "WS_LIVE_BENCH: elapsed={elapsed_s:.2}s connected={}/{} heads={} max_head={} pending_rx={} drained={} rate={:.1}tx/s deduped={} dropped={} reconnects={}",
            st.connected_nodes, st.endpoints, st.heads_received, max_head,
            st.pending_received, drained_txs, drained_txs as f64 / elapsed_s,
            st.pending_deduped, st.pending_dropped, st.reconnects
        );
        assert!(st.connected_nodes >= 1, "at least one WS node should be connected");
        assert!(st.heads_received >= 1, "expected at least 1 newHead in 15s");
        assert!(drained_txs > 0, "expected pending transactions over WS");
    }
}
