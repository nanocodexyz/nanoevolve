//! Mempool & MEV-Share oracle transaction decoder and price-update watcher.
//!
//! Detects pending Chainlink OCR2/OCR1 `transmit`, Chainlink SVR DualAggregator (`version() == 6`)
//! direct/Forwarder/MEV-Share updates, Pyth `updatePriceFeeds`, and Chronicle `poke` transactions
//! BEFORE block inclusion so the liquidation engine can build atomic
//! `[oracle_tx, flash_liquidate_tx]` backrun bundles in the exact block a borrower crosses HF < 1.0.
//!
//! Hot-path `inspect_pending_tx` and `inspect_mev_share_event` perform ZERO heap allocations.

use alloy_primitives::{Address, B256, U256, address, b256};

/// Maximum tracked oracle feed contracts (fixed-capacity TigerStyle bound).
pub const MAX_ORACLE_FEEDS: usize = 128;

/// Chainlink SVR DualAggregator `version()` return value (`6`).
pub const CHAINLINK_SVR_VERSION: u64 = 6;

/// Chainlink OCR2 `transmit(bytes32[3],bytes,bytes32[],bytes32[],bytes32)` selector.
pub const SEL_CHAINLINK_OCR2_TRANSMIT: [u8; 4] = [0xc9, 0x80, 0x75, 0x39];
/// Chainlink OCR1 `transmit(bytes,bytes32[],bytes32[],bytes32)` selector.
pub const SEL_CHAINLINK_OCR1_TRANSMIT: [u8; 4] = [0x87, 0xa2, 0x57, 0xc7];
/// Chainlink Forwarder `forward(address,bytes)` selector (used by SVR MEV-Share bundles).
pub const SEL_CHAINLINK_FORWARD: [u8; 4] = [0x6f, 0xad, 0xcf, 0x72];
/// Chainlink `version() -> uint256` selector (returns 6 for SVR DualAggregator).
pub const SEL_CHAINLINK_VERSION: [u8; 4] = [0x54, 0xfd, 0x4d, 0x50];
/// EACAggregatorProxy `aggregator() -> address` selector.
pub const SEL_CHAINLINK_AGGREGATOR: [u8; 4] = [0x24, 0x5a, 0x7b, 0xfc];
/// DualAggregator `primaryAggregator() -> address` selector.
pub const SEL_SVR_PRIMARY_AGGREGATOR: [u8; 4] = [0xb5, 0xc9, 0x61, 0x5a];
/// DualAggregator `secondaryAggregator() -> address` selector.
pub const SEL_SVR_SECONDARY_AGGREGATOR: [u8; 4] = [0x0c, 0x0e, 0x13, 0x1e];
/// Pyth `updatePriceFeeds(bytes[])` selector.
pub const SEL_PYTH_UPDATE_PRICE_FEEDS: [u8; 4] = [0xef, 0x9e, 0x5e, 0x28];
/// Pyth `updatePriceFeedsIfNecessary(bytes[],bytes32[],uint64[])` selector.
pub const SEL_PYTH_UPDATE_IF_NECESSARY: [u8; 4] = [0x28, 0x36, 0xa3, 0xc6];
/// Chronicle `poke(ValAgeSig[])` / Scribe `poke_optimized_7136211(uint256,uint256)` selector.
pub const SEL_CHRONICLE_POKE_OPT: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
/// Chronicle standard `poke` selector `poke((uint256,uint256,uint8,bytes32,bytes32)[])`.
pub const SEL_CHRONICLE_POKE: [u8; 4] = [0xa8, 0x3f, 0x33, 0xd0];

/// Chainlink `AnswerUpdated(int256 indexed current, uint256 indexed roundId, uint256 updatedAt)` topic0.
pub const TOPIC_ANSWER_UPDATED: B256 = b256!("0559884fd3a460db3073b7fc896cc77986f16e378210ded43186175bf646fc5f");
/// Chainlink OCR2 `NewTransmission(uint32 indexed aggregatorRoundId, int192 answer, address transmitter, int192[] observations, bytes observers, bytes32 rawReportContext)` topic0.
pub const TOPIC_NEW_TRANSMISSION: B256 = b256!("f6a97944f31ea060dfde0566e4167c1a1082551e64b60ecb14d599a9d023d451");

/// Pyth mainnet contract address.
pub const PYTH_MAINNET: Address = address!("4305FB66699C3B2702D4d05CF36551390A4c69C6");

