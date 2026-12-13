//! Mempool oracle transaction decoder and price-update watcher.
//!
//! Detects pending Chainlink OCR2/OCR1 `transmit`, Pyth `updatePriceFeeds`, and Chronicle
//! `poke` transactions BEFORE block inclusion so the liquidation engine can build atomic
//! `[oracle_tx, flash_liquidate_tx]` backrun bundles in the exact block a borrower crosses HF < 1.0.
//!
//! Hot-path `inspect_pending_tx` performs ZERO heap allocations on non-matching transactions.

use alloy_primitives::{Address, B256, address};

/// Maximum tracked oracle feed contracts (fixed-capacity TigerStyle bound).
pub const MAX_ORACLE_FEEDS: usize = 64;

/// Chainlink OCR2 `transmit(bytes32[3],bytes,bytes32[],bytes32[],bytes32)` selector.
pub const SEL_CHAINLINK_OCR2_TRANSMIT: [u8; 4] = [0xc9, 0x80, 0x75, 0x39];
/// Chainlink OCR1 `transmit(bytes,bytes32[],bytes32[],bytes32)` selector.
pub const SEL_CHAINLINK_OCR1_TRANSMIT: [u8; 4] = [0x87, 0xa2, 0x57, 0xc7];
/// Pyth `updatePriceFeeds(bytes[])` selector.
pub const SEL_PYTH_UPDATE_PRICE_FEEDS: [u8; 4] = [0xef, 0x9e, 0x5e, 0x28];
/// Pyth `updatePriceFeedsIfNecessary(bytes[],bytes32[],uint64[])` selector.
pub const SEL_PYTH_UPDATE_IF_NECESSARY: [u8; 4] = [0x28, 0x36, 0xa3, 0xc6];
/// Chronicle `poke(ValAgeSig[])` / Scribe `poke_optimized_7136211(uint256,uint256)` selector.
pub const SEL_CHRONICLE_POKE_OPT: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
/// Chronicle standard `poke` selector `poke((uint256,uint256,uint8,bytes32,bytes32)[])`.
pub const SEL_CHRONICLE_POKE: [u8; 4] = [0xa8, 0x3f, 0x33, 0xd0];

/// Pyth mainnet contract address.
pub const PYTH_MAINNET: Address = address!("4305FB66699C3B2702D4d05CF36551390A4c69C6");

// Canonical Ethereum mainnet tokens for oracle feed mapping.
pub const TOKEN_WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
pub const TOKEN_WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
pub const TOKEN_CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
pub const TOKEN_WSTETH: Address = address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0");
pub const TOKEN_RETH: Address = address!("ae78736Cd615f374D3085123A210448E74Fc6393");
pub const TOKEN_WEETH: Address = address!("Cd5fE23C85820F7B72D0926FC9b05b43E359b7ee");
pub const TOKEN_USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
pub const TOKEN_USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
pub const TOKEN_DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
pub const TOKEN_USDE: Address = address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3");
pub const TOKEN_SUSDE: Address = address!("9D39A5DE30e57443BfF2A8307A4256c8797A3497");
pub const TOKEN_LINK: Address = address!("514910771AF9Ca656af840dff83E8264EcF986CA");
pub const TOKEN_AAVE: Address = address!("7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9");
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

/// Supported on-chain oracle protocol families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleProtocol {
    ChainlinkOcr2,
    ChainlinkOcr1,
    Pyth,
    Chronicle,
}

/// One registered price feed monitored in the mempool.
#[derive(Clone, Copy, Debug)]
pub struct OracleFeed {
    pub protocol: OracleProtocol,
    /// Contract address receiving `transmit` / `poke` / `updatePriceFeeds`.
    pub aggregator: Address,
    /// Optional proxy address (e.g., EACAggregatorProxy) for downstream lookups.
    pub proxy: Address,
    /// Underlying collateral or debt token priced by this feed.
    pub asset: Address,
    /// Price decimals (typically 8 for USD feeds, 18 for ETH-denominated feeds).
    pub decimals: u8,
    /// Last known on-chain answer (scaled by `10^decimals`).
    pub last_answer: u128,
}

impl Default for OracleFeed {
    fn default() -> Self {
        Self { protocol: OracleProtocol::ChainlinkOcr2, aggregator: Address::ZERO, proxy: Address::ZERO, asset: Address::ZERO, decimals: 8, last_answer: 0 }
    }
}

/// Decoded pending oracle price update extracted from a mempool transaction.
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

