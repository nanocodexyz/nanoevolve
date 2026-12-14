//! TigerStyle explicit compile-time hard limits.
//! Every array, loop, queue, and search depth is bounded by one of these constants.

pub const MAX_TOKENS: usize = 2048;
pub const MAX_POOLS: usize = 4096;
pub const MAX_EDGES: usize = 16384;
pub const MAX_ADJ_PER_TOKEN: usize = 1024;
pub const MAX_TICKS_PER_POOL: usize = 128;
pub const MAX_MAVERICK_BINS: usize = 64;
pub const MAX_CURVE_COINS: usize = 4;
pub const MAX_HOPS: usize = 8;
pub const MAX_CYCLES_PER_PLAN: usize = 48;
pub const MAX_STEPS_PER_TX: usize = 144;
pub const MAX_CALLS_PER_PLAN: usize = 4;
pub const MAX_CANDIDATES: usize = 256;
pub const MAX_SIZING_ITERS: usize = 24;
pub const MAX_BELLMAN_ITERS: usize = 8;
pub const MAX_NEWTON_ITERS: usize = 64;
pub const MAX_PENDING_BUNDLES: usize = 64;
pub const MAX_REORG_DEPTH: usize = 16;
pub const MAX_TOUCHED_POOLS: usize = 256;
pub const MAX_BLOCK_TXS: usize = 2048;
pub const MAX_BUILDERS: usize = 16;
pub const MAX_EVM_VERIFY_CANDIDATES: usize = 8;
pub const MAX_SEEN_PENDING: usize = 4096;
pub const MAX_PENDING_PER_POLL: usize = 64;
/// Maximum number of pool entries saved/restored during a single pending-tx simulation.
pub const MAX_VICTIM_TOUCHED_POOLS: usize = 32;

/// Well-known Ethereum mainnet protocol addresses.
pub mod addrs {
    use alloy_primitives::{Address, address};
    pub const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    pub const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    pub const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    pub const DAI: Address = address!("0x6B175474E89094C44Da98b954EedeAC495271d0F");
    pub const WBTC: Address = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    pub const MORPHO_BLUE: Address = address!("0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb");
    pub const BALANCER_V2_VAULT: Address = address!("0xBA12222222228d8Ba445958a75a0704d566BF2C8");
    /// Balancer V3 Vault singleton on Ethereum mainnet.
    pub const BALANCER_V3_VAULT: Address = address!("0xbA1333333333a1BA1108E8412f11850A5C319bA9");
    pub const UNI_V2_FACTORY: Address = address!("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
    pub const SUSHI_V2_FACTORY: Address = address!("0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");
    pub const UNI_V3_FACTORY: Address = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
    pub const UNI_V4_POOL_MANAGER: Address = address!("0x000000000004444c5dc75cb358380d2e3de08a90");
    /// Ekubo Core singleton on Ethereum mainnet.
    pub const EKUBO_CORE: Address = address!("0xe0e0e08a6a4b9dc7bd67bcb7aad5ccef48157099");
    /// Maverick V2 Pool Factory on Ethereum mainnet.
    pub const MAVERICK_V2_FACTORY: Address = address!("0x0A7e848Aca42d879EF06507Fca0E7b33A0a63c1e");
    /// Maker LitePSM USDC-A (USDC <-> DAI).
    pub const LITE_PSM_USDC_A: Address = address!("0xf6e72Db5454dd049d0788e411b06CfAF16853042");
    /// Ring V2 pair factory (Few-wrapped Uniswap V2 fork).
    pub const RING_V2_FACTORY: Address = address!("0xeb2A625B704d73e82946d8D026e1F588eEd06416");
    /// Fluid DexT1 reserves resolver (batch-reads all pools' adjusted reserves in one eth_call).
    pub const FLUID_DEX_RESERVES_RESOLVER: Address = address!("0xE8a07a32489BD9d5a00f01A55749Cf5cB854Fd13");
    /// Fluid DexT1 pseudo-address for native ETH.
    pub const FLUID_NATIVE: Address = address!("0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");
    pub const TITAN_BUILDER: Address = address!("0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97");
}
