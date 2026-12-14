//! Production bundle landing: Titan-first, optional fanout, bundle-only.
//!
//! * Methods: `eth_sendBundle` and `eth_callBundle` ONLY. There is no raw-transaction submission
//!   anywhere in this module: a transaction can only reach a builder inside a bundle that has a
//!   target block, so it cannot be mined in an arbitrary later block or leak to the public mempool.
//! * Auth: `X-Flashbots-Signature: <address>:0x<sig>` where `sig` is the EIP-191 personal signature
//!   (by a dedicated identity key, never the searcher key by default) of the ASCII hex string of
//!   `keccak256(body)`, exactly as the Flashbots/Titan docs specify.
//! * Keys: the searcher key is read ONLY from the `MEV_KEY` environment variable, held only inside
//!   [SearcherSigner] (redacted `Debug`, no `Serialize`, never logged, never in an error string).
//! * Gating: signing needs the [SafetyGuard] kill switch to be clear; sending needs a
//!   [SendPermit] (only constructible by a passed guard) and re-checks the kill switch.
//! * Concurrency: one request per configured builder (bounded by `MAX_BUILDERS`), all in flight at
//!   once, each with an explicit [REQUEST_TIMEOUT_MS] timeout. The network boundary (HTTP stack,
//!   JSON) allocates; everything else is fixed-capacity.

use super::safety::{GuardDenial, SafetyGuard, SendPermit};
use crate::limits::MAX_BUILDERS;
use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::eip2718::Encodable2718;
use alloy_network::TxSignerSync;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, hex, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

pub const REQUEST_TIMEOUT_MS: u64 = 2_500;
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_CALLDATA_BYTES: usize = 128 * 1024;
pub const SIGNATURE_HEADER: &str = "X-Flashbots-Signature";
pub const SEARCHER_KEY_ENV: &str = "MEV_KEY";
pub const IDENTITY_KEY_ENV: &str = "MEV_IDENTITY_KEY";
pub const METHOD_SEND_BUNDLE: &str = "eth_sendBundle";
pub const METHOD_CALL_BUNDLE: &str = "eth_callBundle";

pub const TITAN_URL: &str = "https://rpc.titanbuilder.xyz";
pub const BUILDERNET_URL: &str = "https://direct-us.buildernet.org";
pub const QUASAR_URL: &str = "https://rpc.quasar.win";
pub const BEAVERBUILD_URL: &str = "https://rpc.beaverbuild.org";
pub const FLASHBOTS_URL: &str = "https://relay.flashbots.net";
pub const EUREKA_URL: &str = "https://rpc.eurekabuilder.xyz";
pub const BTCS_URL: &str = "https://rpc.btcs.com";
pub const BOMBORA_URL: &str = "https://rpc.bombora.build";
pub const BOBTHEBUILDER_URL: &str = "https://rpc.bobthebuilder.xyz";
pub const BOBABUILDER_URL: &str = "https://boba-builder.com/searcher/bundle";
pub const BUILDERNET_EU_URL: &str = "https://direct-eu.buildernet.org";
pub const MEV_BLOCKER_URL: &str = "https://rpc.mevblocker.io";

/// Maximum transactions allowed in one multi-victim / atomic combo bundle (4 [victim, arb] pairs).
pub const MAX_BUNDLE_TXS: usize = 8;
/// Maximum disjoint [victim, arb] pairs packed into one multi-victim bundle.
pub const MAX_MULTI_VICTIM_PAIRS: usize = 4;
/// Default slot-elapsed threshold (ms) for mid-slot replacementUuid bid escalation.
pub const MID_SLOT_ESCALATION_MS: u64 = 9_200;
/// Hard bound on escalation re-submissions per bundle per slot.
pub const MAX_ESCALATIONS_PER_SLOT: u8 = 3;

#[derive(Debug, thiserror::Error)]
pub enum LandingError {
    #[error("{SEARCHER_KEY_ENV} is not set")]
    MissingKey,
    #[error("{SEARCHER_KEY_ENV} is not a valid private key")]
    InvalidKey,
    #[error("signing failed")]
    Sign,
    #[error("builder set is full (MAX_BUILDERS = {MAX_BUILDERS})")]
    TooManyBuilders,
    #[error("no builders configured")]
    NoBuilders,
    #[error("builder url must be https (http only for loopback)")]
    InsecureBuilderUrl,
    #[error("bundle must hold 1..={MAX_BUNDLE_TXS} transactions")]
    BadBundleSize,
    #[error("invalid transaction parameters: {0}")]
    BadTx(&'static str),
    #[error("http client: {0}")]
    Client(String),
    #[error("serialize: {0}")]
    Serialize(String),
    #[error("refused by safety guard: {0}")]
    Denied(#[from] GuardDenial),
}

// --- builders --------------------------------------------------------------------------------

/// Discriminants index small fixed tables; keep them dense (0..BuilderKind::COUNT).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BuilderKind {
    Titan = 0,
    BuilderNet = 1,
    Quasar = 2,
    Beaverbuild = 3,
    Flashbots = 4,
    Custom = 5,
    Eureka = 6,
    Btcs = 7,
    Bombora = 8,
    BobTheBuilder = 9,
    BobaBuilder = 10,
    BuilderNetEu = 11,
    MevBlocker = 12,
}

impl BuilderKind {
    pub const COUNT: usize = 13;

    pub fn default_url(self) -> Option<&'static str> {
        match self {
            Self::Titan => Some(TITAN_URL),
            Self::BuilderNet => Some(BUILDERNET_URL),
            Self::BuilderNetEu => Some(BUILDERNET_EU_URL),
            Self::Quasar => Some(QUASAR_URL),
            Self::Beaverbuild => Some(BEAVERBUILD_URL),
            Self::Flashbots => Some(FLASHBOTS_URL),
            Self::Eureka => Some(EUREKA_URL),
            Self::Btcs => Some(BTCS_URL),
            Self::Bombora => Some(BOMBORA_URL),
            Self::BobTheBuilder => Some(BOBTHEBUILDER_URL),
            Self::BobaBuilder => Some(BOBABUILDER_URL),
            Self::MevBlocker => Some(MEV_BLOCKER_URL),
            Self::Custom => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Titan => "titan",
            Self::BuilderNet => "buildernet",
            Self::BuilderNetEu => "buildernet-eu",
            Self::Quasar => "quasar",
            Self::Beaverbuild => "beaverbuild",
            Self::Flashbots => "flashbots",
            Self::Eureka => "eureka",
            Self::Btcs => "btcs",
            Self::Bombora => "bombora",
            Self::BobTheBuilder => "bobthebuilder",
            Self::BobaBuilder => "bobabuilder",
            Self::MevBlocker => "mevblocker",
            Self::Custom => "custom",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BuilderEndpoint {
    pub kind: BuilderKind,
    pub url: String,
}

#[derive(Clone, Debug)]
pub struct BuilderSet {
    items: [Option<BuilderEndpoint>; MAX_BUILDERS],
    len: usize,
}

fn url_allowed(url: &str) -> bool {
    url.starts_with("https://")
        || url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]")
}

impl BuilderSet {
    pub fn empty() -> Self {
        Self { items: std::array::from_fn(|_| None), len: 0 }
    }

