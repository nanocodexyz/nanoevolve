//! HyperCore Native WebSocket L2 Orderbook & Clearinghouse Stream Client.
//!
//! Connects to `wss://api.hyperliquid.xyz/ws` using zero extra Cargo dependencies
//! (HTTP/1.1 Upgrade via `reqwest::Response::upgrade` + RFC 6455 framer over `tokio::io`),
//! subscribing to `l2Book`, `allMids`, `activeAssetCtx`, and optional `clearinghouseState`.
//! Provides automatic exponential-backoff reconnect, JSON/RFC-6455 heartbeats, and a
//! shared lock-light freshness-checked cache that eliminates REST polling and `stale_book` skips.

use super::hl_exec::HlAccountState;
use super::shadow::parse_l2_levels;
use super::types::{MAX_L2_LEVELS, STALE_QUOTE_MS, XLevel};
use alloy_primitives::Address;
use futures_util::future::poll_fn;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;

pub const HL_WS_URL: &str = "wss://api.hyperliquid.xyz/ws";
pub const MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_HEARTBEAT_MS: u64 = 20_000;
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 45_000;
pub const DEFAULT_RECONNECT_BASE_MS: u64 = 500;
pub const DEFAULT_RECONNECT_MAX_MS: u64 = 30_000;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// HyperCore WebSocket subscription channels.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WsSubscription {
    L2Book { coin: String },
    AllMids { dex: Option<String> },
    ActiveAssetCtx { coin: String },
    ClearinghouseState { user: Address },
}

impl WsSubscription {
    pub fn to_subscribe_json(&self) -> Value {
        let sub = match self {
            Self::L2Book { coin } => json!({ "type": "l2Book", "coin": coin }),
            Self::AllMids { dex: None } => json!({ "type": "allMids" }),
            Self::AllMids { dex: Some(d) } => json!({ "type": "allMids", "dex": d }),
            Self::ActiveAssetCtx { coin } => json!({ "type": "activeAssetCtx", "coin": coin }),
            Self::ClearinghouseState { user } => {
                json!({ "type": "clearinghouseState", "user": format!("{user:#x}") })
            }
        };
        json!({ "method": "subscribe", "subscription": sub })
    }
}

/// Configuration for the HyperCore WebSocket stream.
#[derive(Clone, Debug)]
pub struct HyperCoreWsConfig {
    pub url: String,
    pub subscriptions: Vec<WsSubscription>,
    pub heartbeat_ms: u64,
    pub idle_timeout_ms: u64,
    pub reconnect_base_ms: u64,
    pub reconnect_max_ms: u64,
}

impl HyperCoreWsConfig {
    pub fn for_coins<I, S>(coins: I, user: Option<Address>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut subscriptions = vec![WsSubscription::AllMids { dex: None }];
        for c in coins {
            let coin = c.into();
            subscriptions.push(WsSubscription::L2Book { coin: coin.clone() });
            subscriptions.push(WsSubscription::ActiveAssetCtx { coin });
        }
        if let Some(u) = user {
            subscriptions.push(WsSubscription::ClearinghouseState { user: u });
        }
        Self {
            url: HL_WS_URL.to_string(),
            subscriptions,
            heartbeat_ms: DEFAULT_HEARTBEAT_MS,
            idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
            reconnect_base_ms: DEFAULT_RECONNECT_BASE_MS,
            reconnect_max_ms: DEFAULT_RECONNECT_MAX_MS,
        }
    }

    /// Add HIP-3 DEX `allMids` subscriptions for builder-deployed perp DEXs.
    pub fn with_hip3_dexs<I, S>(mut self, dexs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for d in dexs {
            self.subscriptions.push(WsSubscription::AllMids { dex: Some(d.into()) });
        }
        self
    }
}

/// Cached L2 orderbook entry with both raw JSON (compatible with `quote::price`)
/// and pre-parsed top levels for fast lookup.
#[derive(Clone, Debug)]
pub struct CachedL2Book {
    pub raw: Value,
    pub bids: [XLevel; MAX_L2_LEVELS],
    pub asks: [XLevel; MAX_L2_LEVELS],
    pub bid_count: u8,
    pub ask_count: u8,
    pub book_time_ms: u64,
    pub received_ms: u64,
}

