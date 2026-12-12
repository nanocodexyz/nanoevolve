//! TigerStyle explicit compile-time hard limits for HyperLiquid MEV.
//! Every array, loop, queue, and search depth is bounded by one of these constants.

pub const MAX_TOKENS: usize = 128;
pub const MAX_POOLS: usize = 512;
pub const MAX_EDGES: usize = 1024;
pub const MAX_ADJ_PER_TOKEN: usize = 256;
pub const MAX_HOPS: usize = 6;
pub const MAX_CYCLES_PER_PLAN: usize = 16;
pub const MAX_STEPS_PER_TX: usize = 12;
pub const MAX_CANDIDATES: usize = 128;
pub const MAX_SIZING_ITERS: usize = 24;
pub const MAX_BELLMAN_ITERS: usize = 6;
pub const MAX_NEWTON_ITERS: usize = 64;
pub const MAX_PENDING_TXS: usize = 8;
pub const MAX_TOUCHED_POOLS: usize = 128;
pub const MAX_BLOCK_TXS: usize = 256;
pub const MAX_BOOK_LEVELS: usize = 32;
pub const MAX_TICKS_PER_POOL: usize = 128;
pub const MAX_REORG_DEPTH: usize = 8;
pub const MAX_EVM_VERIFY: usize = 4;

// HIP-1 / HIP-2 / HIP-3 / HIP-4 explicit compile-time hard bounds.
pub const MAX_HIP1_TOKENS: usize = 64;
pub const MAX_HIP2_LEVELS: usize = 32;
pub const HIP2_DEFAULT_GRID_BPS: u16 = 30; // 0.3% geometric grid spacing
pub const HIP2_DEFAULT_TICK_SECS: u16 = 3; // 3-second tick updates
pub const MAX_HIP3_DEXS: usize = 16;
pub const HIP3_ASSET_BASE_IDX: u32 = 100_000;
pub const HIP3_DEX_STRIDE: u32 = 10_000;
pub const MAX_HIP_SIGNALS: usize = 64;
pub const HIP4_PARITY_ONE_RAW: u64 = 1_000_000; // $1.00 in 1e-6 fixed-point

/// HyperEVM chain 999 well-known addresses.
pub mod addrs {
    use alloy_primitives::{Address, address};
    pub const WHYPE: Address = address!("0x5555555555555555555555555555555555555555");
    pub const USDC: Address = address!("0xb88339cb7199b77e23db6e890353e22632ba630f");
    pub const USDT0: Address = address!("0xb8ce59fc3717ada4c02eadf9682a9e934f625ebb");
    pub const UBTC: Address = address!("0x9fdbda0a5e284c32744d2f17ee5c74b284993463");
    pub const UETH: Address = address!("0xbe6727b535545c67d5caa73dea54865b92cf7907");
    pub const CORE_WRITER: Address = address!("0x3333333333333333333333333333333333333333");
    pub const HYPE_SYSTEM_ADDR: Address = address!("0x2222222222222222222222222222222222222222");
    pub const L1READ_ORACLE_PX: Address = address!("0x0000000000000000000000000000000000000807");
    pub const L1READ_SPOT_PX: Address = address!("0x0000000000000000000000000000000000000808");
    pub const L1READ_BLOCK_NUM: Address = address!("0x0000000000000000000000000000000000000809");
    pub const L1READ_BBO: Address = address!("0x000000000000000000000000000000000000080e");
}

/// HyperEVM chain ID.
pub const CHAIN_ID: u64 = 999;
/// Small block gas limit (1-second blocks).
pub const SMALL_BLOCK_GAS: u64 = 3_000_000;
/// Big block gas limit (60-second blocks).
pub const BIG_BLOCK_GAS: u64 = 30_000_000;