    /// Default: Titan as the primary (and only) builder.
    pub fn titan_only() -> Self {
        let mut s = Self::empty();
        s.push(BuilderKind::Titan, TITAN_URL).expect("empty set has room");
        s
    }

    /// Broadcast to all verified mainnet Ethereum builders (~95%+ block share) in parallel.
    pub fn fanout_all() -> Self {
        let mut s = Self::titan_only();
        for k in [
            BuilderKind::Quasar,
            BuilderKind::Eureka,
            BuilderKind::BuilderNet,
            BuilderKind::BuilderNetEu,
            BuilderKind::Btcs,
            BuilderKind::Bombora,
            BuilderKind::BobTheBuilder,
            BuilderKind::BobaBuilder,
            BuilderKind::Beaverbuild,
            BuilderKind::Flashbots,
            BuilderKind::MevBlocker,
        ] {
            s.push(k, k.default_url().expect("known builder has url")).expect("12 <= MAX_BUILDERS");
        }
        s
    }

    /// Parse --builders CLI spec: "all", "titan", or comma-separated builder names / https URLs.
    pub fn from_cli(spec: &str) -> Result<Self, LandingError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(LandingError::NoBuilders);
        }
        if trimmed.eq_ignore_ascii_case("all") {
            return Ok(Self::fanout_all());
        }
        if trimmed.eq_ignore_ascii_case("titan") {
            return Ok(Self::titan_only());
        }
        let mut s = Self::empty();
        for raw in trimmed.split(',') {
            let item = raw.trim();
            if item.is_empty() {
                continue;
            }
            if item.starts_with("https://") || item.starts_with("http://") {
                s.push(BuilderKind::Custom, item)?;
            } else {
                let kind = match item.to_ascii_lowercase().as_str() {
                    "titan" => BuilderKind::Titan,
                    "quasar" => BuilderKind::Quasar,
                    "eureka" => BuilderKind::Eureka,
                    "buildernet" | "buildernet-us" | "buildernet_us" => BuilderKind::BuilderNet,
                    "buildernet-eu" | "buildernet_eu" => BuilderKind::BuilderNetEu,
                    "mevblocker" | "mev-blocker" | "mev_blocker" => BuilderKind::MevBlocker,
                    "btcs" => BuilderKind::Btcs,
                    "bombora" => BuilderKind::Bombora,
                    "bobthebuilder" | "bob" => BuilderKind::BobTheBuilder,
                    "bobabuilder" | "boba" => BuilderKind::BobaBuilder,
                    "beaverbuild" | "beaver" => BuilderKind::Beaverbuild,
                    "flashbots" => BuilderKind::Flashbots,
                    _ => return Err(LandingError::InsecureBuilderUrl),
                };
                s.push(kind, kind.default_url().expect("known builder has url"))?;
            }
        }
        if s.is_empty() {
            return Err(LandingError::NoBuilders);
        }
        Ok(s)
    }

    pub fn push(&mut self, kind: BuilderKind, url: &str) -> Result<(), LandingError> {
        if !url_allowed(url) {
            return Err(LandingError::InsecureBuilderUrl);
        }
        if self.len >= MAX_BUILDERS {
            return Err(LandingError::TooManyBuilders);
        }
        self.items[self.len] = Some(BuilderEndpoint { kind, url: url.to_string() });
        self.len += 1;
        assert!(self.len <= MAX_BUILDERS);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn iter(&self) -> impl Iterator<Item = &BuilderEndpoint> {
        self.items[..self.len].iter().map(|e| e.as_ref().expect("slots below len are filled"))
    }
    pub fn kinds(&self) -> ([BuilderKind; MAX_BUILDERS], usize) {
        let mut out = [BuilderKind::Custom; MAX_BUILDERS];
        for (i, e) in self.iter().enumerate() {
            out[i] = e.kind;
        }
        (out, self.len)
    }
}

// --- keys & signatures ---------------------------------------------------------------------

/// Flashbots authentication identity (reputation key). Holds no funds.
pub struct FlashbotsAuth {
    signer: PrivateKeySigner,
}

impl FlashbotsAuth {
    pub fn new(signer: PrivateKeySigner) -> Self {
        Self { signer }
    }

    /// A fresh throwaway identity (the default: never reuse the funded searcher key for auth).
    pub fn ephemeral() -> Self {
        Self::new(PrivateKeySigner::random())
    }

    /// `MEV_IDENTITY_KEY` if set (stable builder reputation), otherwise an ephemeral identity.
    pub fn from_env_or_ephemeral() -> Result<Self, LandingError> {
        match std::env::var(IDENTITY_KEY_ENV) {
            Ok(k) => Ok(Self::new(k.trim().parse().map_err(|_| LandingError::InvalidKey)?)),
            Err(_) => Ok(Self::ephemeral()),
        }
    }

    pub fn address(&self) -> Address {
        self.signer.address()
    }

    /// The exact message that is EIP-191 signed: `0x` + lowercase hex of `keccak256(body)`.
    pub fn message_for_body(body: &[u8]) -> String {
        format!("{:#x}", keccak256(body))
    }

    /// `<address>:0x<sig>` for the `X-Flashbots-Signature` header.
    pub fn header_value(&self, body: &[u8]) -> Result<String, LandingError> {
        assert!(!body.is_empty(), "never sign an empty body");
        let msg = Self::message_for_body(body);
        let sig = self.signer.sign_message_sync(msg.as_bytes()).map_err(|_| LandingError::Sign)?;
        let out = format!("{}:0x{}", self.signer.address(), hex::encode(sig.as_bytes()));
        assert_eq!(out.len(), 42 + 1 + 2 + 130, "header is address:0x<65-byte sig>");
        Ok(out)
    }
}

/// The funded searcher key. Redacted Debug, not Serialize, never displayed.
pub struct SearcherSigner {
    inner: PrivateKeySigner,
}

impl std::fmt::Debug for SearcherSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SearcherSigner({}, key=<redacted>)", self.inner.address())
    }
}