// Canonical Ethereum mainnet tokens for oracle feed mapping.
pub const TOKEN_WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
pub const TOKEN_WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
pub const TOKEN_CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
pub const TOKEN_TBTC: Address = address!("18084fbA666a33d37592fA2633fD49a74DD93a88");
pub const TOKEN_WSTETH: Address = address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0");
pub const TOKEN_RETH: Address = address!("ae78736Cd615f374D3085123A210448E74Fc6393");
pub const TOKEN_WEETH: Address = address!("Cd5fE23C85820F7B72D0926FC9b05b43E359b7ee");
pub const TOKEN_CBETH: Address = address!("Be9895146f7AF43049ca1c1AE358B0541Ea49704");
pub const TOKEN_OSETH: Address = address!("f1C9acDc66974dFB6dEcB12aA385b9cD01190E38");
pub const TOKEN_RSETH: Address = address!("A1290d69c65A6Fe4DF752f95823fae25cB99e5A7");
pub const TOKEN_EZETH: Address = address!("bf5495Efe5DB9ce00f80364C8B423567e58d2110");
pub const TOKEN_SFRXETH: Address = address!("ac3E018457B222d93114458476f3E3416Abbe38F");
pub const TOKEN_USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
pub const TOKEN_USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
pub const TOKEN_DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
pub const TOKEN_USDE: Address = address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3");
pub const TOKEN_SUSDE: Address = address!("9D39A5DE30e57443BfF2A8307A4256c8797A3497");
pub const TOKEN_CRVUSD: Address = address!("f939E0A03FB07F59A73314E73794Be0E57ac1b4E");
pub const TOKEN_CRV: Address = address!("D533a949740bb3306d119CC777fa900bA034cd52");
pub const TOKEN_LINK: Address = address!("514910771AF9Ca656af840dff83E8264EcF986CA");
pub const TOKEN_AAVE: Address = address!("7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9");
pub const TOKEN_UNI: Address = address!("1f9840a85d5aF5bf1D1762F925BDADdC4201F984");
pub const TOKEN_COMP: Address = address!("c00e94Cb662C3520282E6f5717214004A7f26888");
pub const TOKEN_GHO: Address = address!("40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f");
pub const TOKEN_MKR: Address = address!("9f8F72aA9304c8B593d555F12eF6589cC3A579A2");
pub const TOKEN_LDO: Address = address!("5A98FcBEA516Cf06857215779Fd812CA3beF1B32");
/// YFI token (yearn.finance governance token) - used in Morpho YFI/USDC market.
pub const TOKEN_YFI: Address = address!("0bc529c00C6401aEF6D220BE8C6Ea1667F6Ad93e");
/// EURCV stablecoin (Societe Generale Forge) - used in Morpho WBTC/EURCV market.
pub const TOKEN_EURCV: Address = address!("5F7827FDeb7c20b443265Fc2F40845B715385Ff2");
/// dCOMP (Morpho-collateralized COMP position) - used in Morpho dCOMP/USDC market.
pub const TOKEN_DCOMP: Address = address!("91d14789071e5E195FFC9F745348736677De3292");
pub const TOKEN_RLUSD: Address = address!("8292Bb45bf1Ee4d140127049757C2E0fF06317eD");
pub const TOKEN_EUSDE: Address = address!("90D2af7d622ca3141efA4d8f1F24d86E5974Cc8F");
pub const TOKEN_LBTC: Address = address!("8236a87084f8B84306f72007F36F2618A5634494");
pub const TOKEN_USDS: Address = address!("dC035D45d973E3EC169d2276DDab16f1e407384F");

// Verified Ethereum mainnet Chainlink SVR DualAggregator (version() == 6) proxies
// used by Aave V3 / Morpho / Compound SVR feeds (verified against aave-address-book).
pub const SVR_FEED_WETH_USD: Address = address!("5424384B256154046E9667dDFaaa5e550145215e");
pub const SVR_FEED_CBBTC_TBTC_USD: Address = address!("b41E773f507F7a7EA890b1afB7d2b660c30C8B0A");
pub const SVR_FEED_LINK_USD: Address = address!("C7e9b623ed51F033b32AE7f1282b1AD62C28C183");
pub const SVR_FEED_AAVE_USD: Address = address!("F02C1e2A3B77c1cacC72f72B44f7d0a4c62e4a85");
pub const SVR_FEED_WBTC_USD: Address = address!("Daa4B74C6bAc4e25188e64ebc68DB5050b690cAc");
pub const SVR_FEED_WSTETH_USD: Address = address!("e1D97bF61901B075E9626c8A2340a7De385861Ef");
pub const SVR_FEED_CBETH_USD: Address = address!("889399C34461b25d70d43931e6cE9E40280E617B");
pub const SVR_FEED_RETH_USD: Address = address!("6929706c42d637DF5Ebf7F0BcfF2aF47F84Ea69D");
pub const SVR_FEED_WEETH_USD: Address = address!("87625393534d5C102cADB66D37201dF24cc26d4C");
pub const SVR_FEED_LBTC_USD: Address = address!("f8c04B50499872A5B5137219DEc0F791f7f620D0");
pub const SVR_FEED_USDC_USD: Address = address!("3f73F03aa83B2A48ed27E964eD0fDb590332095B");
pub const SVR_FEED_USDT_USD: Address = address!("260326c220E469358846b187eE53328303Efe19C");
pub const SVR_FEED_DAI_USD: Address = address!("5c66322CA59bB61e867B28195576DbD8dA4b08dE");

/// Static metadata entry for a Chainlink SVR DualAggregator (`version() == 6`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SvrDualAggregatorEntry {
    pub label: &'static str,
    /// DualAggregator proxy address queried by Aave/Morpho/Compound oracles.
    pub proxy: Address,
    /// Primary underlying asset priced by this SVR feed.
    pub asset: Address,
    /// Optional secondary alias asset sharing the exact same SVR proxy (e.g., cbBTC & tBTC).
    pub alias_asset: Address,
    pub decimals: u8,
    pub expected_version: u64,
}

