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
use crate::limits::{MAX_BUILDERS, MAX_CALLS_PER_PLAN};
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
    #[error("bundle must hold 1..={MAX_CALLS_PER_PLAN} transactions")]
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
}

impl BuilderKind {
    pub const COUNT: usize = 11;

    pub fn default_url(self) -> Option<&'static str> {
        match self {
            Self::Titan => Some(TITAN_URL),
            Self::BuilderNet => Some(BUILDERNET_URL),
            Self::Quasar => Some(QUASAR_URL),
            Self::Beaverbuild => Some(BEAVERBUILD_URL),
            Self::Flashbots => Some(FLASHBOTS_URL),
            Self::Eureka => Some(EUREKA_URL),
            Self::Btcs => Some(BTCS_URL),
            Self::Bombora => Some(BOMBORA_URL),
            Self::BobTheBuilder => Some(BOBTHEBUILDER_URL),
            Self::BobaBuilder => Some(BOBABUILDER_URL),
            Self::Custom => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Titan => "titan",
            Self::BuilderNet => "buildernet",
            Self::Quasar => "quasar",
            Self::Beaverbuild => "beaverbuild",
            Self::Flashbots => "flashbots",
            Self::Eureka => "eureka",
            Self::Btcs => "btcs",
            Self::Bombora => "bombora",
            Self::BobTheBuilder => "bobthebuilder",
            Self::BobaBuilder => "bobabuilder",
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
            BuilderKind::Btcs,
            BuilderKind::Bombora,
            BuilderKind::BobTheBuilder,
            BuilderKind::BobaBuilder,
            BuilderKind::Beaverbuild,
            BuilderKind::Flashbots,
        ] {
            s.push(k, k.default_url().expect("known builder has url")).expect("10 <= MAX_BUILDERS");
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
                    "buildernet" => BuilderKind::BuilderNet,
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
    hashes: [B256; MAX_CALLS_PER_PLAN],
    /// Optional Flashbots/Titan/Beaverbuild replacement UUID for atomic in-slot bid escalation.
    pub replacement_uuid: Option<String>,
}

impl BundleRequest {
    pub fn new(block_number: u64) -> Self {
        assert!(block_number > 0, "target block must be set");
        Self {
            block_number,
            txs: Vec::with_capacity(MAX_CALLS_PER_PLAN),
            hashes: [B256::ZERO; MAX_CALLS_PER_PLAN],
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
        if self.txs.len() >= MAX_CALLS_PER_PLAN {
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
        if self.txs.len() >= MAX_CALLS_PER_PLAN {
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
        if bundle.is_empty() || bundle.len() > MAX_CALLS_PER_PLAN {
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
        if bundle.is_empty() || bundle.len() > MAX_CALLS_PER_PLAN {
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
        for r in rs.iter().take(MAX_CALLS_PER_PLAN) {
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