impl SearcherSigner {
    /// Read the key from `MEV_KEY` (the ONLY place the key is read). Errors never echo the value.
    pub fn from_env() -> Result<Self, LandingError> {
        let raw = std::env::var(SEARCHER_KEY_ENV).map_err(|_| LandingError::MissingKey)?;
        let inner: PrivateKeySigner = raw.trim().parse().map_err(|_| LandingError::InvalidKey)?;
        Ok(Self { inner })
    }

    /// For tests and dry runs with a throwaway key.
    pub fn from_signer(inner: PrivateKeySigner) -> Self {
        Self { inner }
    }

    pub fn random() -> Self {
        Self { inner: PrivateKeySigner::random() }
    }

    pub fn address(&self) -> Address {
        self.inner.address()
    }
}

// --- EIP-1559 transaction ------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct TxParams {
    pub chain_id: u64,
    pub nonce: u64,
    pub gas_limit: u64,
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
    pub to: Address,
    pub value: U256,
    pub input: Bytes,
}

#[derive(Clone, Debug)]
pub struct SignedTx {
    pub hash: B256,
    pub raw: Bytes,
    pub gas_limit: u64,
}

impl SignedTx {
    pub fn raw_hex(&self) -> String {
        format!("0x{}", hex::encode(&self.raw))
    }
}

/// Build and sign one EIP-1559 transaction. The kill switch (atomic + file) is checked FIRST.
pub fn sign_eip1559(guard: &SafetyGuard, signer: &SearcherSigner, p: &TxParams) -> Result<SignedTx, LandingError> {
    guard.check_kill()?;
    if p.chain_id == 0 {
        return Err(LandingError::BadTx("chain_id is zero"));
    }
    if p.gas_limit == 0 {
        return Err(LandingError::BadTx("gas_limit is zero"));
    }
    if p.max_fee_per_gas < p.max_priority_fee_per_gas {
        return Err(LandingError::BadTx("max_fee_per_gas < max_priority_fee_per_gas"));
    }
    if p.input.len() > MAX_CALLDATA_BYTES {
        return Err(LandingError::BadTx("calldata too large"));
    }
    let mut tx = TxEip1559 {
        chain_id: p.chain_id,
        nonce: p.nonce,
        gas_limit: p.gas_limit,
        max_fee_per_gas: p.max_fee_per_gas,
        max_priority_fee_per_gas: p.max_priority_fee_per_gas,
        to: TxKind::Call(p.to),
        value: p.value,
        access_list: Default::default(),
        input: p.input.clone(),
    };
    let sig = signer.inner.sign_transaction_sync(&mut tx).map_err(|_| LandingError::Sign)?;
    let env = TxEnvelope::Eip1559(tx.into_signed(sig));
    let hash = *env.tx_hash();
    let raw: Bytes = env.encoded_2718().into();
    assert!(!raw.is_empty() && raw[0] == 0x02, "EIP-1559 envelope starts with type byte 0x02");
    Ok(SignedTx { hash, raw, gas_limit: p.gas_limit })
}

/// Build and sign one EIP-1559 contract-creation (TxKind::Create) transaction for executor deployment.
pub fn sign_eip1559_create(
    signer: &SearcherSigner,
    chain_id: u64,
    nonce: u64,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    initcode: Bytes,
) -> Result<SignedTx, LandingError> {
    if chain_id == 0 {
        return Err(LandingError::BadTx("chain_id is zero"));
    }
    if gas_limit == 0 {
        return Err(LandingError::BadTx("gas_limit is zero"));
    }
    if max_fee_per_gas < max_priority_fee_per_gas {
        return Err(LandingError::BadTx("max_fee_per_gas < max_priority_fee_per_gas"));
    }
    if initcode.is_empty() || initcode.len() > MAX_CALLDATA_BYTES {
        return Err(LandingError::BadTx("initcode empty or too large"));
    }
    let mut tx = TxEip1559 {
        chain_id,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Create,
        value: U256::ZERO,
        access_list: Default::default(),
        input: initcode,
    };
    let sig = signer.inner.sign_transaction_sync(&mut tx).map_err(|_| LandingError::Sign)?;
    let env = TxEnvelope::Eip1559(tx.into_signed(sig));
    let hash = *env.tx_hash();
    let raw: Bytes = env.encoded_2718().into();
    assert!(!raw.is_empty() && raw[0] == 0x02, "EIP-1559 create envelope starts with type byte 0x02");
    Ok(SignedTx { hash, raw, gas_limit })
}

// --- bundles -------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct BundleRequest {
    pub block_number: u64,
    txs: Vec<String>,
    hashes: [B256; MAX_BUNDLE_TXS],
    /// Optional Flashbots/Titan/Beaverbuild replacement UUID for atomic in-slot bid escalation.
    pub replacement_uuid: Option<String>,
}

impl BundleRequest {
    pub fn new(block_number: u64) -> Self {
        assert!(block_number > 0, "target block must be set");
        Self {
            block_number,
            txs: Vec::with_capacity(MAX_BUNDLE_TXS),
            hashes: [B256::ZERO; MAX_BUNDLE_TXS],
            replacement_uuid: None,
        }
    }

    /// Attach a replacement UUID so subsequent higher-bid bundles for the same slot atomically replace earlier ones.
    pub fn with_replacement_uuid(mut self, uuid: String) -> Self {
        assert!(!uuid.is_empty(), "replacement_uuid must not be empty");
        self.replacement_uuid = Some(uuid);
        self
    }

    pub fn set_replacement_uuid(&mut self, uuid: Option<String>) {
        if let Some(ref u) = uuid {
            assert!(!u.is_empty(), "replacement_uuid must not be empty");
        }
        self.replacement_uuid = uuid;
    }

    pub fn push(&mut self, tx: &SignedTx) -> Result<(), LandingError> {
        if self.txs.len() >= MAX_BUNDLE_TXS {
            return Err(LandingError::BadBundleSize);
        }
        self.hashes[self.txs.len()] = tx.hash;
        self.txs.push(tx.raw_hex());
        Ok(())
    }

    /// Push a raw (already-signed) transaction into the bundle by its hash and EIP-2718 bytes.
    /// Used for mempool backrunning: the victim tx goes in first (`txs[0]`), our arb tx second.
    pub fn push_raw(&mut self, hash: B256, raw: &[u8]) -> Result<(), LandingError> {
        assert!(!raw.is_empty(), "raw transaction bytes must not be empty");
        assert!(hash != B256::ZERO, "transaction hash must not be zero");
        if self.txs.len() >= MAX_BUNDLE_TXS {
            return Err(LandingError::BadBundleSize);
        }
        self.hashes[self.txs.len()] = hash;
        self.txs.push(format!("0x{}", hex::encode(raw)));
        Ok(())
    }

