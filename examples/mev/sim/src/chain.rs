//! JSON-RPC access: the provider, blocks, and fork backends pinned to a block's parent.

use crate::fork::{BlockchainDb, BlockchainDbMeta, SharedBackend};
use crate::sim::BlockData;
use alloy_eips::BlockId;
use alloy_provider::{Provider, RootProvider, network::Ethereum};
use alloy_rpc_client::RpcClient;
use alloy_transport::{
    TransportError,
    layers::{OrRetryPolicyFn, RateLimitRetryPolicy, RetryBackoffLayer},
};
use evm2::evm::Cache;
use std::time::Duration;

/// The provider and runtime remote prefetching uses (set by Rpc::connect).
pub static REMOTE: std::sync::OnceLock<(RootProvider<Ethereum>, tokio::runtime::Handle)> = std::sync::OnceLock::new();

pub struct Rpc {
    pub url: String,
    /// Directory of per-block state caches (state at a block never changes, so reads are kept
    /// across runs), or None.
    pub cache_dir: Option<std::path::PathBuf>,
    pub provider: RootProvider<Ethereum>,
    pub rt: tokio::runtime::Runtime,
}

impl Rpc {
    /// Connects to the first URL of a comma-separated list that answers eth_blockNumber.
    pub fn connect(urls: &str) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().map_err(|e| e.to_string())?;
        let mut errors = Vec::new();
        for url in urls.split(',').map(str::trim).filter(|u| !u.is_empty()) {
            let parsed = match url.parse() {
                Ok(u) => u,
                Err(e) => {
                    errors.push(format!("{url}: {e}"));
                    continue;
                }
            };
            // Retry rate limits and transport failures (dropped connections), not JSON-RPC errors.
            let policy = OrRetryPolicyFn::new(RateLimitRetryPolicy::default(), |e: &TransportError| matches!(e, alloy_transport::RpcError::Transport(_)));
            let client = RpcClient::builder().layer(RetryBackoffLayer::new_with_policy(10, 300, 10_000, policy)).http(parsed);
            let provider = RootProvider::<Ethereum>::new(client);
            let ok = rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), provider.get_block_number()).await });
            match ok {
                Ok(Ok(_)) => {
                    let _ = REMOTE.set((provider.clone(), rt.handle().clone()));
                    return Ok(Self { url: url.to_string(), cache_dir: None, provider, rt });
                }
                Ok(Err(e)) => errors.push(format!("{}: {e}", redact(url))),
                Err(_) => errors.push(format!("{}: timeout", redact(url))),
            }
        }
        Err(format!("no RPC answered: {}", errors.join("; ")))
    }

    pub fn head(&self) -> Result<u64, String> {
        self.rt.block_on(self.provider.get_block_number()).map_err(|e| e.to_string())
    }

    /// A block with its transactions; with a cache directory, kept on disk (blocks never change
    /// once final; the head's blocks are not cached).
    pub fn block(&self, number: u64) -> Result<BlockData, String> {
        let path = self.cache_dir.as_ref().map(|d| d.join(format!("block-{number}.json")));
        if let Some(p) = &path
            && let Ok(text) = std::fs::read_to_string(p)
            && let Ok(block) = serde_json::from_str(&text)
        {
            return Ok(BlockData::new(block));
        }
        let block: alloy_rpc_types_eth::Block = self
            .rt
            .block_on(async { self.provider.get_block(BlockId::number(number)).full().await })
            .map_err(|e| format!("block {number}: {e}"))?
            .ok_or_else(|| format!("block {number} not found"))?;
        if let Some(p) = &path {
            let _ = std::fs::create_dir_all(p.parent().unwrap_or(p));
            let tmp = p.with_extension("tmp");
            if let Ok(text) = serde_json::to_string(&block)
                && std::fs::write(&tmp, text).is_ok()
            {
                let _ = std::fs::rename(&tmp, p);
            }
        }
        Ok(BlockData::new(block))
    }

    /// A backend reading the state after data's parent. With a cache directory, reads are kept in
    /// a file per block, written when the last handle drops.
    pub fn backend(&self, data: &BlockData) -> SharedBackend {
        self.backend_with(data, self.cache_dir.as_ref().map(|d| d.join(format!("{}.json", data.number() - 1))))
    }

    /// A backend reading the state after data's own block (for planning on top of it).
    pub fn backend_at(&self, data: &BlockData) -> SharedBackend {
        let meta = BlockchainDbMeta::new(1, data.number()).with_block_hash(data.block.header.hash).with_url(&self.url);
        SharedBackend::spawn_backend_thread(self.provider.clone(), BlockchainDb::new(meta, None), Some(BlockId::hash(data.block.header.hash)))
    }

    /// A backend with a fresh in-memory cache (for following the chain, where it rolls forward).
    pub fn backend_with(&self, data: &BlockData, path: Option<std::path::PathBuf>) -> SharedBackend {
        let parent = data.block.header.parent_hash;
        let meta = BlockchainDbMeta::new(1, data.number() - 1).with_block_hash(parent).with_url(&self.url);
        if let Some(dir) = path.as_ref().and_then(|p| p.parent()) {
            let _ = std::fs::create_dir_all(dir);
        }
        let db = BlockchainDb::new(meta, path);
        SharedBackend::spawn_backend_thread(self.provider.clone(), db, Some(BlockId::hash(parent)))
    }
}