/// Canonical Ethereum mainnet Chainlink SVR DualAggregator registry for Aave V3 / Morpho / Compound.
pub const MAINNET_SVR_FEEDS: &[SvrDualAggregatorEntry] = &[
    SvrDualAggregatorEntry { label: "WETH/USD SVR", proxy: SVR_FEED_WETH_USD, asset: TOKEN_WETH, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "cbBTC+tBTC/USD SVR", proxy: SVR_FEED_CBBTC_TBTC_USD, asset: TOKEN_CBBTC, alias_asset: TOKEN_TBTC, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "LINK/USD SVR", proxy: SVR_FEED_LINK_USD, asset: TOKEN_LINK, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "AAVE/USD SVR", proxy: SVR_FEED_AAVE_USD, asset: TOKEN_AAVE, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "WBTC/USD SVR", proxy: SVR_FEED_WBTC_USD, asset: TOKEN_WBTC, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "wstETH/USD SVR", proxy: SVR_FEED_WSTETH_USD, asset: TOKEN_WSTETH, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "cbETH/USD SVR", proxy: SVR_FEED_CBETH_USD, asset: TOKEN_CBETH, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "rETH/USD SVR", proxy: SVR_FEED_RETH_USD, asset: TOKEN_RETH, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "weETH/USD SVR", proxy: SVR_FEED_WEETH_USD, asset: TOKEN_WEETH, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "LBTC/USD SVR", proxy: SVR_FEED_LBTC_USD, asset: TOKEN_LBTC, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "USDC/USD SVR", proxy: SVR_FEED_USDC_USD, asset: TOKEN_USDC, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "USDT/USD SVR", proxy: SVR_FEED_USDT_USD, asset: TOKEN_USDT, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
    SvrDualAggregatorEntry { label: "DAI/USD SVR", proxy: SVR_FEED_DAI_USD, asset: TOKEN_DAI, alias_asset: Address::ZERO, decimals: 8, expected_version: CHAINLINK_SVR_VERSION },
];

/// Supported on-chain oracle protocol families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleProtocol {
    ChainlinkOcr2,
    ChainlinkOcr1,
    /// Chainlink Smart Value Recapture (SVR) DualAggregator (`version() == 6`, MEV-Share routed).
    ChainlinkSvr,
    Pyth,
    Chronicle,
}

/// One registered price feed monitored in the mempool and MEV-Share stream.
#[derive(Clone, Copy, Debug)]
pub struct OracleFeed {
    pub protocol: OracleProtocol,
    /// Contract address receiving `transmit` / `poke` / `updatePriceFeeds` (or primary SVR aggregator).
    pub aggregator: Address,
    /// Optional proxy address (e.g., EACAggregatorProxy or SVR DualAggregator) for downstream lookups.
    pub proxy: Address,
    /// Optional secondary fallback aggregator (populated for Chainlink SVR DualAggregator feeds).
    pub secondary_aggregator: Address,
    /// Underlying collateral or debt token priced by this feed.
    pub asset: Address,
    /// Price decimals (typically 8 for USD feeds, 18 for ETH-denominated feeds).
    pub decimals: u8,
    /// Last known on-chain answer (scaled by `10^decimals`).
    pub last_answer: u128,
    /// True when this feed is a Chainlink SVR DualAggregator (`version() == 6`).
    pub is_svr: bool,
}

impl Default for OracleFeed {
    fn default() -> Self {
        Self {
            protocol: OracleProtocol::ChainlinkOcr2,
            aggregator: Address::ZERO,
            proxy: Address::ZERO,
            secondary_aggregator: Address::ZERO,
            asset: Address::ZERO,
            decimals: 8,
            last_answer: 0,
            is_svr: false,
        }
    }
}

/// Decoded pending oracle price update extracted from a mempool tx or MEV-Share hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OracleUpdate {
    pub protocol: OracleProtocol,
    pub feed_addr: Address,
    pub proxy_addr: Address,
    pub asset: Address,
    pub decimals: u8,
    pub tx_hash: B256,
    pub old_answer: u128,
    /// New answer scaled by `10^decimals` (0 when Pyth VAA payload needs EVM simulation).
    pub new_answer: u128,
    /// Signed price move in basis points relative to `old_answer` (negative = price drop).
    pub price_delta_bps: i64,
}

/// Checks whether the raw ABI output of `version()` equals `6` (Chainlink SVR DualAggregator).
#[inline]
pub fn is_svr_dual_aggregator_version(raw: &[u8]) -> bool {
    raw.len() >= 32 && U256::from_be_slice(&raw[..32]) == U256::from(CHAINLINK_SVR_VERSION)
}

/// Fixed-capacity mempool + MEV-Share oracle watcher. Zero heap allocations on the hot path.
#[derive(Clone, Copy, Debug)]
pub struct OracleWatcher {
    feeds: [OracleFeed; MAX_ORACLE_FEEDS],
    count: usize,
}