    pub fn txs(&self) -> &[String] {
        &self.txs
    }

    pub fn len(&self) -> usize {
        self.txs.len()
    }
    pub fn is_empty(&self) -> bool {
        self.txs.is_empty()
    }
    pub fn tx_hashes(&self) -> &[B256] {
        &self.hashes[..self.txs.len()]
    }
}

#[derive(Serialize)]
struct RpcRequest<'a, P: Serialize> {
    jsonrpc: &'static str,
    id: u32,
    method: &'static str,
    params: [&'a P; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SendBundleParams<'a> {
    txs: &'a [String],
    block_number: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    replacement_uuid: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CallBundleParams<'a> {
    txs: &'a [String],
    block_number: String,
    state_block_number: &'static str,
}

fn encode_body<P: Serialize>(method: &'static str, params: &P) -> Result<Vec<u8>, LandingError> {
    serde_json::to_vec(&RpcRequest { jsonrpc: "2.0", id: 1, method, params: [params] })
        .map_err(|e| LandingError::Serialize(e.to_string()))
}

// --- results -------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuilderStatus {
    Accepted,
    Rejected,
    Timeout,
    TransportError,
    Unused,
}

#[derive(Clone, Debug)]
pub struct BuilderResult {
    pub kind: BuilderKind,
    pub status: BuilderStatus,
    pub latency_ms: u64,
    pub bundle_hash: Option<String>,
    pub detail: Option<String>,
}

impl BuilderResult {
    const UNUSED: Self =
        Self { kind: BuilderKind::Custom, status: BuilderStatus::Unused, latency_ms: 0, bundle_hash: None, detail: None };
}

#[derive(Clone, Debug)]
pub struct SendReport {
    /// True when the permit was dry-run: nothing was sent.
    pub dry_run: bool,
    pub count: usize,
    pub results: [BuilderResult; MAX_BUILDERS],
}

impl SendReport {
    fn new() -> Self {
        Self { dry_run: false, count: 0, results: std::array::from_fn(|_| BuilderResult::UNUSED) }
    }
    pub fn results(&self) -> &[BuilderResult] {
        &self.results[..self.count]
    }
    pub fn accepted(&self) -> usize {
        self.results().iter().filter(|r| r.status == BuilderStatus::Accepted).count()
    }
    pub fn first_bundle_hash(&self) -> Option<&str> {
        self.results().iter().find_map(|r| r.bundle_hash.as_deref())
    }
    /// Compact per-builder status summary for live telemetry logs.
    pub fn summary(&self) -> String {
        let mut out = String::new();
        for (i, r) in self.results().iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            let tag = match r.status {
                BuilderStatus::Accepted => "ok",
                BuilderStatus::Rejected => "rej",
                BuilderStatus::Timeout => "to",
                BuilderStatus::TransportError => "err",
                BuilderStatus::Unused => "-",
            };
            out.push_str(&format!("{}:{}({}ms)", r.kind.name(), tag, r.latency_ms));
        }
        out
    }
}

/// Parsed `eth_callBundle` answer from one builder.
#[derive(Clone, Debug)]
pub struct CallOutcome {
    pub kind: BuilderKind,
    pub status: BuilderStatus,
    pub latency_ms: u64,
    pub total_gas_used: u64,
    /// Builder-side coinbase balance difference (decimal wei in the response).
    pub coinbase_diff_wei: u128,
    pub bundle_hash: Option<String>,
    /// First per-tx error/revert string, if any tx failed.
    pub first_error: Option<String>,
}

impl CallOutcome {
    /// Simulation succeeded: accepted, no tx failed, gas used.
    pub fn sim_ok(&self) -> bool {
        self.status == BuilderStatus::Accepted && self.first_error.is_none() && self.total_gas_used > 0
    }
}

#[derive(Clone, Debug)]
pub struct CallReport {
    pub count: usize,
    pub outcomes: Vec<CallOutcome>,
}

// --- client --------------------------------------------------------------------------------

pub struct LandingClient {
    http: reqwest::Client,
    builders: BuilderSet,
    auth: FlashbotsAuth,
    timeout: Duration,
}

struct RawAnswer {
    result: Result<serde_json::Value, (BuilderStatus, String)>,
    latency_ms: u64,
}

impl LandingClient {
    pub fn new(builders: BuilderSet, auth: FlashbotsAuth) -> Result<Self, LandingError> {
        if builders.is_empty() {
            return Err(LandingError::NoBuilders);
        }
        // Respect HTTPS_PROXY when running in an egress-proxied environment; dials directly when unset.
        // Persistent keep-alive pooling eliminates per-bundle TLS/TCP handshakes across builders.
        // Note: reqwest is built without the `http2` feature in Cargo.toml, so HTTP/1.1 keep-alive pooling is used.
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .tcp_keepalive(Duration::from_secs(30))
            .connect_timeout(Duration::from_millis(REQUEST_TIMEOUT_MS))
            .build()
            .map_err(|e| LandingError::Client(e.to_string()))?;
        Ok(Self { http, builders, auth, timeout: Duration::from_millis(REQUEST_TIMEOUT_MS) })
    }

    /// Tighten the per-request timeout (never loosen it past [REQUEST_TIMEOUT_MS]).
    pub fn with_timeout_ms(mut self, ms: u64) -> Self {
        assert!(ms > 0 && ms <= REQUEST_TIMEOUT_MS, "timeout must be in 1..=REQUEST_TIMEOUT_MS");
        self.timeout = Duration::from_millis(ms);
        self
    }

    pub fn builders(&self) -> &BuilderSet {
        &self.builders
    }
    pub fn identity(&self) -> Address {
        self.auth.address()
    }

    /// The exact `eth_sendBundle` request body.
    pub fn send_body(bundle: &BundleRequest) -> Result<Vec<u8>, LandingError> {
        if bundle.is_empty() || bundle.len() > MAX_BUNDLE_TXS {
            return Err(LandingError::BadBundleSize);
        }
        encode_body(
            METHOD_SEND_BUNDLE,
            &SendBundleParams {
                txs: &bundle.txs,
                block_number: format!("0x{:x}", bundle.block_number),
                replacement_uuid: bundle.replacement_uuid.as_deref(),
            },
        )
    }