/// Cached live `activeAssetCtx` / `activeSpotAssetCtx` update.
#[derive(Clone, Copy, Debug, Default)]
pub struct CachedAssetCtx {
    pub mark_px: f64,
    pub oracle_px: f64,
    pub mid_px: f64,
    /// Hourly funding rate (raw decimal, e.g. 0.0000125 = 1.25 bps/hr).
    pub funding_hourly: f64,
    pub open_interest: f64,
    pub day_ntl_vlm: f64,
    pub updated_ms: u64,
}

/// Stream health & connection metrics.
#[derive(Clone, Copy, Debug, Default)]
pub struct WsStats {
    pub connected: bool,
    pub connects: u64,
    pub reconnects: u64,
    pub messages_received: u64,
    pub l2_updates: u64,
    pub mids_updates: u64,
    pub ctx_updates: u64,
    pub clearinghouse_updates: u64,
    pub pings_sent: u64,
    pub pongs_received: u64,
    pub last_message_ms: u64,
}

#[derive(Default)]
struct CacheInner {
    books: HashMap<String, CachedL2Book>,
    mids: HashMap<String, f64>,
    mids_updated_ms: u64,
    asset_ctxs: HashMap<String, CachedAssetCtx>,
    clearinghouse: Option<(HlAccountState, u64)>,
    stats: WsStats,
}

/// Thread-safe shared cache populated continuously by the WebSocket background task.
#[derive(Clone, Default)]
pub struct HyperCoreWsCache {
    inner: Arc<RwLock<CacheInner>>,
}

fn parse_pos_f64(v: Option<&Value>) -> Option<f64> {
    let n = v.and_then(|x| {
        x.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| x.as_f64())
    })?;
    (n.is_finite() && n > 0.0).then_some(n)
}

fn parse_any_f64(v: Option<&Value>) -> Option<f64> {
    let n = v.and_then(|x| {
        x.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| x.as_f64())
    })?;
    n.is_finite().then_some(n)
}

pub fn parse_clearinghouse_state_value(v: &Value) -> Option<HlAccountState> {
    let ms = v.get("marginSummary")?;
    let parse_f = |k: &str| parse_any_f64(ms.get(k)).unwrap_or(0.0);
    let mut open_positions = Vec::new();
    if let Some(arr) = v.get("assetPositions").and_then(|a| a.as_array()) {
        for ap in arr {
            if let Some(pos) = ap.get("position") {
                let coin = pos
                    .get("coin")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string();
                let szi = parse_any_f64(pos.get("szi")).unwrap_or(0.0);
                let epx = parse_any_f64(pos.get("entryPx")).unwrap_or(0.0);
                if szi.abs() > 0.0 && !coin.is_empty() {
                    open_positions.push((coin, szi, epx));
                }
            }
        }
    }
    Some(HlAccountState {
        account_value_usd: parse_f("accountValue"),
        withdrawable_usd: parse_any_f64(v.get("withdrawable")).unwrap_or(0.0),
        total_ntl_pos_usd: parse_f("totalNtlPos"),
        open_positions,
    })
}

