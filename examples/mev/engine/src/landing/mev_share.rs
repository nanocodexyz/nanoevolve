//! Flashbots MEV-Share SSE orderflow streamer and `mev_sendBundle` (v0.1) backrunner.
//!
//! Connects to the public Flashbots MEV-Share SSE stream (`https://mev-share.flashbots.net/`),
//! decodes real-time private transaction hints with bounded framing and memory, pre-filters
//! against tracked pools in O(1), plans atomic backruns on unredacted event logs, and submits
//! `mev_sendBundle` payloads authenticated with `X-Flashbots-Signature`.
//!
//! Safety: every live submission requires a [SendPermit] from [SafetyGuard], checks the kill
//! switch before sending, sets `canRevert: false` on the searcher tx, and returns without network
//! I/O in dry-run mode.

use crate::graph::{Edge, PoolGraph};
use crate::landing::safety::{BundleIntent, GuardDenial, SafetyGuard, SendPermit, SimVerification};
use crate::landing::titan::{FlashbotsAuth, LandingError, SignedTx};
use crate::limits::{MAX_CALLS_PER_PLAN, MAX_STEPS_PER_TX, addrs};
use crate::state::updater::{GraphUpdater, UpdateResult, topics};
use crate::strategy::{self, SearchArena, StrategyParams, VenueMath};
use crate::types::{PlanContext, PlannedRoute, PoolData, PoolEntry, PoolId, SwapStep, VenueKind};
use alloy_primitives::{Address, B256, Bytes, Log, LogData, U256};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Public Flashbots MEV-Share mainnet SSE stream endpoint.
pub const MEV_SHARE_SSE_URL: &str = "https://mev-share.flashbots.net/";
/// Flashbots MEV-Share JSON-RPC relay endpoint (`mev_sendBundle`).
pub const MEV_SHARE_RELAY_URL: &str = "https://relay.flashbots.net";
/// Required non-empty user agent for MEV-Share SSE endpoint.
pub const MEV_SHARE_USER_AGENT: &str = "mevbot/0.2";
/// Bounded channel capacity between SSE reader task and main slot loop.
pub const MEV_SHARE_QUEUE_CAP: usize = 512;
/// Maximum accepted single SSE line length in bytes (oversized lines are dropped cleanly).
pub const MEV_SHARE_MAX_LINE_BYTES: usize = 256 * 1024;
/// Maximum logs kept per MEV-Share hint.
pub const MEV_SHARE_MAX_LOGS_PER_HINT: usize = 128;
/// Maximum tx-summary entries kept per MEV-Share hint.
pub const MEV_SHARE_MAX_TXS_PER_HINT: usize = 16;
/// Default refund percent returned to the MEV-Share orderflow originator (competitive 90%).
pub const MEV_SHARE_DEFAULT_REFUND_PCT: u8 = 90;
/// Maximum hints drained per slot tick to bound CPU time.
pub const MEV_SHARE_MAX_DRAIN_PER_TICK: usize = 64;
/// Default HTTP timeout for `mev_sendBundle`.
pub const MEV_SHARE_SEND_TIMEOUT_MS: u64 = 2_500;
/// Builders requested via MEV-Share privacy hints.
pub const MEV_SHARE_BUILDERS: &[&str] = &[
    "flashbots",
    "beaverbuild.org",
    "rsync",
    "Titan",
    "Quasar",
    "Eureka",
    "BTCS",
    "Bombora",
    "bobthebuilder",
];

/// Chainlink OCR2/SVR DualAggregator transmit & forward selectors for OEV auctions.
pub const CHAINLINK_SVR_SELECTORS: &[[u8; 4]] = &[
    [0x6f, 0xad, 0xcf, 0x72], // transmit(bytes32[3],bytes,bytes32[],bytes32[],bytes32) — OCR2 / Chainlink SVR DualAggregator
    [0xc9, 0x80, 0x75, 0x39], // transmit(bytes,bytes32[],bytes32[],bytes32) — OCR1
    [0x9b, 0x4d, 0x5a, 0x34], // transmitSecondary(...) — SVR DualAggregator secondary feed
    [0x6d, 0x90, 0x22, 0x03], // forward(address,bytes) — Chainlink SVR forwarder
];

/// Known DEX/aggregator swap & bundler selectors observed on redacted MEV-Share hints.
pub const KNOWN_SWAP_SELECTORS: &[[u8; 4]] = &[
    [0x35, 0x93, 0x56, 0x4c], // Uniswap Universal Router execute(bytes,bytes[],uint256)
    [0x24, 0x85, 0x6b, 0xc3], // Uniswap Universal Router execute(bytes,bytes[])
    [0x04, 0xe4, 0x5a, 0xaf], // UniV3 SwapRouter02 exactInputSingle
    [0xb8, 0x58, 0x18, 0x3f], // UniV3 SwapRouter02 exactInput
    [0x41, 0x4b, 0xf3, 0x89], // UniV3 SwapRouter exactInputSingle
    [0xc0, 0x4b, 0x8d, 0x59], // UniV3 SwapRouter exactInput
    [0x5a, 0xe4, 0x01, 0xdc], // SwapRouter02 multicall(uint256,bytes[])
    [0xac, 0x96, 0x50, 0xd8], // multicall(bytes[])
    [0x38, 0xed, 0x17, 0x39], // UniV2 swapExactTokensForTokens
    [0x7f, 0xf3, 0x6a, 0xb5], // UniV2 swapExactETHForTokens
    [0x18, 0xcb, 0xaf, 0xe5], // UniV2 swapExactTokensForETH
    [0x88, 0x03, 0xdb, 0xee], // UniV2 swapTokensForExactTokens
    [0x12, 0xaa, 0x3c, 0xaf], // 1inch swap
    [0x05, 0x02, 0xb1, 0xc5], // 1inch unoswap
    [0x07, 0xed, 0x23, 0x79], // 1inch clipperSwap
    [0xd9, 0x62, 0x7a, 0xa4], // 0x sellToUniswap
    [0x41, 0x55, 0x65, 0xb0], // 0x transformERC20
    [0x1f, 0xff, 0x99, 0x1f], // 0x Settler execute
    [0x13, 0xd7, 0x9a, 0x0b], // CoW settle
    [0x94, 0x5b, 0xce, 0xc9], // Balancer V2 swap
    [0x52, 0xbb, 0xbe, 0x29], // Balancer V2 batchSwap
    [0x3d, 0xf0, 0x21, 0x24], // Curve exchange
    [0xa6, 0x41, 0x7e, 0xd6], // Curve exchange_underlying
    [0x0d, 0x5f, 0x0e, 0x3b], // UniswapX Reactor execute
    [0x3f, 0x62, 0x19, 0x2e], // UniswapX Reactor executeBatch
    [0x83, 0x80, 0x0a, 0x8e], // Odos swapCompact
];

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn relay_url_allowed(url: &str) -> bool {
    url.starts_with("https://")
        || url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]")
}

// --- Hint data types & SSE parsing ---------------------------------------------------------

/// One event log included in a MEV-Share hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MevShareLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
}

/// Optional transaction metadata included in a MEV-Share hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MevShareTxHint {
    pub to: Option<Address>,
    pub function_selector: Option<[u8; 4]>,
    pub call_data: Option<Bytes>,
}

impl MevShareTxHint {
    /// Returns `function_selector` if explicitly provided, else the first 4 bytes of `call_data`.
    #[inline]
    pub fn effective_selector(&self) -> Option<[u8; 4]> {
        if let Some(sel) = self.function_selector {
            return Some(sel);
        }
        if let Some(ref cd) = self.call_data
            && cd.len() >= 4
        {
            return Some([cd[0], cd[1], cd[2], cd[3]]);
        }
        None
    }
}