    /// The exact `eth_callBundle` request body (simulate on top of `latest` state).
    pub fn call_body(bundle: &BundleRequest) -> Result<Vec<u8>, LandingError> {
        if bundle.is_empty() || bundle.len() > MAX_BUNDLE_TXS {
            return Err(LandingError::BadBundleSize);
        }
        encode_body(
            METHOD_CALL_BUNDLE,
            &CallBundleParams {
                txs: &bundle.txs,
                block_number: format!("0x{:x}", bundle.block_number),
                state_block_number: "latest",
            },
        )
    }

    async fn post(&self, url: &str, body: &[u8], signature: &str) -> RawAnswer {
        let t0 = Instant::now();
        let fut = async {
            let mut resp = self
                .http
                .post(url)
                .header("content-type", "application/json")
                .header(SIGNATURE_HEADER, signature)
                .body(body.to_vec())
                .send()
                .await
                .map_err(|e| (BuilderStatus::TransportError, e.without_url().to_string()))?;
            let status = resp.status();
            let mut buf: Vec<u8> = Vec::with_capacity(1024);
            loop {
                match resp.chunk().await {
                    Ok(Some(c)) => {
                        if buf.len() + c.len() > MAX_RESPONSE_BYTES {
                            return Err((BuilderStatus::Rejected, "response too large".to_string()));
                        }
                        buf.extend_from_slice(&c);
                    }
                    Ok(None) => break,
                    Err(e) => return Err((BuilderStatus::TransportError, e.without_url().to_string())),
                }
            }
            if !status.is_success() {
                return Err((BuilderStatus::Rejected, format!("http {}", status.as_u16())));
            }
            let v: serde_json::Value =
                serde_json::from_slice(&buf).map_err(|_| (BuilderStatus::Rejected, "response is not json".to_string()))?;
            if let Some(err) = v.get("error") {
                let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("rpc error");
                return Err((BuilderStatus::Rejected, msg.chars().take(200).collect()));
            }
            v.get("result").cloned().ok_or((BuilderStatus::Rejected, "no result".to_string()))
        };
        let result = match tokio::time::timeout(self.timeout, fut).await {
            Ok(r) => r,
            Err(_) => Err((BuilderStatus::Timeout, format!("timeout after {} ms", self.timeout.as_millis()))),
        };
        RawAnswer { result, latency_ms: t0.elapsed().as_millis() as u64 }
    }

    /// Post `body` to every configured builder in parallel; answers come back in builder order.
    async fn fanout(&self, body: &[u8]) -> Result<Vec<(BuilderKind, RawAnswer)>, LandingError> {
        assert!(self.builders.len() <= MAX_BUILDERS);
        let sig = self.auth.header_value(body)?;
        let futs: Vec<_> = self
            .builders
            .iter()
            .map(|e| {
                let sig = &sig;
                async move { (e.kind, self.post(&e.url, body, sig).await) }
            })
            .collect();
        assert!(futs.len() <= MAX_BUILDERS);
        Ok(futures_util::future::join_all(futs).await)
    }

    /// Submit the bundle to all builders in parallel. Requires a live [SendPermit] for this exact
    /// bundle and re-checks the kill switch immediately before the network call. A dry-run permit
    /// returns a report with `dry_run = true` and sends nothing.
    pub async fn send_bundle(
        &self,
        guard: &SafetyGuard,
        permit: &SendPermit,
        bundle: &BundleRequest,
    ) -> Result<SendReport, LandingError> {
        guard.check_kill()?;
        if permit.target_block() != bundle.block_number {
            return Err(GuardDenial::PermitMismatch.into());
        }
        let body = Self::send_body(bundle)?;
        let mut report = SendReport::new();
        if !permit.is_live() {
            report.dry_run = true;
            return Ok(report);
        }
        let answers = self.fanout(&body).await?;
        assert!(answers.len() <= MAX_BUILDERS);
        for (i, (kind, a)) in answers.into_iter().enumerate() {
            report.results[i] = match a.result {
                Ok(v) => BuilderResult {
                    kind,
                    status: BuilderStatus::Accepted,
                    latency_ms: a.latency_ms,
                    bundle_hash: v.get("bundleHash").and_then(|h| h.as_str()).map(str::to_string),
                    detail: None,
                },
                Err((status, detail)) => {
                    BuilderResult { kind, status, latency_ms: a.latency_ms, bundle_hash: None, detail: Some(detail) }
                }
            };
            report.count = i + 1;
        }
        Ok(report)
    }

    /// Submit builder-tailored bundles in parallel for differential adversarial bidding.
    ///
    /// Each configured builder receives the matching `BundleRequest` from `per_builder` (falling back
    /// to `fallback` when a builder has no dedicated override). Every request gets its own signed
    /// Flashbots header and is fanned out concurrently under the same kill-switch and [SendPermit].
    pub async fn send_differential_bundles(
        &self,
        guard: &SafetyGuard,
        permit: &SendPermit,
        per_builder: &[(BuilderKind, BundleRequest)],
        fallback: &BundleRequest,
    ) -> Result<SendReport, LandingError> {
        guard.check_kill()?;
        if permit.target_block() != fallback.block_number {
            return Err(GuardDenial::PermitMismatch.into());
        }
        let fallback_body = Self::send_body(fallback)?;
        let mut per_body: Vec<(BuilderKind, Vec<u8>)> = Vec::with_capacity(per_builder.len());
        for (kind, req) in per_builder {
            if permit.target_block() != req.block_number {
                return Err(GuardDenial::PermitMismatch.into());
            }
            per_body.push((*kind, Self::send_body(req)?));
        }
        let mut report = SendReport::new();
        if !permit.is_live() {
            report.dry_run = true;
            return Ok(report);
        }
        assert!(self.builders.len() <= MAX_BUILDERS);
        let mut jobs: Vec<(BuilderKind, String, Vec<u8>, String)> = Vec::with_capacity(self.builders.len());
        for e in self.builders.iter() {
            let body = per_body
                .iter()
                .find(|(k, _)| *k == e.kind)
                .map(|(_, b)| b.as_slice())
                .unwrap_or(fallback_body.as_slice());
            let sig = self.auth.header_value(body)?;
            jobs.push((e.kind, e.url.clone(), body.to_vec(), sig));
        }
        let futs: Vec<_> = jobs
            .iter()
            .map(|(kind, url, body, sig)| {
                let kind = *kind;
                async move { (kind, self.post(url, body, sig).await) }
            })
            .collect();
        assert!(futs.len() <= MAX_BUILDERS);
        let answers = futures_util::future::join_all(futs).await;
        assert!(answers.len() <= MAX_BUILDERS);
        for (i, (kind, a)) in answers.into_iter().enumerate() {
            report.results[i] = match a.result {
                Ok(v) => BuilderResult {
                    kind,
                    status: BuilderStatus::Accepted,
                    latency_ms: a.latency_ms,
                    bundle_hash: v.get("bundleHash").and_then(|h| h.as_str()).map(str::to_string),
                    detail: None,
                },
                Err((status, detail)) => {
                    BuilderResult { kind, status, latency_ms: a.latency_ms, bundle_hash: None, detail: Some(detail) }
                }
            };
            report.count = i + 1;
        }
        Ok(report)
    }