/// Fixed-capacity mempool oracle watcher. Zero heap allocations on the hot path.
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
                asset: Address::ZERO,
                decimals: 8,
                last_answer: 0,
            }; MAX_ORACLE_FEEDS],
            count: 0,
        }
    }

    /// Seeded with major Ethereum mainnet Chainlink OCR2/V3 aggregators, proxies, and Pyth.
    pub fn mainnet_default() -> Self {
        let mut w = Self::empty();
        // Both proxy and underlying OCR2 OffchainAggregator addresses are registered so pending
        // transmit() txs targeting the aggregator match immediately.
        let seeds: &[(OracleProtocol, Address, Address, Address, u8)] = &[
            // ETH / USD (OCR2 aggregator + proxy)
            (
                OracleProtocol::ChainlinkOcr2,
                address!("37bC7498f4FF12C19678ee8fE19d713b87F6a9e6"),
                address!("5f4eC3Df9cbd43714FE2740f5E3616155c5b8419"),
                TOKEN_WETH,
                8,
            ),
            // BTC / USD (prices WBTC & cbBTC in Aave/Morpho/Comet)
            (
                OracleProtocol::ChainlinkOcr2,
                address!("Ae74faA92cB67A95ebCAB07358bC222e33A34dA7"),
                address!("F4030086522a5bEEa4988F8cA5B36dbC97BeE88c"),
                TOKEN_WBTC,
                8,
            ),
            // WBTC / BTC
            (
                OracleProtocol::ChainlinkOcr2,
                address!("5e14275b5608568f0A0a7717A384D1b26d958432"),
                address!("fdFD9C85aD200c506Cf9e21F1FD8dd01932FBB23"),
                TOKEN_WBTC,
                8,
            ),
            // cbBTC / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("2665701293fCbEB223D11A08D826563EDcCE423A"),
                address!("2665701293fCbEB223D11A08D826563EDcCE423A"),
                TOKEN_CBBTC,
                8,
            ),
            // stETH / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf"),
                address!("CfE54B5cD566aB89272946F602D76Ea879CAb4a8"),
                TOKEN_WSTETH,
                8,
            ),
            // stETH / ETH
            (
                OracleProtocol::ChainlinkOcr2,
                address!("716BB759A5f6faCdfF9190197799F0996D569037"),
                address!("86392dC19c0b719886221c78AB11eb8Cf5c52812"),
                TOKEN_WSTETH,
                18,
            ),
            // rETH / ETH
            (
                OracleProtocol::ChainlinkOcr2,
                address!("536218f9E9Eb48863970252233c8F271f554C2d0"),
                address!("536218f9E9Eb48863970252233c8F271f554C2d0"),
                TOKEN_RETH,
                18,
            ),
            // weETH / ETH
            (
                OracleProtocol::ChainlinkOcr2,
                address!("5c9C449BbC9a6075A2c061dF312a35fd1E05fF22"),
                address!("5c9C449BbC9a6075A2c061dF312a35fd1E05fF22"),
                TOKEN_WEETH,
                18,
            ),
            // USDC / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("789190466E21a8b78b8027866CBBDc151542A26C"),
                address!("8fFfFfd4AfB6115b954Bd326cbe7B4BA576818f6"),
                TOKEN_USDC,
                8,
            ),
            // USDT / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("a9F30e6ED4098e9439B2ac8aEA2d3fc26BcEbb45"),
                address!("3E7d1eAB13ad0104d2750B8863b489D65364e32D"),
                TOKEN_USDT,
                8,
            ),
            // DAI / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("773616E4d11A78F511299002da57A0a94577F1f4"),
                address!("Aed0c38402a5d19df6E4c03F4E2DceD6e29c1ee9"),
                TOKEN_DAI,
                8,
            ),
            // USDe / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("a569d910839Ae8865Da8F8e70FfFb0cBA869F961"),
                address!("a569d910839Ae8865Da8F8e70FfFb0cBA869F961"),
                TOKEN_USDE,
                8,
            ),
            // LINK / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("7E860098F58bBFC8648a4311b374B1D669a2bc6B"),
                address!("2c1d072e956AFFC0D435Cb7AC38EF18d24d9127c"),
                TOKEN_LINK,
                8,
            ),
            // AAVE / USD
            (
                OracleProtocol::ChainlinkOcr2,
                address!("e3f0DEDe4B499c07e12475087AB2a084b5793c10"),
                address!("547a514d5e3769680Ce22B2361c10Ea13619e8a9"),
                TOKEN_AAVE,
                8,
            ),
            // Pyth mainnet router
            (OracleProtocol::Pyth, PYTH_MAINNET, PYTH_MAINNET, Address::ZERO, 8),
        ];
        for &(protocol, aggregator, proxy, asset, decimals) in seeds {
            let _ = w.register_feed(OracleFeed { protocol, aggregator, proxy, asset, decimals, last_answer: 0 });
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
            if self.feeds[i].aggregator == feed.aggregator {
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

    /// Updates cached `last_answer` for a feed matching `addr` (either aggregator or proxy).
    pub fn update_cached_price(&mut self, addr: Address, answer: u128) {
        for i in 0..self.count {
            if self.feeds[i].aggregator == addr || self.feeds[i].proxy == addr {
                self.feeds[i].last_answer = answer;
            }
        }
    }

    /// Fast O(1)-ish check whether `to` is any tracked oracle aggregator.
    #[inline]
    pub fn is_tracked_oracle(&self, to: Address) -> bool {
        if to == Address::ZERO {
            return false;
        }
        for i in 0..self.count {
            if self.feeds[i].aggregator == to || self.feeds[i].proxy == to {
                return true;
            }
        }
        false
    }

    /// Inspects a pending mempool transaction for an oracle price update.
    /// Zero heap allocations. Returns `Some(OracleUpdate)` if `to` is a tracked feed
    /// (or any OCR2 `transmit` targeting a registered feed) and the calldata decodes cleanly.
    pub fn inspect_pending_tx(&self, tx_hash: B256, to: Address, input: &[u8]) -> Option<OracleUpdate> {
        if input.len() < 4 || to == Address::ZERO {
            return None;
        }
        let sel: [u8; 4] = [input[0], input[1], input[2], input[3]];

        // Fast selector gate before scanning feed table.
        let is_ocr2 = sel == SEL_CHAINLINK_OCR2_TRANSMIT;
        let is_ocr1 = sel == SEL_CHAINLINK_OCR1_TRANSMIT;
        let is_pyth = sel == SEL_PYTH_UPDATE_PRICE_FEEDS || sel == SEL_PYTH_UPDATE_IF_NECESSARY;
        let is_chronicle = sel == SEL_CHRONICLE_POKE || sel == SEL_CHRONICLE_POKE_OPT;
        if !(is_ocr2 || is_ocr1 || is_pyth || is_chronicle) {
            return None;
        }

        let feed = self.find_feed(to)?;
        let new_answer = if is_ocr2 {
            decode_ocr2_transmit_median(input)?
        } else if is_ocr1 {
            decode_ocr1_transmit_median(input)?
        } else if is_chronicle {
            decode_chronicle_poke_value(input).unwrap_or(0)
        } else {
            // Pyth VAA payloads carry signed Wormhole updates; return 0 so caller simulates
            // the pending tx directly on evm2 to read updated prices.
            0
        };

        let delta_bps = if feed.last_answer > 0 && new_answer > 0 {
            let diff = new_answer as i128 - feed.last_answer as i128;
            ((diff * 10_000) / (feed.last_answer as i128)) as i64
        } else {
            0
        };

        Some(OracleUpdate {
            protocol: if is_ocr2 {
                OracleProtocol::ChainlinkOcr2
            } else if is_ocr1 {
                OracleProtocol::ChainlinkOcr1
            } else if is_pyth {
                OracleProtocol::Pyth
            } else {
                OracleProtocol::Chronicle
            },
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

    #[inline]
    fn find_feed(&self, to: Address) -> Option<&OracleFeed> {
        for i in 0..self.count {
            if self.feeds[i].aggregator == to || self.feeds[i].proxy == to {
                return Some(&self.feeds[i]);
            }
        }
        None
    }
}

/// Reads a big-endian `usize` from the bottom 8 bytes of a 32-byte ABI word.
#[inline]
fn read_abi_usize(data: &[u8], word_offset: usize) -> Option<usize> {
    let slice = data.get(word_offset..word_offset.checked_add(32)?)?;
    // Top 24 bytes must be zero for valid ABI offsets/lengths.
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
    // Sign bit set => negative int192/int256, invalid positive price.
    if slice[0] & 0x80 != 0 {
        return None;
    }
    if slice[..16].iter().any(|&b| b != 0) {
        return None;
    }
    Some(u128::from_be_bytes(slice[16..32].try_into().ok()?))
}

/// Extracts the median observation from Chainlink OCR2 `transmit(bytes32[3], bytes, bytes32[], bytes32[], bytes32)`.
///
/// ABI layout after 4-byte selector:
/// - `[0..96]`: `bytes32[3] reportContext`
/// - `[96..128]`: offset to `bytes report`
/// Inside `report` (Chainlink OCR2Aggregator ABI):
/// `abi.encode(bytes32 rawObservers, int192[] observations, int192 juelsPerFeeCoin)`
/// - `report[0..32]`: `rawObservers` (first 4 bytes timestamp, etc.)
/// - `report[32..64]`: offset to `int192[] observations` (typically `0x60`)
/// - `report[obs_off..obs_off+32]`: `obs_len` (1..=31)
/// - `report[obs_off+32..]`: sorted `int192` observations; median is at index `obs_len / 2`.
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
/// ABI layout after 4-byte selector: `[0..32]` is offset to `bytes _report`.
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

/// Decodes the median observation from a Chainlink OCR1/OCR2 report payload.
fn extract_ocr_report_median(report: &[u8]) -> Option<u128> {
    // Standard Chainlink OffchainAggregator / OCR2Aggregator report:
    // word 0: bytes32 rawReportContext / rawObservers
    // word 1: offset to int192[] observations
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

/// Decodes the updated price from Chronicle `poke_optimized_7136211(uint256 valAge, ...)`
/// where `val` occupies the upper 128 bits or lower 128 bits of the first word.
fn decode_chronicle_poke_value(input: &[u8]) -> Option<u128> {
    let params = input.get(4..)?;
    if params.len() < 32 {
        return None;
    }
    // In Chronicle Scribe optimized poke, word 0 packs (uint128 val, uint32 age) or plain uint256 val.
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
        // Build inner report: (bytes32 rawObservers, int192[] observations, int192 juelsPerFeeCoin)
        let mut report = Vec::new();
        push_u256_word(&mut report, 0x11223344); // word 0: rawObservers
        push_u256_word(&mut report, 0x60); // word 1: offset to observations
        push_u256_word(&mut report, 1_000_000_000); // word 2: juelsPerFeeCoin
        push_u256_word(&mut report, observations.len() as u128);
        for &obs in observations {
            push_u256_word(&mut report, obs);
        }

        // Build outer transmit(bytes32[3], bytes, bytes32[], bytes32[], bytes32)
        let mut cd = Vec::new();
        cd.extend_from_slice(&SEL_CHAINLINK_OCR2_TRANSMIT);
        // bytes32[3] reportContext
        push_u256_word(&mut cd, 1);
        push_u256_word(&mut cd, 2);
        push_u256_word(&mut cd, 3);
        // offset to report = 7 * 32 = 224 (3 context + 1 report_off + 1 rs_off + 1 ss_off + 1 rawVs)
        let report_off = 7 * 32u128;
        push_u256_word(&mut cd, report_off);
        push_u256_word(&mut cd, report_off + 32 + report.len() as u128); // rs
        push_u256_word(&mut cd, report_off + 64 + report.len() as u128); // ss
        push_u256_word(&mut cd, 0); // rawVs
        push_u256_word(&mut cd, report.len() as u128);
        cd.extend_from_slice(&report);
        // empty rs, ss
        push_u256_word(&mut cd, 0);
        push_u256_word(&mut cd, 0);
        cd
    }

    #[test]
    fn ocr2_transmit_decodes_exact_median_and_delta_bps() {
        let mut watcher = OracleWatcher::mainnet_default();
        let eth_agg = address!("37bC7498f4FF12C19678ee8fE19d713b87F6a9e6");
        watcher.update_cached_price(eth_agg, 3000_0000_0000); // $3000.00 (8 dec)

        // 5 sorted observations dropping ~5% to $2850.00
        let obs = [2840_0000_0000u128, 2845_0000_0000, 2850_0000_0000, 2855_0000_0000, 2860_0000_0000];
        let cd = build_mock_ocr2_transmit(&obs);
        let upd = watcher.inspect_pending_tx(B256::repeat_byte(0xAA), eth_agg, &cd).expect("must decode OCR2 transmit");
        assert_eq!(upd.protocol, OracleProtocol::ChainlinkOcr2);
        assert_eq!(upd.asset, TOKEN_WETH);
        assert_eq!(upd.new_answer, 2850_0000_0000);
        assert_eq!(upd.price_delta_bps, -500);
    }

    #[test]
    fn non_oracle_tx_returns_none_fast() {
        let watcher = OracleWatcher::mainnet_default();
        let random_addr = address!("1111111111111111111111111111111111111111");
        assert!(watcher.inspect_pending_tx(B256::ZERO, random_addr, &[0xa9, 0x05, 0x9c, 0xbb]).is_none());
        // Wrong selector on real aggregator also rejected.
        let eth_agg = address!("37bC7498f4FF12C19678ee8fE19d713b87F6a9e6");
        assert!(watcher.inspect_pending_tx(B256::ZERO, eth_agg, &[0xa9, 0x05, 0x9c, 0xbb]).is_none());
    }
}