impl Default for OracleWatcher {
    fn default() -> Self {
        Self::mainnet_default()
    }
}

impl OracleWatcher {
    pub const fn empty() -> Self {
        Self {
            feeds: [OracleFeed {
                protocol: OracleProtocol::ChainlinkOcr2,
                aggregator: Address::ZERO,
                proxy: Address::ZERO,
                secondary_aggregator: Address::ZERO,
                asset: Address::ZERO,
                decimals: 8,
                last_answer: 0,
                is_svr: false,
            }; MAX_ORACLE_FEEDS],
            count: 0,
        }
    }

    /// Seeded with major Ethereum mainnet Chainlink OCR2/V3 aggregators, SVR DualAggregators, and Pyth.
    pub fn mainnet_default() -> Self {
        let mut w = Self::empty();
        let seeds: &[(OracleProtocol, Address, Address, Address, u8)] = &[
            // ETH / USD (OCR2 aggregator + proxy)
            (OracleProtocol::ChainlinkOcr2, address!("37bC7498f4FF12C19678ee8fE19d713b87F6a9e6"), address!("5f4eC3Df9cbd43714FE2740f5E3616155c5b8419"), TOKEN_WETH, 8),
            // BTC / USD (prices WBTC & cbBTC in Aave/Morpho/Comet)
            (OracleProtocol::ChainlinkOcr2, address!("Ae74faA92cB67A95ebCAB07358bC222e33A34dA7"), address!("F4030086522a5bEEa4988F8cA5B36dbC97BeE88c"), TOKEN_WBTC, 8),
            // WBTC / BTC
            (OracleProtocol::ChainlinkOcr2, address!("5e14275b5608568f0A0a7717A384D1b26d958432"), address!("fdFD9C85aD200c506Cf9e21F1FD8dd01932FBB23"), TOKEN_WBTC, 8),
            // cbBTC / USD
            (OracleProtocol::ChainlinkOcr2, address!("2665701293fCbEB223D11A08D826563EDcCE423A"), address!("2665701293fCbEB223D11A08D826563EDcCE423A"), TOKEN_CBBTC, 8),
            // stETH / USD
            (OracleProtocol::ChainlinkOcr2, address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf"), address!("CfE54B5cD566aB89272946F602D76Ea879CAb4a8"), TOKEN_WSTETH, 8),
            // stETH / ETH
            (OracleProtocol::ChainlinkOcr2, address!("716BB759A5f6faCdfF9190197799F0996D569037"), address!("86392dC19c0b719886221c78AB11eb8Cf5c52812"), TOKEN_WSTETH, 18),
            // rETH / ETH
            (OracleProtocol::ChainlinkOcr2, address!("536218f9E9Eb48863970252233c8F271f554C2d0"), address!("536218f9E9Eb48863970252233c8F271f554C2d0"), TOKEN_RETH, 18),
            // weETH / ETH
            (OracleProtocol::ChainlinkOcr2, address!("5c9C449BbC9a6075A2c061dF312a35fd1E05fF22"), address!("5c9C449BbC9a6075A2c061dF312a35fd1E05fF22"), TOKEN_WEETH, 18),
            // USDC / USD
            (OracleProtocol::ChainlinkOcr2, address!("789190466E21a8b78b8027866CBBDc151542A26C"), address!("8fFfFfd4AfB6115b954Bd326cbe7B4BA576818f6"), TOKEN_USDC, 8),
            // USDT / USD
            (OracleProtocol::ChainlinkOcr2, address!("a9F30e6ED4098e9439B2ac8aEA2d3fc26BcEbb45"), address!("3E7d1eAB13ad0104d2750B8863b489D65364e32D"), TOKEN_USDT, 8),
            // DAI / USD
            (OracleProtocol::ChainlinkOcr2, address!("773616E4d11A78F511299002da57A0a94577F1f4"), address!("Aed0c38402a5d19df6E4c03F4E2DceD6e29c1ee9"), TOKEN_DAI, 8),
            // USDe / USD
            (OracleProtocol::ChainlinkOcr2, address!("a569d910839Ae8865Da8F8e70FfFb0cBA869F961"), address!("a569d910839Ae8865Da8F8e70FfFb0cBA869F961"), TOKEN_USDE, 8),
            // LINK / USD
            (OracleProtocol::ChainlinkOcr2, address!("7E860098F58bBFC8648a4311b374B1D669a2bc6B"), address!("2c1d072e956AFFC0D435Cb7AC38EF18d24d9127c"), TOKEN_LINK, 8),
            // AAVE / USD
            (OracleProtocol::ChainlinkOcr2, address!("e3f0DEDe4B499c07e12475087AB2a084b5793c10"), address!("547a514d5e3769680Ce22B2361c10Ea13619e8a9"), TOKEN_AAVE, 8),
            // UNI / USD (for Firepit & Compound/Aave pricing)
            (OracleProtocol::ChainlinkOcr2, address!("553303d460EE0afB37EdFf9bE42922D8FF63220e"), address!("553303d460EE0afB37EdFf9bE42922D8FF63220e"), TOKEN_UNI, 8),
            // Pyth mainnet router
            (OracleProtocol::Pyth, PYTH_MAINNET, PYTH_MAINNET, Address::ZERO, 8),
        ];
        for &(protocol, aggregator, proxy, asset, decimals) in seeds {
            let _ = w.register_feed(OracleFeed {
                protocol,
                aggregator,
                proxy,
                secondary_aggregator: Address::ZERO,
                asset,
                decimals,
                last_answer: 0,
                is_svr: false,
            });
        }
        // Register all canonical Ethereum mainnet Chainlink SVR DualAggregator (version()==6) feeds.
        for entry in MAINNET_SVR_FEEDS {
            let _ = w.register_svr_feed(entry.proxy, entry.proxy, Address::ZERO, entry.asset, entry.decimals);
        }
        w
    }

    pub fn feed_count(&self) -> usize {
        self.count
    }

    pub fn feeds(&self) -> &[OracleFeed] {
        &self.feeds[..self.count]
    }

    /// Registers or updates a feed. Returns false if at capacity.
    pub fn register_feed(&mut self, feed: OracleFeed) -> bool {
        if feed.aggregator == Address::ZERO {
            return false;
        }
        for i in 0..self.count {
            if self.feeds[i].aggregator == feed.aggregator && self.feeds[i].proxy == feed.proxy {
                self.feeds[i] = feed;
                return true;
            }
        }
        if self.count >= MAX_ORACLE_FEEDS {
            return false;
        }
        self.feeds[self.count] = feed;
        self.count += 1;
        true
    }

    /// Registers a Chainlink SVR DualAggregator (`version() == 6`) feed.
    pub fn register_svr_feed(
        &mut self,
        proxy: Address,
        primary_aggregator: Address,
        secondary_aggregator: Address,
        asset: Address,
        decimals: u8,
    ) -> bool {
        let agg = if primary_aggregator != Address::ZERO { primary_aggregator } else { proxy };
        self.register_feed(OracleFeed {
            protocol: OracleProtocol::ChainlinkSvr,
            aggregator: agg,
            proxy,
            secondary_aggregator,
            asset,
            decimals,
            last_answer: 0,
            is_svr: true,
        })
    }

    /// Dynamically binds resolved on-chain `primaryAggregator()` and `secondaryAggregator()`
    /// addresses onto an existing SVR DualAggregator feed entry.
    pub fn bind_svr_aggregators(&mut self, proxy: Address, primary: Address, secondary: Address) -> bool {
        for i in 0..self.count {
            if self.feeds[i].proxy == proxy && self.feeds[i].is_svr {
                if primary != Address::ZERO {
                    self.feeds[i].aggregator = primary;
                }
                if secondary != Address::ZERO {
                    self.feeds[i].secondary_aggregator = secondary;
                }
                return true;
            }
        }
        false
    }

    /// Updates cached `last_answer` for any feed matching `addr` (primary, proxy, or secondary).
    pub fn update_cached_price(&mut self, addr: Address, answer: u128) {
        if addr == Address::ZERO {
            return;
        }
        for i in 0..self.count {
            let f = &mut self.feeds[i];
            if f.aggregator == addr || f.proxy == addr || (f.secondary_aggregator != Address::ZERO && f.secondary_aggregator == addr) {
                f.last_answer = answer;
            }
        }
    }

    /// Fast scan whether `to` is any tracked oracle aggregator, proxy, or SVR secondary aggregator.
    #[inline]
    pub fn is_tracked_oracle(&self, to: Address) -> bool {
        self.find_feed(to).is_some()
    }

    /// Inspects a pending mempool or MEV-Share transaction for an oracle price update.
    /// Zero heap allocations. Supports:
    /// - Chainlink OCR2 `transmit` (including SVR DualAggregator feeds)
    /// - Chainlink SVR Forwarder `forward(address target, bytes data)` wrapping `transmit`
    /// - Chainlink OCR1 `transmit`
    /// - Pyth `updatePriceFeeds` / `updatePriceFeedsIfNecessary`
    /// - Chronicle `poke`
    pub fn inspect_pending_tx(&self, tx_hash: B256, to: Address, input: &[u8]) -> Option<OracleUpdate> {
        if input.len() < 4 || to == Address::ZERO {
            return None;
        }
        let sel: [u8; 4] = [input[0], input[1], input[2], input[3]];

        // Unwrap Chainlink Forwarder `forward(address to, bytes data)` used by SVR MEV-Share txs.
        let (effective_to, effective_input, effective_sel) = if sel == SEL_CHAINLINK_FORWARD {
            let (inner_to, inner_data) = unwrap_forwarder_call(input)?;
            if inner_data.len() < 4 {
                return None;
            }
            let isel = [inner_data[0], inner_data[1], inner_data[2], inner_data[3]];
            (inner_to, inner_data, isel)
        } else {
            (to, input, sel)
        };

        let is_ocr2 = effective_sel == SEL_CHAINLINK_OCR2_TRANSMIT;
        let is_ocr1 = effective_sel == SEL_CHAINLINK_OCR1_TRANSMIT;
        let is_pyth = effective_sel == SEL_PYTH_UPDATE_PRICE_FEEDS || effective_sel == SEL_PYTH_UPDATE_IF_NECESSARY;
        let is_chronicle = effective_sel == SEL_CHRONICLE_POKE || effective_sel == SEL_CHRONICLE_POKE_OPT;
        if !(is_ocr2 || is_ocr1 || is_pyth || is_chronicle) {
            return None;
        }

        let feed = self.find_feed(effective_to)?;
        let new_answer = if is_ocr2 {
            decode_ocr2_transmit_median(effective_input)?
        } else if is_ocr1 {
            decode_ocr1_transmit_median(effective_input)?
        } else if is_chronicle {
            decode_chronicle_poke_value(effective_input).unwrap_or(0)
        } else {
            0
        };

        let delta_bps = compute_delta_bps(feed.last_answer, new_answer);
        let protocol = if feed.is_svr {
            OracleProtocol::ChainlinkSvr
        } else if is_ocr2 {
            OracleProtocol::ChainlinkOcr2
        } else if is_ocr1 {
            OracleProtocol::ChainlinkOcr1
        } else if is_pyth {
            OracleProtocol::Pyth
        } else {
            OracleProtocol::Chronicle
        };

        Some(OracleUpdate {
            protocol,
            feed_addr: feed.aggregator,
            proxy_addr: feed.proxy,
            asset: feed.asset,
            decimals: feed.decimals,
            tx_hash,
            old_answer: feed.last_answer,
            new_answer,
            price_delta_bps: delta_bps,
        })
    }

    /// Decodes a Flashbots MEV-Share log hint (`AnswerUpdated` or `NewTransmission`) from a
    /// pending Chainlink SVR or standard OCR2 transaction into an `OracleUpdate`. Zero heap alloc.
    pub fn inspect_mev_share_event(
        &self,
        tx_hash: B256,
        emitter: Address,
        topics: &[B256],
        data: &[u8],
    ) -> Option<OracleUpdate> {
        if emitter == Address::ZERO || topics.is_empty() {
            return None;
        }
        let feed = self.find_feed(emitter)?;
        let topic0 = topics[0];

        let new_answer = if topic0 == TOPIC_ANSWER_UPDATED {
            // AnswerUpdated(int256 indexed current, uint256 indexed roundId, uint256 updatedAt)
            let current = topics.get(1)?;
            read_abi_positive_u128(current.as_slice(), 0)?
        } else if topic0 == TOPIC_NEW_TRANSMISSION {
            // NewTransmission(uint32 indexed aggregatorRoundId, int192 answer, address transmitter, ...)
            // word 0 of data = int192 answer
            read_abi_positive_u128(data, 0)?
        } else {
            return None;
        };

        if new_answer == 0 {
            return None;
        }

        Some(OracleUpdate {
            protocol: if feed.is_svr { OracleProtocol::ChainlinkSvr } else { feed.protocol },
            feed_addr: feed.aggregator,
            proxy_addr: feed.proxy,
            asset: feed.asset,
            decimals: feed.decimals,
            tx_hash,
            old_answer: feed.last_answer,
            new_answer,
            price_delta_bps: compute_delta_bps(feed.last_answer, new_answer),
        })
    }

    #[inline]
    fn find_feed(&self, addr: Address) -> Option<&OracleFeed> {
        if addr == Address::ZERO {
            return None;
        }
        for i in 0..self.count {
            let f = &self.feeds[i];
            if f.aggregator == addr || f.proxy == addr || (f.secondary_aggregator != Address::ZERO && f.secondary_aggregator == addr) {
                return Some(f);
            }
        }
        None
    }
}

#[inline]
fn compute_delta_bps(old_answer: u128, new_answer: u128) -> i64 {
    if old_answer > 0 && new_answer > 0 {
        let diff = new_answer as i128 - old_answer as i128;
        ((diff * 10_000) / (old_answer as i128)) as i64
    } else {
        0
    }
}

/// Unwraps Chainlink Forwarder `forward(address to, bytes data)` (selector `0x6fadcf72`)
/// into `(target_address, inner_calldata_slice)` without allocating.
pub fn unwrap_forwarder_call(input: &[u8]) -> Option<(Address, &[u8])> {
    if input.len() < 4 || input[..4] != SEL_CHAINLINK_FORWARD {
        return None;
    }
    let params = input.get(4..)?;
    if params.len() < 64 {
        return None;
    }
    // word 0 = address to (low 20 bytes)
    let target = Address::from_slice(&params[12..32]);
    // word 1 = offset to bytes data
    let data_off = read_abi_usize(params, 32)?;
    let data_len = read_abi_usize(params, data_off)?;
    if data_len == 0 || data_len > 32_768 {
        return None;
    }
    let start = data_off.checked_add(32)?;
    let end = start.checked_add(data_len)?;
    Some((target, params.get(start..end)?))
}

/// Reads a big-endian `usize` from the bottom 8 bytes of a 32-byte ABI word.
#[inline]
fn read_abi_usize(data: &[u8], word_offset: usize) -> Option<usize> {
    let slice = data.get(word_offset..word_offset.checked_add(32)?)?;
    if slice[..24].iter().any(|&b| b != 0) {
        return None;
    }
    let val = u64::from_be_bytes(slice[24..32].try_into().ok()?);
    usize::try_from(val).ok()
}

/// Reads a positive `u128` from a 32-byte signed ABI word (rejects negative values).
#[inline]
fn read_abi_positive_u128(data: &[u8], word_offset: usize) -> Option<u128> {
    let slice = data.get(word_offset..word_offset.checked_add(32)?)?;
    if slice[0] & 0x80 != 0 {
        return None;
    }
    if slice[..16].iter().any(|&b| b != 0) {
        return None;
    }
    Some(u128::from_be_bytes(slice[16..32].try_into().ok()?))
}

/// Extracts the median observation from Chainlink OCR2 `transmit(bytes32[3], bytes, bytes32[], bytes32[], bytes32)`.
pub fn decode_ocr2_transmit_median(input: &[u8]) -> Option<u128> {
    let params = input.get(4..)?;
    if params.len() < 128 {
        return None;
    }
    let report_off = read_abi_usize(params, 96)?;
    let report_len = read_abi_usize(params, report_off)?;
    if report_len < 96 || report_len > 16_384 {
        return None;
    }
    let report = params.get(report_off.checked_add(32)?..report_off.checked_add(32)?.checked_add(report_len)?)?;
    extract_ocr_report_median(report)
}

/// Extracts the median observation from Chainlink OCR1 `transmit(bytes, bytes32[], bytes32[], bytes32)`.
pub fn decode_ocr1_transmit_median(input: &[u8]) -> Option<u128> {
    let params = input.get(4..)?;
    if params.len() < 32 {
        return None;
    }
    let report_off = read_abi_usize(params, 0)?;
    let report_len = read_abi_usize(params, report_off)?;
    if report_len < 96 || report_len > 16_384 {
        return None;
    }
    let report = params.get(report_off.checked_add(32)?..report_off.checked_add(32)?.checked_add(report_len)?)?;
    extract_ocr_report_median(report)
}

fn extract_ocr_report_median(report: &[u8]) -> Option<u128> {
    let obs_off = read_abi_usize(report, 32)?;
    let obs_len = read_abi_usize(report, obs_off)?;
    if obs_len == 0 || obs_len > 64 {
        return None;
    }
    let median_idx = obs_len / 2;
    let word_pos = obs_off.checked_add(32)?.checked_add(median_idx.checked_mul(32)?)?;
    let val = read_abi_positive_u128(report, word_pos)?;
    if val == 0 {
        return None;
    }
    Some(val)
}

fn decode_chronicle_poke_value(input: &[u8]) -> Option<u128> {
    let params = input.get(4..)?;
    if params.len() < 32 {
        return None;
    }
    let val = read_abi_positive_u128(params, 0)?;
    (val > 0).then_some(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_u256_word(buf: &mut Vec<u8>, v: u128) {
        buf.extend_from_slice(&[0u8; 16]);
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn build_mock_ocr2_transmit(observations: &[u128]) -> Vec<u8> {
        let mut report = Vec::new();
        push_u256_word(&mut report, 0x11223344);
        push_u256_word(&mut report, 0x60);
        push_u256_word(&mut report, 1_000_000_000);
        push_u256_word(&mut report, observations.len() as u128);
        for &obs in observations {
            push_u256_word(&mut report, obs);
        }

        let mut cd = Vec::new();
        cd.extend_from_slice(&SEL_CHAINLINK_OCR2_TRANSMIT);
        push_u256_word(&mut cd, 1);
        push_u256_word(&mut cd, 2);
        push_u256_word(&mut cd, 3);
        let report_off = 7 * 32u128;
        push_u256_word(&mut cd, report_off);
        push_u256_word(&mut cd, report_off + 32 + report.len() as u128);
        push_u256_word(&mut cd, report_off + 64 + report.len() as u128);
        push_u256_word(&mut cd, 0);
        push_u256_word(&mut cd, report.len() as u128);
        cd.extend_from_slice(&report);
        push_u256_word(&mut cd, 0);
        push_u256_word(&mut cd, 0);
        cd
    }

    fn build_mock_forward(target: Address, inner: &[u8]) -> Vec<u8> {
        let mut cd = Vec::new();
        cd.extend_from_slice(&SEL_CHAINLINK_FORWARD);
        cd.extend_from_slice(&[0u8; 12]);
        cd.extend_from_slice(target.as_slice());
        push_u256_word(&mut cd, 64); // offset to bytes
        push_u256_word(&mut cd, inner.len() as u128);
        cd.extend_from_slice(inner);
        while (cd.len() - 4) % 32 != 0 {
            cd.push(0);
        }
        cd
    }

    #[test]
    fn ocr2_transmit_decodes_exact_median_and_delta_bps() {
        let mut watcher = OracleWatcher::mainnet_default();
        let eth_agg = address!("37bC7498f4FF12C19678ee8fE19d713b87F6a9e6");
        watcher.update_cached_price(eth_agg, 3000_0000_0000);

        let obs = [2840_0000_0000u128, 2845_0000_0000, 2850_0000_0000, 2855_0000_0000, 2860_0000_0000];
        let cd = build_mock_ocr2_transmit(&obs);
        let upd = watcher.inspect_pending_tx(B256::repeat_byte(0xAA), eth_agg, &cd).expect("must decode OCR2 transmit");
        assert_eq!(upd.protocol, OracleProtocol::ChainlinkOcr2);
        assert_eq!(upd.asset, TOKEN_WETH);
        assert_eq!(upd.new_answer, 2850_0000_0000);
        assert_eq!(upd.price_delta_bps, -500);
    }

    #[test]
    fn svr_dual_aggregator_registry_forwarder_and_mev_share_hints_decode() {
        let mut watcher = OracleWatcher::mainnet_default();
        // Verify all key SVR feeds are registered by default.
        assert!(watcher.is_tracked_oracle(SVR_FEED_WETH_USD));
        assert!(watcher.is_tracked_oracle(SVR_FEED_CBBTC_TBTC_USD));
        assert!(watcher.is_tracked_oracle(SVR_FEED_LINK_USD));
        assert!(watcher.is_tracked_oracle(SVR_FEED_AAVE_USD));

        // Verify version() == 6 detection.
        let mut v6 = [0u8; 32];
        v6[31] = 6;
        assert!(is_svr_dual_aggregator_version(&v6));
        v6[31] = 4;
        assert!(!is_svr_dual_aggregator_version(&v6));

        // Bind a primary SVR aggregator behind WETH SVR proxy and test Forwarder-wrapped transmit.
        let primary_svr = address!("9999999999999999999999999999999999999991");
        let secondary_svr = address!("9999999999999999999999999999999999999992");
        assert!(watcher.bind_svr_aggregators(SVR_FEED_WETH_USD, primary_svr, secondary_svr));
        watcher.update_cached_price(SVR_FEED_WETH_USD, 3000_0000_0000);

        let inner = build_mock_ocr2_transmit(&[2700_0000_0000, 2700_0000_0000, 2700_0000_0000]);
        let fwd_cd = build_mock_forward(primary_svr, &inner);
        let forwarder_addr = address!("7777777777777777777777777777777777777777");
        let upd = watcher.inspect_pending_tx(B256::repeat_byte(0xBB), forwarder_addr, &fwd_cd).expect("must unwrap SVR forward");
        assert_eq!(upd.protocol, OracleProtocol::ChainlinkSvr);
        assert_eq!(upd.asset, TOKEN_WETH);
        assert_eq!(upd.new_answer, 2700_0000_0000);
        assert_eq!(upd.price_delta_bps, -1000);

        // Test MEV-Share AnswerUpdated log hint on LINK SVR feed.
        watcher.update_cached_price(SVR_FEED_LINK_USD, 20_0000_0000);
        let mut ans_word = [0u8; 32];
        ans_word[16..32].copy_from_slice(&18_0000_0000u128.to_be_bytes());
        let mev_upd = watcher
            .inspect_mev_share_event(B256::repeat_byte(0xCC), SVR_FEED_LINK_USD, &[TOPIC_ANSWER_UPDATED, B256::from(ans_word)], &[])
            .expect("must decode MEV-Share AnswerUpdated hint");
        assert_eq!(mev_upd.protocol, OracleProtocol::ChainlinkSvr);
        assert_eq!(mev_upd.asset, TOKEN_LINK);
        assert_eq!(mev_upd.new_answer, 18_0000_0000);
        assert_eq!(mev_upd.price_delta_bps, -1000);

        // Test MEV-Share NewTransmission log hint on AAVE SVR feed.
        watcher.update_cached_price(SVR_FEED_AAVE_USD, 200_0000_0000);
        let mut nt_data = vec![0u8; 64];
        nt_data[16..32].copy_from_slice(&190_0000_0000u128.to_be_bytes());
        let nt_upd = watcher
            .inspect_mev_share_event(B256::repeat_byte(0xDD), SVR_FEED_AAVE_USD, &[TOPIC_NEW_TRANSMISSION], &nt_data)
            .expect("must decode MEV-Share NewTransmission hint");
        assert_eq!(nt_upd.protocol, OracleProtocol::ChainlinkSvr);
        assert_eq!(nt_upd.asset, TOKEN_AAVE);
        assert_eq!(nt_upd.new_answer, 190_0000_0000);
        assert_eq!(nt_upd.price_delta_bps, -500);
    }

    #[test]
    fn non_oracle_tx_returns_none_fast() {
        let watcher = OracleWatcher::mainnet_default();
        let random_addr = address!("1111111111111111111111111111111111111111");
        assert!(watcher.inspect_pending_tx(B256::ZERO, random_addr, &[0xa9, 0x05, 0x9c, 0xbb]).is_none());
        let eth_agg = address!("37bC7498f4FF12C19678ee8fE19d713b87F6a9e6");
        assert!(watcher.inspect_pending_tx(B256::ZERO, eth_agg, &[0xa9, 0x05, 0x9c, 0xbb]).is_none());
    }
}