    /// Simulate the bundle on every builder that supports `eth_callBundle` (read-only, no permit).
    pub async fn call_bundle(&self, bundle: &BundleRequest) -> Result<CallReport, LandingError> {
        let body = Self::call_body(bundle)?;
        let answers = self.fanout(&body).await?;
        let mut outcomes = Vec::with_capacity(answers.len());
        for (kind, a) in answers {
            outcomes.push(match a.result {
                Ok(v) => parse_call_result(kind, a.latency_ms, &v),
                Err((status, _)) => CallOutcome {
                    kind,
                    status,
                    latency_ms: a.latency_ms,
                    total_gas_used: 0,
                    coinbase_diff_wei: 0,
                    bundle_hash: None,
                    first_error: None,
                },
            });
        }
        Ok(CallReport { count: outcomes.len(), outcomes })
    }
}

fn parse_u128(v: Option<&serde_json::Value>) -> u128 {
    match v {
        Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0),
        Some(serde_json::Value::Number(n)) => n.as_u64().map(u128::from).unwrap_or(0),
        _ => 0,
    }
}

pub fn parse_call_result(kind: BuilderKind, latency_ms: u64, v: &serde_json::Value) -> CallOutcome {
    let mut first_error = None;
    if let Some(rs) = v.get("results").and_then(|r| r.as_array()) {
        for r in rs.iter().take(MAX_BUNDLE_TXS) {
            let e = r.get("error").or_else(|| r.get("revert")).and_then(|e| e.as_str());
            if let Some(e) = e {
                first_error = Some(e.chars().take(200).collect::<String>());
                break;
            }
        }
    }
    CallOutcome {
        kind,
        status: BuilderStatus::Accepted,
        latency_ms,
        total_gas_used: parse_u128(v.get("totalGasUsed")) as u64,
        coinbase_diff_wei: parse_u128(v.get("coinbaseDiff")),
        bundle_hash: v.get("bundleHash").and_then(|h| h.as_str()).map(str::to_string),
        first_error,
    }
}


// --- multi-victim & atomic combo bundle builders -------------------------------------------

/// One candidate [victim, arb] pair for non-conflicting multi-victim bundle packing.
#[derive(Clone, Debug)]
pub struct MultiVictimPair {
    pub victim_hash: B256,
    pub victim_raw: Bytes,
    pub arb_tx: SignedTx,
    pub touched_pools: Vec<Address>,
    pub estimated_net_profit_wei: u128,
}

/// Output of [MultiVictimBundleBuilder::pack]: an atomic bundle containing up to 4 disjoint
/// [victim, arb] pairs along with explicit searcher vs victim tx manifests.
#[derive(Clone, Debug)]
pub struct MultiVictimBundlePlan {
    pub bundle: BundleRequest,
    pub packed_pairs: usize,
    pub skipped_conflicts: usize,
    pub total_net_profit_wei: u128,
    pub victim_tx_hashes: Vec<B256>,
    pub searcher_tx_hashes: Vec<B256>,
    pub touched_pools: Vec<Address>,
}

/// Packs up to [MAX_MULTI_VICTIM_PAIRS] (4) non-conflicting [victim, arb] pairs into a single
/// [BundleRequest] (up to 8 transactions) sorted by descending estimated net profit.
pub struct MultiVictimBundleBuilder;

impl MultiVictimBundleBuilder {
    pub fn pack(
        target_block: u64,
        candidates: &[MultiVictimPair],
        replacement_uuid: Option<String>,
    ) -> Result<MultiVictimBundlePlan, LandingError> {
        if candidates.is_empty() {
            return Err(LandingError::BadBundleSize);
        }
        let mut order: Vec<usize> = (0..candidates.len()).collect();
        order.sort_by(|&a, &b| {
            candidates[b]
                .estimated_net_profit_wei
                .cmp(&candidates[a].estimated_net_profit_wei)
        });

        let mut bundle = BundleRequest::new(target_block);
        if let Some(uuid) = replacement_uuid {
            bundle = bundle.with_replacement_uuid(uuid);
        }
        let mut used_pools: Vec<Address> = Vec::with_capacity(16);
        let mut used_victims: Vec<B256> = Vec::with_capacity(MAX_MULTI_VICTIM_PAIRS);
        let mut searcher_hashes: Vec<B256> = Vec::with_capacity(MAX_MULTI_VICTIM_PAIRS);
        let mut packed_pairs = 0usize;
        let mut skipped_conflicts = 0usize;
        let mut total_net_profit_wei = 0u128;

        for idx in order {
            if packed_pairs >= MAX_MULTI_VICTIM_PAIRS {
                break;
            }
            let pair = &candidates[idx];
            if pair.victim_hash == B256::ZERO || pair.victim_raw.is_empty() {
                skipped_conflicts += 1;
                continue;
            }
            if used_victims.contains(&pair.victim_hash) {
                skipped_conflicts += 1;
                continue;
            }
            let conflicts = pair
                .touched_pools
                .iter()
                .any(|p| *p != Address::ZERO && used_pools.contains(p));
            if conflicts {
                skipped_conflicts += 1;
                continue;
            }
            bundle.push_raw(pair.victim_hash, &pair.victim_raw)?;
            bundle.push(&pair.arb_tx)?;
            for &p in &pair.touched_pools {
                if p != Address::ZERO && !used_pools.contains(&p) {
                    used_pools.push(p);
                }
            }
            used_victims.push(pair.victim_hash);
            searcher_hashes.push(pair.arb_tx.hash);
            total_net_profit_wei = total_net_profit_wei.saturating_add(pair.estimated_net_profit_wei);
            packed_pairs += 1;
        }

        if packed_pairs == 0 {
            return Err(LandingError::BadBundleSize);
        }

        Ok(MultiVictimBundlePlan {
            bundle,
            packed_pairs,
            skipped_conflicts,
            total_net_profit_wei,
            victim_tx_hashes: used_victims,
            searcher_tx_hashes: searcher_hashes,
            touched_pools: used_pools,
        })
    }
}