impl HyperCoreWsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ingest a parsed HyperCore WebSocket JSON envelope into the cache.
    pub fn apply_ws_message(&self, msg: &Value, received_ms: u64) {
        let Some(channel) = msg.get("channel").and_then(|v| v.as_str()) else {
            return;
        };
        let Ok(mut g) = self.inner.write() else {
            return;
        };
        g.stats.messages_received = g.stats.messages_received.saturating_add(1);
        g.stats.last_message_ms = received_ms;

        match channel {
            "pong" => {
                g.stats.pongs_received = g.stats.pongs_received.saturating_add(1);
            }
            "l2Book" => {
                if let Some(data) = msg.get("data")
                    && let Some(coin) = data.get("coin").and_then(|c| c.as_str())
                    && let Some(book_time_ms) = data.get("time").and_then(|t| t.as_u64())
                {
                    let (bids, bid_count) = parse_l2_levels(data, 0);
                    let (asks, ask_count) = parse_l2_levels(data, 1);
                    if bid_count > 0 && ask_count > 0 && bids[0].px < asks[0].px {
                        g.books.insert(
                            coin.to_string(),
                            CachedL2Book {
                                raw: data.clone(),
                                bids,
                                asks,
                                bid_count,
                                ask_count,
                                book_time_ms,
                                received_ms,
                            },
                        );
                        g.stats.l2_updates = g.stats.l2_updates.saturating_add(1);
                    }
                }
            }
            "allMids" => {
                if let Some(mids) = msg
                    .get("data")
                    .and_then(|d| d.get("mids"))
                    .and_then(|m| m.as_object())
                {
                    for (coin, px_v) in mids {
                        if let Some(px) = parse_pos_f64(Some(px_v)) {
                            g.mids.insert(coin.clone(), px);
                        }
                    }
                    g.mids_updated_ms = received_ms;
                    g.stats.mids_updates = g.stats.mids_updates.saturating_add(1);
                }
            }
            "activeAssetCtx" | "activeSpotAssetCtx" => {
                if let Some(data) = msg.get("data")
                    && let Some(coin) = data.get("coin").and_then(|c| c.as_str())
                    && let Some(ctx) = data.get("ctx")
                {
                    let entry = CachedAssetCtx {
                        mark_px: parse_pos_f64(ctx.get("markPx")).unwrap_or(0.0),
                        oracle_px: parse_pos_f64(ctx.get("oraclePx")).unwrap_or(0.0),
                        mid_px: parse_pos_f64(ctx.get("midPx")).unwrap_or(0.0),
                        funding_hourly: parse_any_f64(ctx.get("funding")).unwrap_or(0.0),
                        open_interest: parse_any_f64(ctx.get("openInterest")).unwrap_or(0.0),
                        day_ntl_vlm: parse_any_f64(ctx.get("dayNtlVlm")).unwrap_or(0.0),
                        updated_ms: received_ms,
                    };
                    g.asset_ctxs.insert(coin.to_string(), entry);
                    g.stats.ctx_updates = g.stats.ctx_updates.saturating_add(1);
                }
            }
            "clearinghouseState" => {
                if let Some(data) = msg.get("data")
                    && let Some(st) = parse_clearinghouse_state_value(data)
                {
                    g.clearinghouse = Some((st, received_ms));
                    g.stats.clearinghouse_updates = g.stats.clearinghouse_updates.saturating_add(1);
                }
            }
            "webData2" => {
                if let Some(ch) = msg.get("data").and_then(|d| d.get("clearinghouseState"))
                    && let Some(st) = parse_clearinghouse_state_value(ch)
                {
                    g.clearinghouse = Some((st, received_ms));
                    g.stats.clearinghouse_updates = g.stats.clearinghouse_updates.saturating_add(1);
                }
            }
            _ => {}
        }
    }

    /// Read a fresh raw `l2Book` JSON value if its exchange timestamp and local receive timestamp
    /// are both within `max_age_ms` of `now_ms`. Returns `None` when stale or missing.
    pub fn fresh_l2_book(&self, coin: &str, now_ms: u64, max_age_ms: u64) -> Option<Value> {
        let g = self.inner.read().ok()?;
        let entry = g.books.get(coin)?;
        let recv_age = now_ms.checked_sub(entry.received_ms)?;
        if recv_age > max_age_ms {
            return None;
        }
        // Exchange book timestamp can lag or have small clock skew; enforce strict freshness on
        // book_time_ms as well so quote::price never sees a stale_book.
        let book_age = now_ms.checked_sub(entry.book_time_ms)?;
        if book_age > max_age_ms {
            return None;
        }
        Some(entry.raw.clone())
    }

    /// Read a fresh parsed L2 book snapshot (levels + timestamps).
    pub fn fresh_cached_book(&self, coin: &str, now_ms: u64, max_age_ms: u64) -> Option<CachedL2Book> {
        let g = self.inner.read().ok()?;
        let entry = g.books.get(coin)?;
        if now_ms.checked_sub(entry.received_ms).is_none_or(|a| a > max_age_ms) {
            return None;
        }
        if now_ms.checked_sub(entry.book_time_ms).is_none_or(|a| a > max_age_ms) {
            return None;
        }
        Some(entry.clone())
    }

    pub fn mid_price(&self, coin: &str, now_ms: u64, max_age_ms: u64) -> Option<f64> {
        let g = self.inner.read().ok()?;
        if now_ms.checked_sub(g.mids_updated_ms).is_none_or(|a| a > max_age_ms) {
            return None;
        }
        g.mids.get(coin).copied()
    }

    pub fn asset_ctx(&self, coin: &str, now_ms: u64, max_age_ms: u64) -> Option<CachedAssetCtx> {
        let g = self.inner.read().ok()?;
        let c = g.asset_ctxs.get(coin)?;
        if now_ms.checked_sub(c.updated_ms).is_none_or(|a| a > max_age_ms) {
            return None;
        }
        Some(*c)
    }

    pub fn clearinghouse_state(&self, now_ms: u64, max_age_ms: u64) -> Option<HlAccountState> {
        let g = self.inner.read().ok()?;
        let (st, ts) = g.clearinghouse.as_ref()?;
        if now_ms.checked_sub(*ts).is_none_or(|a| a > max_age_ms) {
            return None;
        }
        Some(st.clone())
    }

    pub fn stats(&self) -> WsStats {
        self.inner.read().map(|g| g.stats).unwrap_or_default()
    }

    pub fn fresh_book_count(&self, now_ms: u64, max_age_ms: u64) -> usize {
        self.inner
            .read()
            .map(|g| {
                g.books
                    .values()
                    .filter(|e| {
                        now_ms.checked_sub(e.received_ms).is_some_and(|a| a <= max_age_ms)
                            && now_ms.checked_sub(e.book_time_ms).is_some_and(|a| a <= max_age_ms)
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    fn set_connected(&self, connected: bool, is_reconnect: bool) {
        if let Ok(mut g) = self.inner.write() {
            g.stats.connected = connected;
            if connected {
                g.stats.connects = g.stats.connects.saturating_add(1);
                if is_reconnect {
                    g.stats.reconnects = g.stats.reconnects.saturating_add(1);
                }
            }
        }
    }

    fn bump_ping(&self) {
        if let Ok(mut g) = self.inner.write() {
            g.stats.pings_sent = g.stats.pings_sent.saturating_add(1);
        }
    }
}

/// Handle to a running background HyperCore WebSocket task.
pub struct HyperCoreWsHandle {
    pub cache: HyperCoreWsCache,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl HyperCoreWsHandle {
    /// Spawn a background reconnect + heartbeat WebSocket stream task.
    pub fn spawn(cfg: HyperCoreWsConfig) -> Self {
        let cache = HyperCoreWsCache::new();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let cache_bg = cache.clone();
        let task = tokio::spawn(async move {
            run_ws_loop(cfg, cache_bg, shutdown_rx).await;
        });
        Self { cache, shutdown_tx, task }
    }

    /// Wait up to `timeout` for the stream to connect and populate at least `min_books` fresh books.
    pub async fn wait_ready(&self, min_books: usize, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            let st = self.cache.stats();
            if st.connected && self.cache.fresh_book_count(now_ms(), STALE_QUOTE_MS * 4) >= min_books {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.cache.stats().connected
    }

    /// Signal clean shutdown of the background WebSocket stream.
    pub fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

/// Read an `l2Book` from the live WS cache first, falling back to REST `/info` only on cache miss.
pub async fn fresh_book_ws_or_rest(
    ws: Option<&HyperCoreWsCache>,
    client: &reqwest::Client,
    coin: &str,
) -> Result<Value, String> {
    if let Some(cache) = ws
        && let Some(b) = cache.fresh_l2_book(coin, now_ms(), STALE_QUOTE_MS)
    {
        return Ok(b);
    }
    super::quote::fresh_book(client, coin).await
}

/// Compute exponential reconnect backoff clamped to `[base_ms, max_ms]`.
pub fn reconnect_backoff_ms(attempt: u32, base_ms: u64, max_ms: u64) -> u64 {
    let shift = attempt.min(16);
    base_ms.saturating_mul(1u64 << shift).min(max_ms.max(base_ms))
}

async fn run_ws_loop(
    cfg: HyperCoreWsConfig,
    cache: HyperCoreWsCache,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut attempt = 0u32;
    let mut ever_connected = false;
    while !*shutdown_rx.borrow() {
        let session_start = tokio::time::Instant::now();
        match connect_ws(&cfg.url).await {
            Ok(mut conn) => {
                cache.set_connected(true, ever_connected);
                ever_connected = true;
                // Resubscribe all channels immediately on connect/reconnect.
                let mut sub_ok = true;
                for sub in &cfg.subscriptions {
                    let payload = sub.to_subscribe_json().to_string();
                    if conn.send_text(&payload).await.is_err() {
                        sub_ok = false;
                        break;
                    }
                }
                if sub_ok {
                    let _ = drive_ws_session(&mut conn, &cfg, &cache, &mut shutdown_rx).await;
                }
                cache.set_connected(false, false);
                if session_start.elapsed() >= Duration::from_secs(10) {
                    attempt = 0;
                }
            }
            Err(_) => {
                cache.set_connected(false, false);
            }
        }
        if *shutdown_rx.borrow() {
            break;
        }
        let delay = reconnect_backoff_ms(attempt, cfg.reconnect_base_ms, cfg.reconnect_max_ms);
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
            _ = shutdown_rx.changed() => { break; }
        }
    }
}

async fn drive_ws_session<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut WsStream<S>,
    cfg: &HyperCoreWsConfig,
    cache: &HyperCoreWsCache,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let mut hb = tokio::time::interval(Duration::from_millis(cfg.heartbeat_ms.max(1_000)));
    hb.tick().await; // consume immediate first tick
    let idle_limit = Duration::from_millis(cfg.idle_timeout_ms.max(cfg.heartbeat_ms + 5_000));
    let mut last_activity = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = conn.send_close().await;
                    return Ok(());
                }
            }
            _ = hb.tick() => {
                if last_activity.elapsed() > idle_limit {
                    return Err("ws heartbeat idle timeout".into());
                }
                cache.bump_ping();
                conn.send_text(r#"{"method":"ping"}"#).await?;
                conn.send_ping(b"hl").await?;
            }
            frame = conn.read_message() => {
                match frame? {
                    WsMessage::Text(txt) => {
                        last_activity = tokio::time::Instant::now();
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            cache.apply_ws_message(&val, now_ms());
                        }
                    }
                    WsMessage::Ping(payload) => {
                        last_activity = tokio::time::Instant::now();
                        conn.send_pong(&payload).await?;
                    }
                    WsMessage::Pong(_) => {
                        last_activity = tokio::time::Instant::now();
                    }
                    WsMessage::Close => {
                        let _ = conn.send_close().await;
                        return Err("ws closed by peer".into());
                    }
                    WsMessage::Binary(_) => {
                        last_activity = tokio::time::Instant::now();
                    }
                }
            }
        }
    }
}

// ============================================================================
// Pure-Rust Zero-Extra-Dep RFC 6455 WebSocket Transport over reqwest::Upgraded
// ============================================================================

#[derive(Debug, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

pub struct WsStream<S> {
    io: S,
    mask_state: u64,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsStream<S> {
    pub fn new(io: S, seed: u64) -> Self {
        Self { io, mask_state: seed ^ 0x9E37_79B9_7F4A_7C15 }
    }

    fn next_mask(&mut self) -> [u8; 4] {
        // SplitMix64 step for client frame masking key (RFC 6455 §5.3).
        self.mask_state = self.mask_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.mask_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let k = (z ^ (z >> 31)) as u32;
        k.to_be_bytes()
    }

    pub async fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    pub async fn send_ping(&mut self, payload: &[u8]) -> Result<(), String> {
        self.send_frame(0x9, payload).await
    }

    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<(), String> {
        self.send_frame(0xA, payload).await
    }

    pub async fn send_close(&mut self) -> Result<(), String> {
        self.send_frame(0x8, &[]).await
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask = self.next_mask();
        let frame = encode_client_frame(opcode, payload, mask);
        write_all_io(&mut self.io, &frame).await?;
        flush_io(&mut self.io).await
    }

    /// Read one complete WebSocket message (reassembling RFC 6455 continuation frames).
    pub async fn read_message(&mut self) -> Result<WsMessage, String> {
        let mut frag_opcode: Option<u8> = None;
        let mut frag_buf: Vec<u8> = Vec::new();

        loop {
            let (fin, opcode, payload) = self.read_raw_frame().await?;
            match opcode {
                0x8 => return Ok(WsMessage::Close),
                0x9 => return Ok(WsMessage::Ping(payload)),
                0xA => return Ok(WsMessage::Pong(payload)),
                0x1 | 0x2 => {
                    if fin {
                        return if opcode == 0x1 {
                            String::from_utf8(payload)
                                .map(WsMessage::Text)
                                .map_err(|e| format!("ws utf8: {e}"))
                        } else {
                            Ok(WsMessage::Binary(payload))
                        };
                    }
                    frag_opcode = Some(opcode);
                    frag_buf = payload;
                }
                0x0 => {
                    if frag_opcode.is_none() {
                        return Err("unexpected ws continuation frame".into());
                    }
                    if frag_buf.len().saturating_add(payload.len()) > MAX_WS_FRAME_BYTES {
                        return Err("ws fragmented message exceeds max size".into());
                    }
                    frag_buf.extend_from_slice(&payload);
                    if fin {
                        let op = frag_opcode.take().unwrap();
                        let data = std::mem::take(&mut frag_buf);
                        return if op == 0x1 {
                            String::from_utf8(data)
                                .map(WsMessage::Text)
                                .map_err(|e| format!("ws utf8: {e}"))
                        } else {
                            Ok(WsMessage::Binary(data))
                        };
                    }
                }
                other => return Err(format!("unsupported ws opcode 0x{other:x}")),
            }
        }
    }

    async fn read_raw_frame(&mut self) -> Result<(bool, u8, Vec<u8>), String> {
        let mut hdr = [0u8; 2];
        read_exact_io(&mut self.io, &mut hdr).await?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = (hdr[1] & 0x7F) as u64;
        let payload_len = if len7 < 126 {
            len7 as usize
        } else if len7 == 126 {
            let mut b = [0u8; 2];
            read_exact_io(&mut self.io, &mut b).await?;
            u16::from_be_bytes(b) as usize
        } else {
            let mut b = [0u8; 8];
            read_exact_io(&mut self.io, &mut b).await?;
            let n = u64::from_be_bytes(b);
            if n > MAX_WS_FRAME_BYTES as u64 {
                return Err("ws frame exceeds max size".into());
            }
            n as usize
        };
        if payload_len > MAX_WS_FRAME_BYTES {
            return Err("ws frame exceeds max size".into());
        }
        let mask_key = if masked {
            let mut m = [0u8; 4];
            read_exact_io(&mut self.io, &mut m).await?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            read_exact_io(&mut self.io, &mut payload).await?;
        }
        if let Some(m) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
        Ok((fin, opcode, payload))
    }
}

/// Encode a single client-to-server masked RFC 6455 frame.
pub fn encode_client_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len < 126 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

/// Upgrade an HTTPS/HTTP connection via `reqwest` HTTP/1.1 `Upgrade: websocket`.
pub async fn connect_ws(ws_url: &str) -> Result<WsStream<reqwest::Upgraded>, String> {
    let http_url = if let Some(rest) = ws_url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = ws_url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        ws_url.to_string()
    };

    let seed = now_ms() ^ 0x517C_C1B7_2722_0A95;
    let mut key_bytes = [0u8; 16];
    let mut s = seed;
    for chunk in key_bytes.chunks_exact_mut(8) {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        chunk.copy_from_slice(&s.to_be_bytes());
    }
    let ws_key = base64_encode(&key_bytes);
    let expected_accept = compute_ws_accept(&ws_key);

    let client = reqwest::Client::builder()
        .http1_only()
        .connect_timeout(Duration::from_secs(5))
        .user_agent("hl-mev/0.2")
        .build()
        .map_err(|e| format!("ws client build: {e}"))?;

    let resp = client
        .get(&http_url)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", &ws_key)
        .send()
        .await
        .map_err(|e| format!("ws handshake send: {e}"))?;

    if resp.status().as_u16() != 101 {
        return Err(format!("ws upgrade rejected: HTTP {}", resp.status()));
    }
    let got_accept = resp
        .headers()
        .get("sec-websocket-accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got_accept != expected_accept {
        return Err("ws Sec-WebSocket-Accept mismatch".into());
    }
    let upgraded = resp
        .upgrade()
        .await
        .map_err(|e| format!("ws upgrade io: {e}"))?;
    Ok(WsStream::new(upgraded, seed))
}

async fn read_exact_io<S: AsyncRead + Unpin>(io: &mut S, mut dst: &mut [u8]) -> Result<(), String> {
    while !dst.is_empty() {
        let n = poll_fn(|cx| {
            let mut rb = ReadBuf::new(dst);
            match Pin::new(&mut *io).poll_read(cx, &mut rb) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(())) => Poll::Ready(Ok(rb.filled().len())),
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            }
        })
        .await
        .map_err(|e| format!("ws read: {e}"))?;
        if n == 0 {
            return Err("ws eof".into());
        }
        dst = &mut dst[n..];
    }
    Ok(())
}