/// Fetches what replaying the whole block reads before it runs: the block's prestate (one trace
/// plus code for accounts not cached yet), and the state the block's system calls and
/// withdrawals touch, which the trace leaves out. Returns a description for the record.
pub fn prefetch(backend: &SharedBackend, data: &BlockData, whole_block: bool) -> Result<String, String> {
    use alloy_eips::{eip2935::HISTORY_STORAGE_ADDRESS as history, eip4788::BEACON_ROOTS_ADDRESS as beacon_roots};
    use alloy_eips::{eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS as wr, eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS as cr};
    use alloy_primitives::U256;
    let header = &data.block.header;
    let mut accounts = vec![header.beneficiary, beacon_roots, history, wr, cr];
    let mut slots = Vec::new();
    for slot in 0..4u64 {
        slots.push((wr, U256::from(slot)));
        slots.push((cr, U256::from(slot)));
    }
    let ts = U256::from(header.timestamp % 8191);
    slots.push((beacon_roots, ts));
    slots.push((beacon_roots, ts + U256::from(8191)));
    slots.push((history, U256::from((header.number - 1) % 8191)));
    // The trace leaves out accounts that do not exist yet, such as fresh transfer recipients.
    {
        use alloy_consensus::Transaction as _;
        for tx in &data.txs {
            accounts.push(tx.signer());
            if let Some(to) = tx.inner().to() {
                accounts.push(to);
            }
        }
        accounts.sort();
        accounts.dedup();
    }
    if whole_block && let Some(w) = &data.block.withdrawals {
        accounts.extend(w.iter().map(|w| w.address));
    }
    std::thread::scope(|s| {
        let extra = s.spawn(|| backend.prefetch(accounts, slots.into_iter().map(|(a, k)| (a, k.into()))));
        let trace = backend.prefetch_block(BlockId::number(header.number));
        let extra = extra.join().map_err(|_| "prefetch panicked".to_string())?;
        Ok(format!("trace {:?}, extra {:?}", trace.map_err(|e| e.to_string())?, extra.map_err(|e| e.to_string())?))
    })
}

/// Moves a backend to the next block: writes the replayed block's final state into its cache
/// and pins later fetches to that block. Valid only when that block replayed in full and matched
/// its header: then every cached entry is the state after it.
pub fn roll(backend: &SharedBackend, data: &BlockData, cache: &Cache) -> Result<(), String> {
    let db = backend.data();
    let mut accounts = alloy_primitives::map::AddressMap::default();
    for (address, info) in &cache.accounts {
        let info = info.clone().map(|mut i| {
            if i.code.is_none()
                && let Some(code) = cache.contracts.get(&i.code_hash)
            {
                i.code = Some(code.clone());
            }
            i
        });
        accounts.insert(*address, info);
    }
    db.extend_accounts(accounts);
    // Slot by slot: the block's writes update the cache without dropping other cached slots.
    for (address, slots) in &cache.storage {
        if slots.wiped {
            // Created and destroyed in the block: its storage is fetched again if read.
            continue;
        }
        for (key, value) in &slots.slots {
            db.insert_storage(*address, *key, *value);
        }
    }
    // The block's post-execution changes (withdrawals, request contracts) are not in the copied
    // state: drop those accounts so they are fetched again at the new pin.
    {
        use alloy_eips::{eip2935::HISTORY_STORAGE_ADDRESS, eip4788::BEACON_ROOTS_ADDRESS};
        use alloy_eips::{eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS};
        let mut stale = vec![
            HISTORY_STORAGE_ADDRESS,
            BEACON_ROOTS_ADDRESS,
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
            data.block.header.beneficiary,
        ];
        if let Some(w) = &data.block.withdrawals {
            stale.extend(w.iter().map(|w| w.address));
        }
        let mut accounts = db.write_accounts();
        let mut storage = db.write_storage();
        for a in stale {
            accounts.remove(&a);
            storage.remove(&a);
        }
    }
    backend.set_pinned_block(BlockId::hash(data.block.header.hash)).map_err(|e| e.to_string())?;
    let mut meta = db.meta();
    meta.block_number = data.number();
    meta.block_hash = Some(data.block.header.hash);
    db.set_meta(meta);
    Ok(())
}

pub fn redact(url: &str) -> String {
    // Keep the scheme and host only: paths of hosted RPCs often carry API keys.
    match url.split_once("://") {
        Some((scheme, rest)) => format!("{scheme}://{}", rest.split('/').next().unwrap_or("")),
        None => url.to_string(),
    }
}