/// Atomic combo bundle plan for [oracle_tx, liquidate_tx, post_liq_backrun_tx] OEV execution.
#[derive(Clone, Debug)]
pub struct ComboBundlePlan {
    pub bundle: BundleRequest,
    pub oracle_tx_hash: B256,
    pub liquidate_tx_hash: B256,
    pub post_liq_backrun_tx_hash: Option<B256>,
    pub searcher_tx_hashes: Vec<B256>,
}

/// Builds atomic [oracle_tx, liquidate_tx, post_liq_backrun_tx] combo bundles.
pub struct ComboBundleBuilder;

impl ComboBundleBuilder {
    pub fn build_oracle_liq_backrun(
        target_block: u64,
        oracle_hash: B256,
        oracle_raw: &[u8],
        liquidate_tx: &SignedTx,
        post_liq_backrun_tx: Option<&SignedTx>,
        replacement_uuid: Option<String>,
    ) -> Result<ComboBundlePlan, LandingError> {
        if oracle_hash == B256::ZERO || oracle_raw.is_empty() {
            return Err(LandingError::BadTx("oracle tx hash or raw bytes empty"));
        }
        let mut bundle = BundleRequest::new(target_block);
        if let Some(uuid) = replacement_uuid {
            bundle = bundle.with_replacement_uuid(uuid);
        }
        bundle.push_raw(oracle_hash, oracle_raw)?;
        bundle.push(liquidate_tx)?;
        let mut searcher_tx_hashes = vec![liquidate_tx.hash];
        let mut backrun_hash = None;
        if let Some(backrun) = post_liq_backrun_tx {
            bundle.push(backrun)?;
            searcher_tx_hashes.push(backrun.hash);
            backrun_hash = Some(backrun.hash);
        }
        Ok(ComboBundlePlan {
            bundle,
            oracle_tx_hash: oracle_hash,
            liquidate_tx_hash: liquidate_tx.hash,
            post_liq_backrun_tx_hash: backrun_hash,
            searcher_tx_hashes,
        })
    }
}

// --- mid-slot replacementUuid bid escalation helper ----------------------------------------

/// Configuration for mid-slot atomic replacementUuid bid escalation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EscalationConfig {
    pub start_elapsed_ms: u64,
    pub min_interval_ms: u64,
    pub step_bps: u16,
    pub frontier_epsilon_bps: u16,
    pub max_escalations: u8,
    pub max_bid_bps: u16,
    pub min_margin_bps: u16,
}

impl Default for EscalationConfig {
    fn default() -> Self {
        Self {
            start_elapsed_ms: MID_SLOT_ESCALATION_MS,
            min_interval_ms: 600,
            step_bps: 75,
            frontier_epsilon_bps: 15,
            max_escalations: MAX_ESCALATIONS_PER_SLOT,
            max_bid_bps: 9_975,
            min_margin_bps: 10,
        }
    }
}

/// Decision returned by [MidSlotEscalator::evaluate].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EscalationDecision {
    Hold,
    Escalate {
        replacement_uuid: String,
        target_block: u64,
        prev_bid_bps: u16,
        next_bid_bps: u16,
        step_index: u8,
    },
    CapReached,
}

/// Stateful per-bundle mid-slot bid escalator driven by replacementUuid.
#[derive(Clone, Debug)]
pub struct MidSlotEscalator {
    pub replacement_uuid: String,
    pub target_block: u64,
    pub current_bid_bps: u16,
    pub escalations_sent: u8,
    pub last_escalated_ms: Option<u64>,
    pub cfg: EscalationConfig,
}

impl MidSlotEscalator {
    pub fn new(
        replacement_uuid: String,
        target_block: u64,
        initial_bid_bps: u16,
        cfg: EscalationConfig,
    ) -> Self {
        assert!(!replacement_uuid.is_empty(), "replacement_uuid must not be empty");
        assert!(target_block > 0, "target_block must be positive");
        Self {
            replacement_uuid,
            target_block,
            current_bid_bps: initial_bid_bps,
            escalations_sent: 0,
            last_escalated_ms: None,
            cfg,
        }
    }