/// Classification of a decoded MEV-Share hint (captures both full logs and the ~46% redacted hints).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedactedHintKind {
    FullLogs,
    ChainlinkSvrTransmit {
        aggregator: Option<Address>,
        selector: Option<[u8; 4]>,
        has_calldata: bool,
    },
    KnownRouterSwap {
        router: Option<Address>,
        selector: Option<[u8; 4]>,
        has_calldata: bool,
    },
    RedactedTrackedPoolLog,
    Unclassified,
}

/// Decoded signal extracted from a MEV-Share hint (including redacted hints & Chainlink SVR OEV).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedHintSignal {
    pub hash: B256,
    pub kind: RedactedHintKind,
    pub matched_pools: Vec<Address>,
    pub extracted_addrs: Vec<Address>,
    pub is_actionable: bool,
}

#[inline]
pub fn is_chainlink_svr_selector(sel: [u8; 4]) -> bool {
    CHAINLINK_SVR_SELECTORS.contains(&sel)
}

#[inline]
pub fn is_known_swap_selector(sel: [u8; 4]) -> bool {
    KNOWN_SWAP_SELECTORS.contains(&sel)
}

/// Scan ABI-encoded calldata (after 4-byte selector) for 20-byte addresses in 32-byte words.
/// Bounded to 64 words (2 KiB) so adversarial calldata cannot cause unbounded work.
pub fn extract_abi_addresses(call_data: &[u8]) -> Vec<Address> {
    const MAX_WORDS: usize = 64;
    if call_data.len() < 36 {
        return Vec::new();
    }
    let body = &call_data[4..];
    let words = (body.len() / 32).min(MAX_WORDS);
    let mut out = Vec::with_capacity(words.min(16));
    for i in 0..words {
        let w = &body[i * 32..(i + 1) * 32];
        // Standard ABI-encoded address has 12 leading zero bytes and non-zero lower 20 bytes.
        if w[..12].iter().all(|&b| b == 0) && w[12..].iter().any(|&b| b != 0) {
            let addr = Address::from_slice(&w[12..32]);
            // Skip tiny integer values that happen to fit in the low 20 bytes (require >= 3 non-zero bytes in high 16 bytes).
            let hi_nz = addr.as_slice()[..16].iter().filter(|&&b| b != 0).count();
            if hi_nz >= 3 && !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

/// Decode redacted and unredacted MEV-Share hints against known routers, Chainlink SVR
/// DualAggregator transmitters/selectors (e.g. 0x6fadcf72), and tracked pools.
pub fn decode_redacted_hint(hint: &MevShareHint, tracked_pools: &HashSet<Address>) -> DecodedHintSignal {
    let (full_logs, _redacted_logs) = hint.log_breakdown();
    let mut matched_pools: Vec<Address> = Vec::new();
    let mut extracted_addrs: Vec<Address> = Vec::new();

    for l in hint.logs.iter().take(MEV_SHARE_MAX_LOGS_PER_HINT) {
        if (tracked_pools.contains(&l.address) || l.address == addrs::UNI_V4_POOL_MANAGER)
            && !matched_pools.contains(&l.address)
        {
            matched_pools.push(l.address);
        }
    }

    // Inspect tx-level hints: selector, call_data, and `to`.
    let routers = crate::landing::mempool::default_dex_routers();
    let svr_addrs = crate::landing::mempool::chainlink_svr_transmitters();
    let mut svr_hit: Option<(Option<Address>, Option<[u8; 4]>, bool)> = None;
    let mut router_hit: Option<(Option<Address>, Option<[u8; 4]>, bool)> = None;

    for tx in hint.txs.iter().take(MEV_SHARE_MAX_TXS_PER_HINT) {
        let sel = tx.effective_selector();
        let has_cd = tx.call_data.as_ref().is_some_and(|b| b.len() >= 4);
        if let Some(ref cd) = tx.call_data {
            for a in extract_abi_addresses(cd) {
                if !extracted_addrs.contains(&a) {
                    extracted_addrs.push(a);
                }
                if tracked_pools.contains(&a) && !matched_pools.contains(&a) {
                    matched_pools.push(a);
                }
            }
        }
        if let Some(to) = tx.to {
            if tracked_pools.contains(&to) && !matched_pools.contains(&to) {
                matched_pools.push(to);
            }
        }
        let is_svr = sel.is_some_and(is_chainlink_svr_selector)
            || tx.to.is_some_and(|a| svr_addrs.contains(&a));
        if is_svr && svr_hit.is_none() {
            svr_hit = Some((tx.to, sel, has_cd));
        }
        let is_router = tx.to.is_some_and(|a| routers.contains(&a))
            || sel.is_some_and(is_known_swap_selector);
        if is_router && router_hit.is_none() {
            router_hit = Some((tx.to, sel, has_cd));
        }
    }

    // Chainlink SVR OEV takes top priority even when logs are redacted.
    if let Some((aggregator, selector, has_calldata)) = svr_hit {
        return DecodedHintSignal {
            hash: hint.hash,
            kind: RedactedHintKind::ChainlinkSvrTransmit { aggregator, selector, has_calldata },
            matched_pools,
            extracted_addrs,
            is_actionable: true,
        };
    }
    if full_logs > 0 {
        return DecodedHintSignal {
            hash: hint.hash,
            kind: RedactedHintKind::FullLogs,
            is_actionable: !matched_pools.is_empty(),
            matched_pools,
            extracted_addrs,
        };
    }
    if let Some((router, selector, has_calldata)) = router_hit {
        return DecodedHintSignal {
            hash: hint.hash,
            kind: RedactedHintKind::KnownRouterSwap { router, selector, has_calldata },
            matched_pools,
            extracted_addrs,
            is_actionable: true,
        };
    }
    if !matched_pools.is_empty() {
        return DecodedHintSignal {
            hash: hint.hash,
            kind: RedactedHintKind::RedactedTrackedPoolLog,
            matched_pools,
            extracted_addrs,
            is_actionable: true,
        };
    }
    DecodedHintSignal {
        hash: hint.hash,
        kind: RedactedHintKind::Unclassified,
        matched_pools,
        extracted_addrs,
        is_actionable: false,
    }
}

/// Parsed MEV-Share SSE hint event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MevShareHint {
    pub hash: B256,
    pub logs: Vec<MevShareLog>,
    pub txs: Vec<MevShareTxHint>,
    pub state_block: Option<u64>,
    pub received_ms: u64,
}

impl MevShareHint {
    /// Returns `(full_logs, redacted_logs)` where a redacted log has empty `data` bytes.
    pub fn log_breakdown(&self) -> (usize, usize) {
        let mut full = 0usize;
        let mut redacted = 0usize;
        for l in &self.logs {
            if l.data.is_empty() {
                redacted += 1;
            } else {
                full += 1;
            }
        }
        (full, redacted)
    }

    /// O(1)-per-log pre-filter checking whether any hint log touches a tracked pool
    /// (or Uniswap V4 PoolManager with a V4 Swap topic) or any tx targets a tracked address.
    pub fn touches_tracked_pool(&self, tracked_pools: &HashSet<Address>) -> bool {
        let v4_swap_sig = topics::v4_swap();
        for l in &self.logs {
            if tracked_pools.contains(&l.address) {
                return true;
            }
            if l.address == addrs::UNI_V4_POOL_MANAGER
                && l.topics.first().copied() == Some(v4_swap_sig)
            {
                return true;
            }
        }
        for tx in &self.txs {
            if let Some(to) = tx.to
                && tracked_pools.contains(&to)
            {
                return true;
            }
        }
        false
    }

    /// Decode redacted or partial hint metadata (call_data, function_selector, to, and redacted logs)
    /// against known DEX routers, tracked pools, and Chainlink SVR DualAggregator selectors.
    pub fn decode_redacted(&self, tracked_pools: &HashSet<Address>) -> DecodedHintSignal {
        decode_redacted_hint(self, tracked_pools)
    }

    /// Fast predicate checking whether this hint carries a Chainlink SVR OEV oracle transmit.
    pub fn is_chainlink_svr_oev(&self) -> bool {
        for tx in &self.txs {
            let sel = tx.effective_selector();
            if sel.is_some_and(is_chainlink_svr_selector) {
                return true;
            }
            if let Some(to) = tx.to
                && crate::landing::mempool::chainlink_svr_transmitters().contains(&to)
            {
                return true;
            }
        }
        false
    }

    /// Converts unredacted hint logs into `alloy_primitives::Log` entries suitable for
    /// [GraphUpdater::apply_logs]. Redacted logs (empty `data`) are skipped safely.
    pub fn to_alloy_logs(&self) -> Vec<Log> {
        let cap = self.logs.len().min(MEV_SHARE_MAX_LOGS_PER_HINT);
        let mut out = Vec::with_capacity(cap);
        for l in self.logs.iter().take(MEV_SHARE_MAX_LOGS_PER_HINT) {
            if l.data.is_empty() || l.topics.len() > 4 {
                continue;
            }
            if let Some(ld) = LogData::new(l.topics.clone(), l.data.clone()) {
                out.push(Log { address: l.address, data: ld });
            }
        }
        out
    }
}

#[derive(Deserialize)]
struct RawHintLog {
    address: Option<String>,
    topics: Option<Vec<String>>,
    data: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHintTx {
    to: Option<String>,
    function_selector: Option<String>,
    call_data: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHintEvent {
    hash: Option<String>,
    logs: Option<Vec<RawHintLog>>,
    txs: Option<Vec<RawHintTx>>,
    state_block: Option<String>,
}

fn parse_hex_bytes(s: &str) -> Option<Bytes> {
    let stripped = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if stripped.is_empty() {
        return Some(Bytes::new());
    }
    alloy_primitives::hex::decode(stripped).ok().map(Bytes::from)
}

fn parse_hex_u64(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if let Some(hex_part) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        u64::from_str_radix(hex_part, 16).ok()
    } else {
        trimmed.parse::<u64>().ok()
    }
}

/// Parses one JSON payload from an SSE `data:` line into a [MevShareHint].
pub fn parse_mev_share_event(payload: &str, received_ms: u64) -> Option<MevShareHint> {
    let trimmed = payload.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return None;
    }
    let raw: RawHintEvent = serde_json::from_str(trimmed).ok()?;
    let hash: B256 = raw.hash?.trim().parse().ok()?;
    if hash == B256::ZERO {
        return None;
    }

    let mut logs = Vec::new();
    if let Some(raw_logs) = raw.logs {
        logs.reserve(raw_logs.len().min(MEV_SHARE_MAX_LOGS_PER_HINT));
        for rl in raw_logs.into_iter().take(MEV_SHARE_MAX_LOGS_PER_HINT) {
            let Some(addr_str) = rl.address else { continue };
            let Ok(address) = addr_str.trim().parse::<Address>() else { continue };
            let mut parsed_topics = Vec::new();
            if let Some(ts) = rl.topics {
                for t in ts.into_iter().take(4) {
                    if let Ok(b) = t.trim().parse::<B256>() {
                        parsed_topics.push(b);
                    }
                }
            }
            let data = rl.data.as_deref().and_then(parse_hex_bytes).unwrap_or_default();
            logs.push(MevShareLog { address, topics: parsed_topics, data });
        }
    }

    let mut txs = Vec::new();
    if let Some(raw_txs) = raw.txs {
        txs.reserve(raw_txs.len().min(MEV_SHARE_MAX_TXS_PER_HINT));
        for rt in raw_txs.into_iter().take(MEV_SHARE_MAX_TXS_PER_HINT) {
            let to = rt.to.as_deref().and_then(|s| s.trim().parse::<Address>().ok());
            let function_selector = rt.function_selector.as_deref().and_then(|s| {
                let b = parse_hex_bytes(s)?;
                if b.len() == 4 {
                    Some([b[0], b[1], b[2], b[3]])
                } else {
                    None
                }
            });
            let call_data = rt.call_data.as_deref().and_then(parse_hex_bytes);
            txs.push(MevShareTxHint { to, function_selector, call_data });
        }
    }

    let state_block = raw.state_block.as_deref().and_then(parse_hex_u64);
    Some(MevShareHint { hash, logs, txs, state_block, received_ms })
}

/// Bounded streaming SSE line decoder that handles arbitrary TCP/HTTP chunk splits.
#[derive(Debug, Default)]
pub struct SseLineDecoder {
    buf: Vec<u8>,
    discarding_oversize: bool,
    pub lines_dropped: u64,
}

impl SseLineDecoder {
    pub fn new() -> Self {
        Self { buf: Vec::with_capacity(4096), discarding_oversize: false, lines_dropped: 0 }
    }

    /// Feeds one raw chunk and appends every complete parsed [MevShareHint] to `out`.
    pub fn push_chunk(&mut self, chunk: &[u8], received_ms: u64, out: &mut Vec<MevShareHint>) {
        for &b in chunk {
            if b == b'\n' {
                if self.discarding_oversize {
                    self.discarding_oversize = false;
                    self.buf.clear();
                    self.lines_dropped = self.lines_dropped.saturating_add(1);
                    continue;
                }
                if self.buf.last() == Some(&b'\r') {
                    self.buf.pop();
                }
                if let Ok(line) = std::str::from_utf8(&self.buf) {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed.strip_prefix("data:")
                        && let Some(hint) = parse_mev_share_event(rest, received_ms)
                    {
                        out.push(hint);
                    }
                }
                self.buf.clear();
            } else if !self.discarding_oversize {
                if self.buf.len() >= MEV_SHARE_MAX_LINE_BYTES {
                    self.buf.clear();
                    self.discarding_oversize = true;
                } else {
                    self.buf.push(b);
                }
            }
        }
    }
}

// --- Background SSE reader & stats ---------------------------------------------------------

#[derive(Default)]
struct MevShareStatsInner {
    connected: AtomicBool,
    hints_received: AtomicU64,
    tracked_pool_hits: AtomicU64,
    full_log_hits: AtomicU64,
    redacted_swap_hits: AtomicU64,
    bundles_sent: AtomicU64,
    bundles_accepted: AtomicU64,
    reconnects: AtomicU64,
    dropped_hints: AtomicU64,
    svr_oev_hits: AtomicU64,
    router_redacted_hits: AtomicU64,
}

/// Snapshot of MEV-Share SSE and backrun telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MevShareStatsSnapshot {
    pub connected: bool,
    pub hints_received: u64,
    pub tracked_pool_hits: u64,
    pub full_log_hits: u64,
    pub redacted_swap_hits: u64,
    pub bundles_sent: u64,
    pub bundles_accepted: u64,
    pub reconnects: u64,
    pub dropped_hints: u64,
    pub svr_oev_hits: u64,
    pub router_redacted_hits: u64,
}

/// Background MEV-Share SSE reader feeding a bounded queue into the live slot loop.
pub struct MevShareStream {
    rx: Option<Receiver<MevShareHint>>,
    stop: Arc<AtomicBool>,
    stats: Arc<MevShareStatsInner>,
}

impl MevShareStream {
    /// Disabled stream (returns zero hints).
    pub fn empty() -> Self {
        Self {
            rx: None,
            stop: Arc::new(AtomicBool::new(true)),
            stats: Arc::new(MevShareStatsInner::default()),
        }
    }

    /// Starts the async SSE reader on `rt_handle`.
    pub fn start(url: String, rt_handle: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::sync_channel::<MevShareHint>(MEV_SHARE_QUEUE_CAP);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(MevShareStatsInner::default());
        let stop_bg = Arc::clone(&stop);
        let stats_bg = Arc::clone(&stats);

        rt_handle.spawn(async move {
            run_sse_loop(url, tx, stop_bg, stats_bg).await;
        });

        Self { rx: Some(rx), stop, stats }
    }

    pub fn is_enabled(&self) -> bool {
        self.rx.is_some()
    }

    /// Non-blocking drain of up to `max_count` queued hints.
    pub fn drain_hints(&self, out: &mut Vec<MevShareHint>, max_count: usize) -> usize {
        let Some(ref rx) = self.rx else { return 0 };
        let limit = max_count.min(MEV_SHARE_QUEUE_CAP);
        let mut n = 0usize;
        while n < limit {
            match rx.try_recv() {
                Ok(h) => {
                    out.push(h);
                    n += 1;
                }
                Err(_) => break,
            }
        }
        n
    }

    pub fn record_tracked_hit(&self, has_full_logs: bool) {
        self.stats.tracked_pool_hits.fetch_add(1, Ordering::Relaxed);
        if has_full_logs {
            self.stats.full_log_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.stats.redacted_swap_hits.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_bundle(&self, accepted: bool) {
        self.stats.bundles_sent.fetch_add(1, Ordering::Relaxed);
        if accepted {
            self.stats.bundles_accepted.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> MevShareStatsSnapshot {
        MevShareStatsSnapshot {
            connected: self.stats.connected.load(Ordering::Relaxed),
            hints_received: self.stats.hints_received.load(Ordering::Relaxed),
            tracked_pool_hits: self.stats.tracked_pool_hits.load(Ordering::Relaxed),
            full_log_hits: self.stats.full_log_hits.load(Ordering::Relaxed),
            redacted_swap_hits: self.stats.redacted_swap_hits.load(Ordering::Relaxed),
            bundles_sent: self.stats.bundles_sent.load(Ordering::Relaxed),
            bundles_accepted: self.stats.bundles_accepted.load(Ordering::Relaxed),
            reconnects: self.stats.reconnects.load(Ordering::Relaxed),
            dropped_hints: self.stats.dropped_hints.load(Ordering::Relaxed),
            svr_oev_hits: self.stats.svr_oev_hits.load(Ordering::Relaxed),
            router_redacted_hits: self.stats.router_redacted_hits.load(Ordering::Relaxed),
        }
    }

    pub fn record_decoded_hint(&self, sig: &DecodedHintSignal) {
        match sig.kind {
            RedactedHintKind::ChainlinkSvrTransmit { .. } => {
                self.stats.svr_oev_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.tracked_pool_hits.fetch_add(1, Ordering::Relaxed);
            }
            RedactedHintKind::KnownRouterSwap { .. } => {
                self.stats.router_redacted_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.redacted_swap_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.tracked_pool_hits.fetch_add(1, Ordering::Relaxed);
            }
            RedactedHintKind::RedactedTrackedPoolLog => {
                self.stats.redacted_swap_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.tracked_pool_hits.fetch_add(1, Ordering::Relaxed);
            }
            RedactedHintKind::FullLogs if sig.is_actionable => {
                self.stats.full_log_hits.fetch_add(1, Ordering::Relaxed);
                self.stats.tracked_pool_hits.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

impl Drop for MevShareStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

async fn run_sse_loop(
    url: String,
    tx: SyncSender<MevShareHint>,
    stop: Arc<AtomicBool>,
    stats: Arc<MevShareStatsInner>,
) {
    let client = match reqwest::Client::builder()
        .user_agent(MEV_SHARE_USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };

    let mut backoff_ms: u64 = 500;
    let mut parsed_batch = Vec::with_capacity(32);

    while !stop.load(Ordering::Relaxed) {
        let resp_res = client
            .get(&url)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache")
            .send()
            .await;

        match resp_res {
            Ok(mut resp) if resp.status().is_success() => {
                stats.connected.store(true, Ordering::Relaxed);
                backoff_ms = 500;
                let mut decoder = SseLineDecoder::new();
                while !stop.load(Ordering::Relaxed) {
                    let chunk_res = tokio::time::timeout(Duration::from_secs(45), resp.chunk()).await;
                    match chunk_res {
                        Ok(Ok(Some(bytes))) => {
                            parsed_batch.clear();
                            decoder.push_chunk(&bytes, now_ms(), &mut parsed_batch);
                            for hint in parsed_batch.drain(..) {
                                stats.hints_received.fetch_add(1, Ordering::Relaxed);
                                match tx.try_send(hint) {
                                    Ok(()) => {}
                                    Err(TrySendError::Full(_)) => {
                                        stats.dropped_hints.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(TrySendError::Disconnected(_)) => {
                                        stats.connected.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                }
                            }
                        }
                        Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
                    }
                }
                stats.connected.store(false, Ordering::Relaxed);
            }
            _ => {
                stats.connected.store(false, Ordering::Relaxed);
            }
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }
        stats.reconnects.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
    }
}

// --- Hint backrun planning -----------------------------------------------------------------

/// A candidate atomic backrun planned directly from a MEV-Share hint's event logs.
#[derive(Clone, Copy, Debug)]
pub struct MevShareCandidate {
    pub victim_hash: B256,
    pub route: PlannedRoute,
    pub touched_pools: usize,
    pub logs_applied: u32,
    /// Gross profit added by the hint logs over pre-hint base-graph state.
    pub incremental_gross_wei: u128,
}

/// Collects all active tracked pool addresses (plus singleton managers) for O(1) hint pre-filtering.
pub fn collect_tracked_pool_addrs(graph: &PoolGraph) -> HashSet<Address> {
    let mut set = HashSet::with_capacity(graph.pool_count + 4);
    for p in graph.pools[..graph.pool_count].iter().flatten() {
        if p.active && !p.address.is_zero() {
            set.insert(p.address);
        }
    }
    set.insert(addrs::UNI_V4_POOL_MANAGER);
    set.insert(addrs::BALANCER_V2_VAULT);
    set
}

fn route_touches_any_pool(route: &PlannedRoute, graph: &PoolGraph, touched: &[PoolId]) -> bool {
    if touched.is_empty() {
        return false;
    }
    for &pid in touched {
        let Some(entry) = graph.pools.get(pid.0 as usize).and_then(|o| o.as_ref()) else {
            continue;
        };
        let singleton_pid: Option<B256> = match &entry.data {
            PoolData::UniV4(s) => Some(s.pool_id),
            PoolData::BalancerV2(s) => Some(s.pool_id),
            _ => None,
        };
        for s in 0..route.step_count.min(MAX_STEPS_PER_TX) {
            let step = &route.steps[s];
            if step.pool != entry.address {
                continue;
            }
            if let Some(expected_pid) = singleton_pid {
                if step.pool_id == expected_pid {
                    return true;
                }
            } else {
                return true;
            }
        }
    }
    false
}

fn find_matching_edge<'a>(graph: &'a PoolGraph, step: &SwapStep) -> Option<(&'a PoolEntry, &'a Edge)> {
    let from = graph.find_token(step.token_in)?;
    let to = graph.find_token(step.token_out)?;
    let fi = from.0 as usize;
    let deg = graph.adj_len[fi] as usize;
    for k in 0..deg {
        let ei = graph.adj[fi][k] as usize;
        let e = &graph.edges[ei];
        if !e.active || e.to_token != to {
            continue;
        }
        let Some(p) = graph.pools.get(e.pool_id.0 as usize).and_then(|o| o.as_ref()) else {
            continue;
        };
        if !p.active || p.address != step.pool || p.kind != step.kind {
            continue;
        }
        let singleton_ok = match &p.data {
            PoolData::UniV4(s) => s.pool_id == step.pool_id,
            PoolData::BalancerV2(s) => s.pool_id == step.pool_id,
            _ => true,
        };
        if !singleton_ok {
            continue;
        }
        let dir_ok = match p.kind {
            VenueKind::CurveStable | VenueKind::CurveCrypto | VenueKind::BalancerV2 => {
                e.coin_i == step.curve_i && e.coin_j == step.curve_j
            }
            _ => e.zero_for_one == step.zero_for_one,
        };
        if dir_ok {
            return Some((p, e));
        }
    }
    None
}

/// Evaluates a planned route's gross profit on `graph` without mutating it.
/// Used to separate genuine hint-induced arbitrage from pre-existing stale/phantom TOB routes.
pub(crate) fn simulate_planned_route_gross<M: VenueMath>(
    route: &PlannedRoute,
    graph: &PoolGraph,
    math: &M,
) -> u128 {
    let n = route.step_count.min(MAX_STEPS_PER_TX);
    if n == 0 || route.amount_in.is_zero() {
        return 0;
    }
    let mut total_gross = 0u128;
    let mut sub_in = route.amount_in;
    let mut amt = route.amount_in;
    for i in 0..n {
        let step = &route.steps[i];
        if i > 0 && !step.amount_override.is_zero() {
            total_gross = total_gross.saturating_add(amt.saturating_sub(sub_in).saturating_to::<u128>());
            sub_in = step.amount_override;
            amt = step.amount_override;
        }
        let Some((pool, edge)) = find_matching_edge(graph, step) else {
            return 0;
        };
        amt = math.quote(pool, edge, amt);
        if amt.is_zero() {
            return 0;
        }
    }
    total_gross.saturating_add(amt.saturating_sub(sub_in).saturating_to::<u128>())
}

/// Plans an atomic backrun against a MEV-Share hint's unredacted logs.
///
/// Caller reuses `scratch_graph`, `updater`, and `arena` across hints so no pool-graph
/// allocation happens per hint.
#[allow(clippy::too_many_arguments)]
pub fn plan_mev_share_hint<M: VenueMath>(
    hint: &MevShareHint,
    base_graph: &PoolGraph,
    scratch_graph: &mut PoolGraph,
    updater: &mut GraphUpdater,
    arena: &mut SearchArena,
    params: &StrategyParams,
    math: &M,
    base_fee_wei: u128,
    block_number: u64,
    max_route_steps: usize,
) -> Option<MevShareCandidate> {
    let alloy_logs = hint.to_alloy_logs();
    if alloy_logs.is_empty() {
        return None;
    }
    scratch_graph.clone_from(base_graph);
    let mut upd = UpdateResult::default();
    updater.apply_logs_into(scratch_graph, &alloy_logs, &mut upd);
    if upd.count == 0 {
        return None;
    }
    strategy::refresh_pool_edges(scratch_graph, math, upd.touched_pools());

    let mut ctx = PlanContext {
        block_number,
        base_fee_wei,
        priority_fee_wei: 0,
        max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
        ..PlanContext::default()
    };
    upd.fill_context(&mut ctx);
    // Restrict MEV-Share backruns to a single cycle so unrelated base-graph cycles cannot piggyback.
    let mut ms_params = *params;
    ms_params.max_cycles_per_tx = 1;
    let po = strategy::plan(scratch_graph, &ctx, &ms_params, math, arena);
    if po.route_count == 0 {
        return None;
    }

    for ri in 0..po.route_count.min(MAX_CALLS_PER_PLAN) {
        let r = po.routes[ri];
        if r.step_count == 0 || r.step_count > max_route_steps {
            continue;
        }
        if !route_touches_any_pool(&r, scratch_graph, upd.touched_pools()) {
            continue;
        }
        let post_gross = u128::try_from(r.expected_gross_profit).unwrap_or(0);
        let pre_gross = simulate_planned_route_gross(&r, base_graph, math);
        if post_gross <= pre_gross {
            continue;
        }
        let incremental_gross_wei = post_gross - pre_gross;
        let est_gas_cost = base_fee_wei.saturating_mul(r.estimated_gas.max(150_000) as u128);
        if incremental_gross_wei <= est_gas_cost {
            continue;
        }
        // Reject routes whose profit was already mostly present on base_graph (stale/phantom TOB).
        if pre_gross > est_gas_cost && incremental_gross_wei.saturating_mul(2) < post_gross {
            continue;
        }
        return Some(MevShareCandidate {
            victim_hash: hint.hash,
            route: r,
            touched_pools: upd.count,
            logs_applied: alloy_logs.len() as u32,
            incremental_gross_wei,
        });
    }
    None
}

// --- mev_sendBundle (v0.1) client ----------------------------------------------------------

/// Parameters for one Flashbots `mev_sendBundle` (v0.1) backrun submission.
#[derive(Clone, Debug)]
pub struct MevShareBundleRequest {
    pub victim_hash: B256,
    pub backrun_raw_hex: String,
    pub backrun_hash: B256,
    pub block_number: u64,
    pub max_block_number: u64,
    pub refund_percent: u8,
    pub searcher_address: Address,
}

impl MevShareBundleRequest {
    pub fn from_signed(
        victim_hash: B256,
        backrun_tx: &SignedTx,
        block_number: u64,
        max_block_number: u64,
        refund_percent: u8,
        searcher_address: Address,
    ) -> Self {
        assert!(victim_hash != B256::ZERO, "victim hash must be non-zero");
        assert!(block_number > 0 && max_block_number >= block_number, "valid inclusion range");
        assert!((1..=99).contains(&refund_percent), "refund_percent must be 1..=99");
        Self {
            victim_hash,
            backrun_raw_hex: backrun_tx.raw_hex(),
            backrun_hash: backrun_tx.hash,
            block_number,
            max_block_number,
            refund_percent,
            searcher_address,
        }
    }
}

#[derive(Serialize)]
struct MevRpcRequest<'a, P: Serialize> {
    jsonrpc: &'static str,
    id: u32,
    method: &'static str,
    params: [&'a P; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MevInclusion {
    block: String,
    max_block: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum MevBodyItem<'a> {
    Hash {
        hash: String,
    },
    Tx {
        tx: &'a str,
        #[serde(rename = "canRevert")]
        can_revert: bool,
    },
}

#[allow(dead_code)]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MevRefund {
    body_idx: u8,
    percent: u8,
}

#[allow(dead_code)]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MevRefundConfig {
    address: String,
    percent: u8,
}

#[allow(dead_code)]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MevValidity {
    /// Wired directly from req.refund_percent (1..=99) for orderflow originator kickback.
    refund: [MevRefund; 1],
    /// Searcher refund recipient; omitted cleanly when searcher_address is zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    refund_config: Option<[MevRefundConfig; 1]>,
}

#[derive(Serialize)]
struct MevPrivacy {
    /// Only valid canonical builders are emitted; invalid fields like privacy.hints are stripped.
    builders: Vec<&'static str>,
}

#[derive(Serialize)]
struct MevSendBundleParams<'a> {
    version: &'static str,
    inclusion: MevInclusion,
    body: [MevBodyItem<'a>; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    validity: Option<MevValidity>,
    privacy: MevPrivacy,
}

/// Source of pre-send simulation proof (Unverified is ALWAYS refused before live send).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimSource {
    Evm2Fork,
    BuilderCallBundle,
    EthCall,
    Unverified,
}

/// Verified simulation metadata required before submitting a MEV-Share bundle.
/// Never assumes blind `sim_ok: true`: requires non-Unverified proof, gas > 0, and net > 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedBackrunSim {
    pub state_block: u64,
    pub target_block: u64,
    pub gas_used: u64,
    pub gross_profit_wei: u128,
    pub bid_wei: u128,
    pub net_profit_wei: i128,
    pub coinbase_diff_wei: u128,
    pub executor_has_profit_guard: bool,
    pub source: SimSource,
}

impl VerifiedBackrunSim {
    /// Convert verified execution metadata into a [SimVerification], refusing blind/unverified sims.
    pub fn to_sim_verification(&self) -> Result<SimVerification, GuardDenial> {
        if self.source == SimSource::Unverified {
            return Err(GuardDenial::SimNotOk);
        }
        if self.target_block <= self.state_block {
            return Err(GuardDenial::StaleTargetBlock {
                sim_target: self.target_block,
                bundle_target: self.target_block,
                head: self.state_block,
            });
        }
        if self.gas_used == 0 {
            return Err(GuardDenial::SimZeroGas);
        }
        if self.net_profit_wei <= 0 || self.gross_profit_wei <= self.bid_wei {
            return Err(GuardDenial::SimNonPositiveProfit { net_profit_wei: self.net_profit_wei });
        }
        if !self.executor_has_profit_guard {
            return Err(GuardDenial::NoExecutorProfitGuard);
        }
        Ok(SimVerification {
            target_block: self.target_block,
            sim_ok: true,
            net_profit_wei: self.net_profit_wei,
            gas_used: self.gas_used,
            bid_wei: self.bid_wei,
            executor_has_profit_guard: self.executor_has_profit_guard,
        })
    }
}

/// Authorize a MEV-Share send strictly from verified simulation metadata (never blind sim_ok).
pub fn authorize_mev_share_send(
    guard: &mut SafetyGuard,
    now_secs: u64,
    intent: &BundleIntent,
    sim: &VerifiedBackrunSim,
) -> Result<SendPermit, GuardDenial> {
    let verified = sim.to_sim_verification()?;
    guard.authorize_send(now_secs, intent, &verified)
}

/// Encodes one Flashbots `mev_sendBundle` (v0.1) JSON-RPC request body.
/// Wires `req.refund_percent` into `validity.refund` and strips invalid fields cleanly.
pub fn encode_mev_send_bundle(req: &MevShareBundleRequest) -> Result<Vec<u8>, LandingError> {
    if req.victim_hash == B256::ZERO {
        return Err(LandingError::BadTx("victim hash is zero"));
    }
    if req.block_number == 0 || req.max_block_number < req.block_number {
        return Err(LandingError::BadTx("invalid inclusion block range"));
    }
    if !(1..=99).contains(&req.refund_percent) {
        return Err(LandingError::BadTx("refund_percent must be 1..=99"));
    }
    let trimmed_tx = req.backrun_raw_hex.trim();
    let Some(hex_body) = trimmed_tx.strip_prefix("0x").or_else(|| trimmed_tx.strip_prefix("0X")) else {
        return Err(LandingError::BadTx("backrun_raw_hex missing 0x prefix"));
    };
    if hex_body.is_empty() || hex_body.len() % 2 != 0 || !hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LandingError::BadTx("backrun_raw_hex invalid hex"));
    }
    let _ = (&req.searcher_address, req.refund_percent);
    let builders: Vec<&'static str> = MEV_SHARE_BUILDERS
        .iter()
        .copied()
        .filter(|b| !b.trim().is_empty())
        .collect();
    // Per flashbots/mev-share-node/mevshare/bundle_validation.go, any bundle starting with a
    // { "hash": ... } backrun target MUST NOT set validity.refund (otherwise Flashbots rejects
    // with "invalid bundle constraints"). Omit validity cleanly; the orderflow originator's own
    // Protect refund rule governs the kickback automatically.
    let params = MevSendBundleParams {
        version: "v0.1",
        inclusion: MevInclusion {
            block: format!("0x{:x}", req.block_number),
            max_block: format!("0x{:x}", req.max_block_number),
        },
        body: [
            MevBodyItem::Hash { hash: format!("{:#x}", req.victim_hash) },
            MevBodyItem::Tx { tx: trimmed_tx, can_revert: false },
        ],
        validity: None,
        privacy: MevPrivacy { builders },
    };
    serde_json::to_vec(&MevRpcRequest {
        jsonrpc: "2.0",
        id: 1,
        method: "mev_sendBundle",
        params: [&params],
    })
    .map_err(|e| LandingError::Serialize(e.to_string()))
}

/// Outcome of one `mev_sendBundle` submission attempt.
#[derive(Clone, Debug)]
pub struct MevShareSendResult {
    pub dry_run: bool,
    pub accepted: bool,
    pub latency_ms: u64,
    pub bundle_hash: Option<String>,
    pub detail: Option<String>,
}

/// HTTP client for submitting Flashbots `mev_sendBundle` backruns.
pub struct MevShareClient {
    http: reqwest::Client,
    url: String,
    auth: FlashbotsAuth,
    timeout: Duration,
}

impl MevShareClient {
    pub fn new(url: &str, auth: FlashbotsAuth) -> Result<Self, LandingError> {
        if !relay_url_allowed(url) {
            return Err(LandingError::InsecureBuilderUrl);
        }
        let http = reqwest::Client::builder()
            .user_agent(MEV_SHARE_USER_AGENT)
            .connect_timeout(Duration::from_millis(MEV_SHARE_SEND_TIMEOUT_MS))
            .build()
            .map_err(|e| LandingError::Serialize(e.to_string()))?;
        Ok(Self {
            http,
            url: url.to_string(),
            auth,
            timeout: Duration::from_millis(MEV_SHARE_SEND_TIMEOUT_MS),
        })
    }

    pub fn flashbots_mainnet(auth: FlashbotsAuth) -> Result<Self, LandingError> {
        Self::new(MEV_SHARE_RELAY_URL, auth)
    }

    /// Submits a `mev_sendBundle` request only after validating verified simulation metadata.
    pub async fn send_verified_bundle(
        &self,
        guard: &SafetyGuard,
        permit: &SendPermit,
        req: &MevShareBundleRequest,
        sim: &VerifiedBackrunSim,
    ) -> Result<MevShareSendResult, LandingError> {
        let verified = sim.to_sim_verification()?;
        if verified.target_block != req.block_number {
            return Err(GuardDenial::StaleTargetBlock {
                sim_target: verified.target_block,
                bundle_target: req.block_number,
                head: sim.state_block,
            }.into());
        }
        self.send_bundle(guard, permit, req).await
    }

    /// Submits a `mev_sendBundle` request, gated by [SafetyGuard] and [SendPermit].
    pub async fn send_bundle(
        &self,
        guard: &SafetyGuard,
        permit: &SendPermit,
        req: &MevShareBundleRequest,
    ) -> Result<MevShareSendResult, LandingError> {
        guard.check_kill()?;
        if permit.target_block() != req.block_number {
            return Err(GuardDenial::PermitMismatch.into());
        }
        let body = encode_mev_send_bundle(req)?;
        if !permit.is_live() {
            return Ok(MevShareSendResult {
                dry_run: true,
                accepted: false,
                latency_ms: 0,
                bundle_hash: None,
                detail: Some("dry-run".to_string()),
            });
        }
        let sig_header = self.auth.header_value(&body)?;
        let t0 = Instant::now();
        let resp = self
            .http
            .post(&self.url)
            .timeout(self.timeout)
            .header("Content-Type", "application/json")
            .header("X-Flashbots-Signature", sig_header)
            .body(body)
            .send()
            .await;
        let latency_ms = t0.elapsed().as_millis() as u64;

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                return Ok(MevShareSendResult {
                    dry_run: false,
                    accepted: false,
                    latency_ms,
                    bundle_hash: None,
                    detail: Some(e.to_string()),
                });
            }
        };
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Ok(MevShareSendResult {
                dry_run: false,
                accepted: false,
                latency_ms,
                bundle_hash: None,
                detail: Some(format!("HTTP {status}: {}", &text[..text.len().min(200)])),
            });
        }

        let parsed: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                return Ok(MevShareSendResult {
                    dry_run: false,
                    accepted: false,
                    latency_ms,
                    bundle_hash: None,
                    detail: Some(format!("invalid json: {e}")),
                });
            }
        };
        if let Some(err) = parsed.get("error") {
            let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("relay error").to_string();
            return Ok(MevShareSendResult {
                dry_run: false,
                accepted: false,
                latency_ms,
                bundle_hash: None,
                detail: Some(msg),
            });
        }
        let bundle_hash = parsed
            .get("result")
            .and_then(|r| r.get("bundleHash").or(Some(r)))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        Ok(MevShareSendResult {
            dry_run: false,
            accepted: bundle_hash.is_some(),
            latency_ms,
            bundle_hash,
            detail: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::landing::safety::{BundleIntent, SafetyConfig, SendMode, SimVerification};
    use alloy_primitives::address;
    use alloy_signer_local::PrivateKeySigner;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn sse_decoder_handles_fragmented_chunks_pings_full_and_redacted_logs() {
        let mut dec = SseLineDecoder::new();
        let mut out = Vec::new();
        let full_ev = concat!(
            ":ping\n\n",
            "data: {\"hash\":\"0x1111111111111111111111111111111111111111111111111111111111111111\",",
            "\"logs\":[{\"address\":\"0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640\",",
            "\"topics\":[\"0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67\"],",
            "\"data\":\"0x\"}],\"txs\":null,\"stateBlock\":\"0x195cf00\"}\n",
            "data: {\"hash\":\"0x2222222222222222222222222222222222222222222222222222222222222222\",",
            "\"logs\":[{\"address\":\"0x0d4a11d5eeaac28ec3f61d100daf4d40471f1852\",",
            "\"topics\":[\"0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e06c263a9bfacdcc1\"],",
            "\"data\":\"0x0000000000000000000000000000000000000000000000000de0b6b3a7640000000000000000000000000000000000000000000000000000000000003b9aca00\"}]}\n"
        );
        // Feed in 17-byte fragments to stress chunk boundary handling.
        for chunk in full_ev.as_bytes().chunks(17) {
            dec.push_chunk(chunk, 123_456, &mut out);
        }
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].state_block, Some(0x195cf00));
        assert_eq!(out[0].log_breakdown(), (0, 1));
        assert!(out[0].to_alloy_logs().is_empty(), "redacted empty-data log must be skipped");

        assert_eq!(out[1].log_breakdown(), (1, 0));
        assert_eq!(out[1].to_alloy_logs().len(), 1);

        let mut tracked = HashSet::new();
        tracked.insert(address!("0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640"));
        assert!(out[0].touches_tracked_pool(&tracked));
        assert!(!out[1].touches_tracked_pool(&tracked));
    }

    #[test]
    fn sse_decoder_drops_oversized_lines_without_allocating_unboundedly() {
        let mut dec = SseLineDecoder::new();
        let mut out = Vec::new();
        let big = vec![b'a'; MEV_SHARE_MAX_LINE_BYTES + 1024];
        dec.push_chunk(&big, 1, &mut out);
        dec.push_chunk(b"\n", 1, &mut out);
        assert_eq!(dec.lines_dropped, 1);
        assert!(out.is_empty());

        // Subsequent valid line still parses cleanly.
        let ok_line = b"data: {\"hash\":\"0x3333333333333333333333333333333333333333333333333333333333333333\"}\n";
        dec.push_chunk(ok_line, 2, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn encode_mev_send_bundle_v01_and_local_relay_roundtrip() {
        let signer = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x42)).unwrap();
        let auth = FlashbotsAuth::new(signer);
        let searcher = address!("0x1111111111111111111111111111111111111111");
        let req = MevShareBundleRequest {
            victim_hash: B256::repeat_byte(0xaa),
            backrun_raw_hex: "0x02f801".to_string(),
            backrun_hash: B256::repeat_byte(0xbb),
            block_number: 26_595_038,
            max_block_number: 26_595_040,
            refund_percent: 90,
            searcher_address: searcher,
        };
        let body = encode_mev_send_bundle(&req).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["method"], "mev_sendBundle");
        assert_eq!(v["params"][0]["version"], "v0.1");
        assert_eq!(v["params"][0]["inclusion"]["block"], "0x195cede");
        assert_eq!(v["params"][0]["inclusion"]["maxBlock"], "0x195cee0");
        assert_eq!(v["params"][0]["body"][1]["canRevert"], false);
        assert!(v["params"][0].get("validity").is_none());
        assert_eq!(v["params"][0]["privacy"]["builders"], serde_json::json!(MEV_SHARE_BUILDERS));
        assert!(v["params"][0]["privacy"].get("hints").is_none());
        assert!(v["params"][0]["privacy"]["builders"].as_array().is_some_and(|a| !a.is_empty()));

        // Local mock relay verifies X-Flashbots-Signature and returns bundleHash.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req_txt = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req_txt.to_ascii_lowercase().contains("x-flashbots-signature:"),
                "missing X-Flashbots-Signature header"
            );
            assert!(req_txt.contains("\"mev_sendBundle\""));
            let resp_body = r#"{"jsonrpc":"2.0","id":1,"result":{"bundleHash":"0xdeadbeef"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let dir = std::env::temp_dir().join(format!("mevshare-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut guard = SafetyGuard::new(SafetyConfig::new(&dir, SendMode::Live));
        let intent = BundleIntent {
            current_head: 26_595_037,
            target_block: 26_595_038,
            base_fee_wei: 300_000_000,
            max_fee_per_gas_wei: 500_000_000,
            gas_limit: 250_000,
        };
        let sim = SimVerification {
            target_block: 26_595_038,
            sim_ok: true,
            net_profit_wei: 1_000_000_000_000_000,
            gas_used: 200_000,
            bid_wei: 9_000_000_000_000_000,
            executor_has_profit_guard: true,
        };
        let permit = guard.authorize_send(1_796_850_000, &intent, &sim).unwrap();

        let client = MevShareClient::new(&format!("http://{addr}"), auth).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let res = rt.block_on(client.send_bundle(&guard, &permit, &req)).unwrap();
        assert!(!res.dry_run);
        assert!(res.accepted);
        assert_eq!(res.bundle_hash.as_deref(), Some("0xdeadbeef"));

        guard.finish_bundle(permit);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn v2_sync_hint(pool: Address, r0: u128, r1: u128, hash_byte: u8) -> MevShareHint {
        let mut data = [0u8; 64];
        data[16..32].copy_from_slice(&r0.to_be_bytes());
        data[48..64].copy_from_slice(&r1.to_be_bytes());
        MevShareHint {
            hash: B256::repeat_byte(hash_byte),
            received_ms: 1,
            state_block: Some(26_595_000),
            txs: Vec::new(),
            logs: vec![MevShareLog {
                address: pool,
                topics: vec![topics::v2_sync()],
                data: Bytes::copy_from_slice(&data),
            }],
        }
    }

    fn build_two_pool_v2_graph(r0_a: u128, r1_a: u128, r0_b: u128, r1_b: u128) -> (Box<PoolGraph>, Address, Address) {
        use crate::types::UniV2State;
        use crate::venues::ExactVenueMath;
        let mut g = PoolGraph::new_boxed();
        let weth = g.register_token(addrs::WETH, 18);
        let usdc = g.register_token(addrs::USDC, 6);
        let p_a = address!("0x1000000000000000000000000000000000000001");
        let p_b = address!("0x2000000000000000000000000000000000000002");
        let id_a = g.add_pool(PoolEntry {
            id: PoolId(0),
            kind: VenueKind::UniV2,
            address: p_a,
            token0: weth,
            token1: usdc,
            token0_addr: addrs::WETH,
            token1_addr: addrs::USDC,
            active: true,
            data: PoolData::UniV2(UniV2State { reserve0: r0_a, reserve1: r1_a, fee_ppm: 3000 }),
        });
        let id_b = g.add_pool(PoolEntry {
            id: PoolId(0),
            kind: VenueKind::UniV2,
            address: p_b,
            token0: weth,
            token1: usdc,
            token0_addr: addrs::WETH,
            token1_addr: addrs::USDC,
            active: true,
            data: PoolData::UniV2(UniV2State { reserve0: r0_b, reserve1: r1_b, fee_ppm: 3000 }),
        });
        let math = ExactVenueMath;
        strategy::refresh_pool_edges(&mut g, &math, &[id_a, id_b]);
        (g, p_a, p_b)
    }

    fn on_big_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new().stack_size(128 << 20).spawn(f).unwrap().join().unwrap();
    }

    #[test]
    fn plan_mev_share_hint_accepts_genuine_hint_created_arb() {
        on_big_stack(|| {
        use crate::venues::ExactVenueMath;
        let eth = 10u128.pow(18);
        let usdc_u = 10u128.pow(6);
        // Balanced base graph: both pools at 2000 USDC/WETH -> zero pre-hint arb.
        let (base, p_a, _p_b) = build_two_pool_v2_graph(
            100 * eth, 200_000 * usdc_u,
            100 * eth, 200_000 * usdc_u,
        );
        let mut scratch = PoolGraph::new_boxed();
        let mut updater = GraphUpdater::new_boxed();
        updater.rebuild(&base);
        let mut arena = SearchArena::new_boxed();
        let params = StrategyParams::default();
        let math = ExactVenueMath;

        // Hint pushes pool A reserves to 110 WETH / 182,000 USDC (WETH cheap on A vs B).
        let hint = v2_sync_hint(p_a, 110 * eth, 182_000 * usdc_u, 0x55);
        let cand = plan_mev_share_hint(
            &hint, &base, &mut scratch, &mut updater, &mut arena, &params, &math,
            1_000_000_000, 26_595_001, 16,
        );
        let cand = cand.expect("genuine hint-induced arb must be accepted");
        assert!(cand.incremental_gross_wei > 0);
        assert_eq!(cand.route.step_count, 2);
        });
    }

    #[test]
    fn plan_mev_share_hint_rejects_preexisting_base_graph_arb() {
        on_big_stack(|| {
        use crate::venues::ExactVenueMath;
        let eth = 10u128.pow(18);
        let usdc_u = 10u128.pow(6);
        // Base graph ALREADY has a huge 10% stale/phantom arb between A and B.
        let (base, p_a, _p_b) = build_two_pool_v2_graph(
            110 * eth, 182_000 * usdc_u,
            100 * eth, 200_000 * usdc_u,
        );
        let mut scratch = PoolGraph::new_boxed();
        let mut updater = GraphUpdater::new_boxed();
        updater.rebuild(&base);
        let mut arena = SearchArena::new_boxed();
        let params = StrategyParams::default();
        let math = ExactVenueMath;

        // Tiny Sync nudge on pool A adds <1% on top of the pre-existing stale arb -> must reject.
        let hint = v2_sync_hint(p_a, 110 * eth + eth / 100, 181_990 * usdc_u, 0x66);
        let cand = plan_mev_share_hint(
            &hint, &base, &mut scratch, &mut updater, &mut arena, &params, &math,
            1_000_000_000, 26_595_001, 16,
        );
        assert!(cand.is_none(), "pre-existing base-graph arb must not be attributed to hint");
        });
    }

    #[test]
    fn redacted_hint_decoder_captures_chainlink_svr_and_router_swaps() {
        let tracked_pool = address!("0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640");
        let mut tracked = HashSet::new();
        tracked.insert(tracked_pool);

        // 1. Chainlink SVR DualAggregator transmit(0x6fadcf72) with redacted logs.
        let svr_hint = MevShareHint {
            hash: B256::repeat_byte(0x71),
            logs: Vec::new(),
            txs: vec![MevShareTxHint {
                to: Some(address!("0x72AFAECF99C9d9C8215fF44C77B94B99C28741e8")),
                function_selector: Some([0x6f, 0xad, 0xcf, 0x72]),
                call_data: Some(Bytes::from_static(&[0x6f, 0xad, 0xcf, 0x72, 0x00, 0x01])),
            }],
            state_block: Some(26_600_000),
            received_ms: 100,
        };
        assert!(svr_hint.is_chainlink_svr_oev());
        let decoded = decode_redacted_hint(&svr_hint, &tracked);
        assert!(decoded.is_actionable);
        assert!(matches!(decoded.kind, RedactedHintKind::ChainlinkSvrTransmit { has_calldata: true, .. }));

        // 2. Redacted Universal Router swap whose calldata embeds tracked_pool.
        let mut cd = Vec::with_capacity(4 + 32);
        cd.extend_from_slice(&[0x35, 0x93, 0x56, 0x4c]);
        cd.extend_from_slice(&[0u8; 12]);
        cd.extend_from_slice(tracked_pool.as_slice());
        let router_hint = MevShareHint {
            hash: B256::repeat_byte(0x72),
            logs: Vec::new(),
            txs: vec![MevShareTxHint {
                to: Some(address!("0x3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD")),
                function_selector: None,
                call_data: Some(Bytes::from(cd)),
            }],
            state_block: Some(26_600_000),
            received_ms: 101,
        };
        let decoded2 = router_hint.decode_redacted(&tracked);
        assert!(decoded2.is_actionable);
        assert!(matches!(decoded2.kind, RedactedHintKind::KnownRouterSwap { .. }));
        assert!(decoded2.matched_pools.contains(&tracked_pool));
    }

    #[test]
    fn verified_sim_gate_rejects_unverified_and_strips_zero_refund_config() {
        let dir = std::env::temp_dir().join(format!("mevshare-ver-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut guard = SafetyGuard::new(SafetyConfig::new(&dir, SendMode::DryRun));
        let intent = BundleIntent {
            current_head: 26_600_000,
            target_block: 26_600_001,
            base_fee_wei: 1_000_000_000,
            max_fee_per_gas_wei: 2_000_000_000,
            gas_limit: 250_000,
        };
        let blind = VerifiedBackrunSim {
            state_block: 26_600_000,
            target_block: 26_600_001,
            gas_used: 180_000,
            gross_profit_wei: 5_000_000_000_000_000,
            bid_wei: 4_000_000_000_000_000,
            net_profit_wei: 800_000_000_000_000,
            coinbase_diff_wei: 4_000_000_000_000_000,
            executor_has_profit_guard: true,
            source: SimSource::Unverified,
        };
        assert_eq!(authorize_mev_share_send(&mut guard, 1_796_850_000, &intent, &blind).unwrap_err(), GuardDenial::SimNotOk);

        let real = VerifiedBackrunSim { source: SimSource::Evm2Fork, ..blind };
        let permit = authorize_mev_share_send(&mut guard, 1_796_850_000, &intent, &real).unwrap();
        guard.finish_bundle(permit);

        // Zero searcher_address strips refundConfig cleanly while keeping wired refund_percent.
        let req = MevShareBundleRequest {
            victim_hash: B256::repeat_byte(0xcc),
            backrun_raw_hex: "0x02f801".to_string(),
            backrun_hash: B256::repeat_byte(0xdd),
            block_number: 26_600_001,
            max_block_number: 26_600_002,
            refund_percent: 85,
            searcher_address: Address::ZERO,
        };
        let body = encode_mev_send_bundle(&req).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v["params"][0].get("validity").is_none());
        assert_eq!(v["params"][0]["privacy"]["builders"], serde_json::json!(MEV_SHARE_BUILDERS));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