async fn write_all_io<S: AsyncWrite + Unpin>(io: &mut S, mut src: &[u8]) -> Result<(), String> {
    while !src.is_empty() {
        let n = poll_fn(|cx| Pin::new(&mut *io).poll_write(cx, src))
            .await
            .map_err(|e| format!("ws write: {e}"))?;
        if n == 0 {
            return Err("ws write zero".into());
        }
        src = &src[n..];
    }
    Ok(())
}

async fn flush_io<S: AsyncWrite + Unpin>(io: &mut S) -> Result<(), String> {
    poll_fn(|cx| Pin::new(&mut *io).poll_flush(cx))
        .await
        .map_err(|e| format!("ws flush: {e}"))
}

/// RFC 6455 §1.3 `Sec-WebSocket-Accept = base64(SHA-1(key || GUID))`.
pub fn compute_ws_accept(sec_websocket_key: &str) -> String {
    let mut input = Vec::with_capacity(sec_websocket_key.len() + WS_GUID.len());
    input.extend_from_slice(sec_websocket_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&input))
}

/// Minimal FIPS 180-4 SHA-1 used solely for RFC 6455 Sec-WebSocket-Accept verification.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn rfc6455_accept_key_matches_standard_vector() {
        // Official RFC 6455 §1.3 test vector
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn reconnect_backoff_is_exponential_and_clamped() {
        assert_eq!(reconnect_backoff_ms(0, 500, 30_000), 500);
        assert_eq!(reconnect_backoff_ms(1, 500, 30_000), 1_000);
        assert_eq!(reconnect_backoff_ms(2, 500, 30_000), 2_000);
        assert_eq!(reconnect_backoff_ms(6, 500, 30_000), 30_000);
        assert_eq!(reconnect_backoff_ms(20, 500, 30_000), 30_000);
    }

    #[test]
    fn cache_ingests_l2book_allmids_asset_ctx_and_clearinghouse() {
        let cache = HyperCoreWsCache::new();
        let t = 1_700_000_000_500u64;

        cache.apply_ws_message(
            &json!({
                "channel": "l2Book",
                "data": {
                    "coin": "HYPE",
                    "time": t - 50,
                    "levels": [
                        [{"px": "61.48", "sz": "120.5"}],
                        [{"px": "61.50", "sz": "95.0"}]
                    ]
                }
            }),
            t,
        );
        cache.apply_ws_message(
            &json!({
                "channel": "allMids",
                "data": { "mids": { "HYPE": "61.49", "xyz:AAPL": "230.5" } }
            }),
            t,
        );
        cache.apply_ws_message(
            &json!({
                "channel": "activeAssetCtx",
                "data": {
                    "coin": "xyz:AAPL",
                    "ctx": {
                        "markPx": "230.55",
                        "oraclePx": "230.40",
                        "midPx": "230.50",
                        "funding": "0.000045",
                        "openInterest": "12500.0",
                        "dayNtlVlm": "5400000.0"
                    }
                }
            }),
            t,
        );
        cache.apply_ws_message(
            &json!({
                "channel": "clearinghouseState",
                "data": {
                    "marginSummary": { "accountValue": "25000.0", "totalNtlPos": "4000.0" },
                    "withdrawable": "18500.0",
                    "assetPositions": [
                        { "position": { "coin": "HYPE", "szi": "-50.0", "entryPx": "61.40" } }
                    ]
                }
            }),
            t,
        );
        cache.apply_ws_message(&json!({ "channel": "pong" }), t);

        assert!(cache.fresh_l2_book("HYPE", t + 100, 500).is_some());
        // Beyond STALE_QUOTE_MS must be rejected as stale!
        assert!(cache.fresh_l2_book("HYPE", t + 600, 500).is_none());
        assert_eq!(cache.mid_price("HYPE", t + 50, 500), Some(61.49));
        assert_eq!(cache.mid_price("xyz:AAPL", t + 50, 500), Some(230.5));
        let ctx = cache.asset_ctx("xyz:AAPL", t + 50, 500).unwrap();
        assert!((ctx.mark_px - 230.55).abs() < 1e-9);
        assert!((ctx.funding_hourly - 0.000045).abs() < 1e-12);
        let ch = cache.clearinghouse_state(t + 50, 500).unwrap();
        assert_eq!(ch.account_value_usd, 25_000.0);
        assert_eq!(ch.open_positions.len(), 1);
        assert_eq!(ch.open_positions[0].0, "HYPE");
        let st = cache.stats();
        assert_eq!(st.l2_updates, 1);
        assert_eq!(st.mids_updates, 1);
        assert_eq!(st.ctx_updates, 1);
        assert_eq!(st.clearinghouse_updates, 1);
        assert_eq!(st.pongs_received, 1);
    }

    #[test]
    fn crossed_l2_book_is_rejected_from_ws_cache() {
        let cache = HyperCoreWsCache::new();
        let t = 10_000u64;
        cache.apply_ws_message(
            &json!({
                "channel": "l2Book",
                "data": {
                    "coin": "ETH",
                    "time": t,
                    "levels": [
                        [{"px": "3505.0", "sz": "2.0"}],
                        [{"px": "3500.0", "sz": "2.0"}]
                    ]
                }
            }),
            t,
        );
        assert!(cache.fresh_l2_book("ETH", t, 500).is_none());
    }

    #[tokio::test]
    async fn rfc6455_frame_roundtrip_and_fragmentation() {
        // Test masked single frame (16-bit extended length > 125 bytes) + fragmented text message.
        let big = "x".repeat(300);
        let f1 = encode_client_frame(0x1, big.as_bytes(), [0x11, 0x22, 0x33, 0x44]);

        // Unmasked fragmented server frames: "hello " (FIN=0, op=1) + "world" (FIN=1, op=0)
        let mut wire = f1;
        wire.push(0x01); // FIN=0, opcode=text
        wire.push(6);
        wire.extend_from_slice(b"hello ");
        wire.push(0x80); // FIN=1, opcode=continuation
        wire.push(5);
        wire.extend_from_slice(b"world");

        let mut ws = WsStream::new(Cursor::new(wire), 42);
        assert_eq!(ws.read_message().await.unwrap(), WsMessage::Text(big));
        assert_eq!(
            ws.read_message().await.unwrap(),
            WsMessage::Text("hello world".to_string())
        );
    }

    #[test]
    fn subscriptions_serialize_expected_hypercore_payloads() {
        let cfg = HyperCoreWsConfig::for_coins(["HYPE", "xyz:AAPL"], None)
            .with_hip3_dexs(["xyz", "io", "para", "mkts"]);
        assert!(cfg.subscriptions.contains(&WsSubscription::AllMids { dex: None }));
        assert!(cfg.subscriptions.contains(&WsSubscription::AllMids { dex: Some("xyz".into()) }));
        assert!(cfg.subscriptions.contains(&WsSubscription::L2Book { coin: "HYPE".into() }));
        assert!(cfg.subscriptions.contains(&WsSubscription::ActiveAssetCtx { coin: "xyz:AAPL".into() }));
        let sub_json = WsSubscription::ActiveAssetCtx { coin: "xyz:AAPL".into() }.to_subscribe_json();
        assert_eq!(sub_json["method"], "subscribe");
        assert_eq!(sub_json["subscription"]["type"], "activeAssetCtx");
        assert_eq!(sub_json["subscription"]["coin"], "xyz:AAPL");
    }
}