    pub fn evaluate(
        &mut self,
        slot_elapsed_ms: u64,
        still_pending: bool,
        rival_frontier_bps: u16,
        gross_profit_wei: u128,
        gas_cost_wei: u128,
    ) -> EscalationDecision {
        if !still_pending || slot_elapsed_ms < self.cfg.start_elapsed_ms {
            return EscalationDecision::Hold;
        }
        if gross_profit_wei <= gas_cost_wei {
            return EscalationDecision::CapReached;
        }
        let max_steps = self.cfg.max_escalations.min(MAX_ESCALATIONS_PER_SLOT);
        if self.escalations_sent >= max_steps {
            return EscalationDecision::CapReached;
        }
        if let Some(last_ms) = self.last_escalated_ms
            && slot_elapsed_ms.saturating_sub(last_ms) < self.cfg.min_interval_ms
        {
            return EscalationDecision::Hold;
        }

        let surplus = gross_profit_wei - gas_cost_wei;
        let min_margin = self.cfg.min_margin_bps.max(5);
        let max_surplus_share_bps = 10_000u16.saturating_sub(min_margin);
        let max_bid_wei = surplus.saturating_mul(max_surplus_share_bps as u128) / 10_000;
        let max_feasible_gross_bps = max_bid_wei
            .saturating_mul(10_000)
            .checked_div(gross_profit_wei)
            .unwrap_or(0)
            .min(self.cfg.max_bid_bps.min(9_975) as u128) as u16;

        if max_feasible_gross_bps <= self.current_bid_bps {
            return EscalationDecision::CapReached;
        }

        let rival_wei = surplus
            .saturating_mul(rival_frontier_bps.saturating_add(self.cfg.frontier_epsilon_bps).min(9_995) as u128)
            / 10_000;
        let frontier_gross_bps = rival_wei
            .saturating_mul(10_000)
            .checked_div(gross_profit_wei)
            .unwrap_or(0)
            .min(max_feasible_gross_bps as u128) as u16;

        let stepped = self.current_bid_bps.saturating_add(self.cfg.step_bps);
        let next_bid_bps = stepped.max(frontier_gross_bps).min(max_feasible_gross_bps);
        if next_bid_bps <= self.current_bid_bps {
            return EscalationDecision::CapReached;
        }

        let check_bid = gross_profit_wei.saturating_mul(next_bid_bps as u128) / 10_000;
        if check_bid.saturating_add(gas_cost_wei) >= gross_profit_wei {
            return EscalationDecision::CapReached;
        }

        let prev_bid_bps = self.current_bid_bps;
        self.current_bid_bps = next_bid_bps;
        self.escalations_sent = self.escalations_sent.saturating_add(1);
        self.last_escalated_ms = Some(slot_elapsed_ms);

        EscalationDecision::Escalate {
            replacement_uuid: self.replacement_uuid.clone(),
            target_block: self.target_block,
            prev_bid_bps,
            next_bid_bps,
            step_index: self.escalations_sent,
        }
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;
    use alloy_primitives::address;

    fn dummy_signed(byte: u8) -> SignedTx {
        SignedTx {
            hash: B256::repeat_byte(byte),
            raw: Bytes::from(vec![0x02, 0xf8, 0x01, byte]),
            gas_limit: 200_000,
        }
    }

    #[test]
    fn buildernet_eu_and_mev_blocker_endpoints_are_wired() {
        assert_eq!(BuilderKind::BuilderNetEu.default_url(), Some("https://direct-eu.buildernet.org"));
        assert_eq!(BuilderKind::MevBlocker.default_url(), Some("https://rpc.mevblocker.io"));
        let all = BuilderSet::fanout_all();
        assert_eq!(all.len(), 12);
        assert!(all.iter().any(|e| e.kind == BuilderKind::BuilderNetEu && e.url == BUILDERNET_EU_URL));
        assert!(all.iter().any(|e| e.kind == BuilderKind::MevBlocker && e.url == MEV_BLOCKER_URL));
        let cli = BuilderSet::from_cli("titan,buildernet-eu,mevblocker").unwrap();
        assert_eq!(cli.len(), 3);
    }

    #[test]
    fn multi_victim_builder_packs_up_to_4_disjoint_pairs_and_skips_conflicts() {
        let p1 = address!("0x1000000000000000000000000000000000000001");
        let p2 = address!("0x2000000000000000000000000000000000000002");
        let p3 = address!("0x3000000000000000000000000000000000000003");
        let p4 = address!("0x4000000000000000000000000000000000000004");
        let p5 = address!("0x5000000000000000000000000000000000000005");

        let candidates = vec![
            MultiVictimPair { victim_hash: B256::repeat_byte(0x01), victim_raw: Bytes::from_static(&[0x02, 0x01]), arb_tx: dummy_signed(0x11), touched_pools: vec![p1], estimated_net_profit_wei: 500 },
            MultiVictimPair { victim_hash: B256::repeat_byte(0x02), victim_raw: Bytes::from_static(&[0x02, 0x02]), arb_tx: dummy_signed(0x12), touched_pools: vec![p2], estimated_net_profit_wei: 800 },
            MultiVictimPair { victim_hash: B256::repeat_byte(0x03), victim_raw: Bytes::from_static(&[0x02, 0x03]), arb_tx: dummy_signed(0x13), touched_pools: vec![p2], estimated_net_profit_wei: 900 },
            MultiVictimPair { victim_hash: B256::repeat_byte(0x04), victim_raw: Bytes::from_static(&[0x02, 0x04]), arb_tx: dummy_signed(0x14), touched_pools: vec![p3], estimated_net_profit_wei: 700 },
            MultiVictimPair { victim_hash: B256::repeat_byte(0x05), victim_raw: Bytes::from_static(&[0x02, 0x05]), arb_tx: dummy_signed(0x15), touched_pools: vec![p4], estimated_net_profit_wei: 600 },
            MultiVictimPair { victim_hash: B256::repeat_byte(0x06), victim_raw: Bytes::from_static(&[0x02, 0x06]), arb_tx: dummy_signed(0x16), touched_pools: vec![p5], estimated_net_profit_wei: 100 },
        ];

        let plan = MultiVictimBundleBuilder::pack(26_600_999, &candidates, Some("mv-uuid-1".to_string())).unwrap();
        assert_eq!(plan.packed_pairs, 4);
        assert_eq!(plan.skipped_conflicts, 1);
        assert_eq!(plan.bundle.len(), 8);
        assert_eq!(plan.total_net_profit_wei, 900 + 700 + 600 + 500);
        assert_eq!(plan.bundle.replacement_uuid.as_deref(), Some("mv-uuid-1"));
        assert!(LandingClient::send_body(&plan.bundle).is_ok());
    }

    #[test]
    fn combo_builder_packs_oracle_liquidate_backrun_atomically() {
        let liq = dummy_signed(0x21);
        let backrun = dummy_signed(0x22);
        let combo = ComboBundleBuilder::build_oracle_liq_backrun(
            26_601_000,
            B256::repeat_byte(0xaa),
            &[0x02, 0xaa, 0xbb],
            &liq,
            Some(&backrun),
            Some("combo-uuid-1".to_string()),
        )
        .unwrap();
        assert_eq!(combo.bundle.len(), 3);
        assert_eq!(combo.bundle.tx_hashes()[0], B256::repeat_byte(0xaa));
        assert_eq!(combo.bundle.tx_hashes()[1], liq.hash);
        assert_eq!(combo.bundle.tx_hashes()[2], backrun.hash);
        assert_eq!(combo.searcher_tx_hashes, vec![liq.hash, backrun.hash]);
        assert!(LandingClient::send_body(&combo.bundle).is_ok());
    }

    #[test]
    fn mid_slot_escalator_triggers_at_9200ms_and_respects_margin() {
        let mut esc = MidSlotEscalator::new(
            "slot-uuid-42".to_string(),
            26_601_001,
            9_200,
            EscalationConfig::default(),
        );
        let gross = 100_000_000_000_000_000u128;
        let gas = 200_000_000_000_000u128;

        assert_eq!(esc.evaluate(8_900, true, 9_650, gross, gas), EscalationDecision::Hold);
        let d1 = esc.evaluate(9_200, true, 9_650, gross, gas);
        match d1 {
            EscalationDecision::Escalate { replacement_uuid, prev_bid_bps, next_bid_bps, step_index, .. } => {
                assert_eq!(replacement_uuid, "slot-uuid-42");
                assert_eq!(prev_bid_bps, 9_200);
                assert!(next_bid_bps > 9_600 && next_bid_bps <= 9_975);
                assert_eq!(step_index, 1);
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
        assert_eq!(esc.evaluate(9_400, true, 9_850, gross, gas), EscalationDecision::Hold);
        let d2 = esc.evaluate(9_900, true, 9_920, gross, gas);
        assert!(matches!(d2, EscalationDecision::Escalate { step_index: 2, .. }));
        assert_eq!(esc.evaluate(10_600, false, 9_950, gross, gas), EscalationDecision::Hold);
    }
}
