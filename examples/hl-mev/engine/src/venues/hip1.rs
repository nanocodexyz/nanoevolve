//! HIP-1: Native Spot Token Registry, HyperEVM ERC-20 <-> HyperCore System-Address Bridge
//! (0x2000...{tokenIndex} and 0x2222...2222 for HYPE), and Dutch auction gas tracking.
//! Strictly zero-allocation fixed-capacity structures (TigerStyle).

use crate::limits::{MAX_HIP1_TOKENS, addrs};
use alloy_primitives::{Address, U256};

/// ERC-20 transfer(address,uint256) selector: 0xa9059cbb.
const ERC20_TRANSFER_SELECTOR: [u8; 4] = [0xa9, 0x05, 0x9c, 0xbb];
/// CoreWriter v1 version byte.
const CORE_WRITER_V1: u8 = 0x01;
/// CoreWriter v1 action ID 6: SpotSend.
const ACTION_SPOT_SEND: u32 = 6;
/// Native HYPE HIP-1 token index on mainnet.
pub const HYPE_TOKEN_INDEX: u32 = 150;

/// Single HIP-1 native spot token entry linked to its HyperEVM ERC-20 and bridge system address.
#[derive(Clone, Copy, Debug)]
pub struct Hip1Token {
    pub token_index: u32,
    pub symbol: [u8; 12],
    pub symbol_len: u8,
    pub sz_decimals: u8,
    pub wei_decimals: u8,
    /// EVM decimals = wei_decimals + evm_extra_wei_decimals (may be negative, e.g. USDC: 8 + (-2) = 6).
    pub evm_extra_wei_decimals: i8,
    pub evm_contract: Address,
    pub system_address: Address,
    pub spot_pair_index: u32,
    pub is_canonical: bool,
}

impl Default for Hip1Token {
    fn default() -> Self {
        Self {
            token_index: 0,
            symbol: [0u8; 12],
            symbol_len: 0,
            sz_decimals: 0,
            wei_decimals: 8,
            evm_extra_wei_decimals: 0,
            evm_contract: Address::ZERO,
            system_address: Address::ZERO,
            spot_pair_index: 0,
            is_canonical: false,
        }
    }
}

impl Hip1Token {
    pub fn symbol_str(&self) -> &str {
        let len = (self.symbol_len as usize).min(self.symbol.len());
        core::str::from_utf8(&self.symbol[..len]).unwrap_or("?")
    }

    pub fn evm_decimals(&self) -> u8 {
        let d = self.wei_decimals as i16 + self.evm_extra_wei_decimals as i16;
        assert!((0..=30).contains(&d), "invalid HIP-1 evm_decimals: {d}");
        d as u8
    }
}

/// Fixed-capacity HIP-1 token registry. Zero heap allocations.
#[derive(Clone, Copy, Debug)]
pub struct Hip1Registry {
    pub count: usize,
    pub tokens: [Hip1Token; MAX_HIP1_TOKENS],
}

impl Default for Hip1Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Hip1Registry {
    pub const fn new() -> Self {
        Self {
            count: 0,
            tokens: [Hip1Token {
                token_index: 0,
                symbol: [0u8; 12],
                symbol_len: 0,
                sz_decimals: 0,
                wei_decimals: 8,
                evm_extra_wei_decimals: 0,
                evm_contract: Address::ZERO,
                system_address: Address::ZERO,
                spot_pair_index: 0,
                is_canonical: false,
            }; MAX_HIP1_TOKENS],
        }
    }

    /// Seed canonical mainnet HIP-1 bridge mappings (USDC, PURR, HYPE, UBTC, UETH, USDT0).
    pub fn with_mainnet_defaults() -> Self {
        let mut reg = Self::new();
        reg.register(0, b"USDC", 8, 8, -2, addrs::USDC, 0, true);
        reg.register(1, b"PURR", 0, 5, 13, alloy_primitives::address!("0x9b498c3c8a0b8cd8ba1d9851d40d186f1872b44e"), 0, true);
        reg.register(HYPE_TOKEN_INDEX, b"HYPE", 2, 8, 10, addrs::WHYPE, 107, true);
        reg.register(197, b"UBTC", 5, 10, -2, addrs::UBTC, 142, true);
        reg.register(221, b"UETH", 4, 9, 9, addrs::UETH, 151, true);
        reg.register(268, b"USDT0", 2, 8, -2, addrs::USDT0, 166, true);
        reg
    }

    pub fn register(
        &mut self,
        token_index: u32,
        symbol: &[u8],
        sz_decimals: u8,
        wei_decimals: u8,
        evm_extra_wei_decimals: i8,
        evm_contract: Address,
        spot_pair_index: u32,
        is_canonical: bool,
    ) -> usize {
        assert!(self.count <= MAX_HIP1_TOKENS);
        let evm_dec = wei_decimals as i16 + evm_extra_wei_decimals as i16;
        assert!((0..=30).contains(&evm_dec), "HIP-1 decimal overflow: {evm_dec}");

        for i in 0..self.count {
            if self.tokens[i].token_index == token_index {
                self.tokens[i] = build_token(
                    token_index, symbol, sz_decimals, wei_decimals,
                    evm_extra_wei_decimals, evm_contract, spot_pair_index, is_canonical,
                );
                return i;
            }
        }
        assert!(self.count < MAX_HIP1_TOKENS, "HIP-1 registry full");
        let idx = self.count;
        self.tokens[idx] = build_token(
            token_index, symbol, sz_decimals, wei_decimals,
            evm_extra_wei_decimals, evm_contract, spot_pair_index, is_canonical,
        );
        self.count += 1;
        idx
    }

    #[inline]
    pub fn find_by_index(&self, token_index: u32) -> Option<&Hip1Token> {
        assert!(self.count <= MAX_HIP1_TOKENS);
        for i in 0..self.count {
            if self.tokens[i].token_index == token_index {
                return Some(&self.tokens[i]);
            }
        }
        None
    }

    #[inline]
    pub fn find_by_evm_contract(&self, evm_contract: Address) -> Option<&Hip1Token> {
        assert!(self.count <= MAX_HIP1_TOKENS);
        if evm_contract == Address::ZERO {
            return None;
        }
        for i in 0..self.count {
            if self.tokens[i].evm_contract == evm_contract {
                return Some(&self.tokens[i]);
            }
        }
        None
    }

    #[inline]
    pub fn find_by_system_address(&self, sys_addr: Address) -> Option<&Hip1Token> {
        assert!(self.count <= MAX_HIP1_TOKENS);
        for i in 0..self.count {
            if self.tokens[i].system_address == sys_addr {
                return Some(&self.tokens[i]);
            }
        }
        None
    }
}

fn build_token(
    token_index: u32,
    symbol: &[u8],
    sz_decimals: u8,
    wei_decimals: u8,
    evm_extra_wei_decimals: i8,
    evm_contract: Address,
    spot_pair_index: u32,
    is_canonical: bool,
) -> Hip1Token {
    let mut sym = [0u8; 12];
    let len = symbol.len().min(12);
    sym[..len].copy_from_slice(&symbol[..len]);
    Hip1Token {
        token_index,
        symbol: sym,
        symbol_len: len as u8,
        sz_decimals,
        wei_decimals,
        evm_extra_wei_decimals,
        evm_contract,
        system_address: hip1_system_address(token_index),
        spot_pair_index,
        is_canonical,
    }
}

/// Deterministic HyperCore HIP-1 bridge system address:
/// - Native HYPE (token_index == 150) uses 0x2222222222222222222222222222222222222222.
/// - All other HIP-1 tokens use 0x20000000000000000000000000000000{token_index:08x}.
#[inline]
pub fn hip1_system_address(token_index: u32) -> Address {
    if token_index == HYPE_TOKEN_INDEX {
        return addrs::HYPE_SYSTEM_ADDR;
    }
    let mut bytes = [0u8; 20];
    bytes[0] = 0x20;
    bytes[16..20].copy_from_slice(&token_index.to_be_bytes());
    Address::from(bytes)
}

/// Verify an address is a valid HyperCore HIP-1 system bridge address.
#[inline]
pub fn is_hip1_system_address(addr: Address) -> bool {
    if addr == addrs::HYPE_SYSTEM_ADDR {
        return true;
    }
    let b = addr.as_slice();
    if b[0] != 0x20 {
        return false;
    }
    for &x in &b[1..16] {
        if x != 0 {
            return false;
        }
    }
    true
}

/// Extract token_index from a 0x2000...{token_index} or 0x2222...2222 system address.
#[inline]
pub fn token_index_from_system_address(addr: Address) -> Option<u32> {
    if addr == addrs::HYPE_SYSTEM_ADDR {
        return Some(HYPE_TOKEN_INDEX);
    }
    if !is_hip1_system_address(addr) {
        return None;
    }
    let b = addr.as_slice();
    Some(u32::from_be_bytes([b[16], b[17], b[18], b[19]]))
}

/// Convert HyperEVM ERC-20 raw units to HyperCore spot wei (u64), respecting evm_extra_wei_decimals.
#[inline]
pub fn evm_to_core_wei(evm_amount: U256, evm_extra_wei_decimals: i8) -> u64 {
    assert!((-18..=18).contains(&evm_extra_wei_decimals), "extra decimals out of range");
    let scaled = if evm_extra_wei_decimals > 0 {
        let div = U256::from(10u64).pow(U256::from(evm_extra_wei_decimals as u64));
        evm_amount / div
    } else if evm_extra_wei_decimals < 0 {
        let mul = U256::from(10u64).pow(U256::from((-evm_extra_wei_decimals) as u64));
        evm_amount.saturating_mul(mul)
    } else {
        evm_amount
    };
    scaled.min(U256::from(u64::MAX)).to::<u64>()
}

/// Convert HyperCore spot wei (u64) to HyperEVM ERC-20 raw units (U256).
#[inline]
pub fn core_to_evm_wei(core_wei: u64, evm_extra_wei_decimals: i8) -> U256 {
    assert!((-18..=18).contains(&evm_extra_wei_decimals), "extra decimals out of range");
    let base = U256::from(core_wei);
    if evm_extra_wei_decimals > 0 {
        let mul = U256::from(10u64).pow(U256::from(evm_extra_wei_decimals as u64));
        base.saturating_mul(mul)
    } else if evm_extra_wei_decimals < 0 {
        let div = U256::from(10u64).pow(U256::from((-evm_extra_wei_decimals) as u64));
        base / div
    } else {
        base
    }
}

/// Encode ERC-20 transfer(system_address, evm_amount) to bridge HyperEVM -> HyperCore.
/// Zero heap allocations (returns target system address + 68-byte calldata).
#[inline]
pub fn encode_erc20_bridge_to_core(token_index: u32, evm_amount: U256) -> (Address, [u8; 68]) {
    let sys_addr = hip1_system_address(token_index);
    let mut buf = [0u8; 68];
    buf[0..4].copy_from_slice(&ERC20_TRANSFER_SELECTOR);
    buf[16..36].copy_from_slice(sys_addr.as_slice());
    buf[36..68].copy_from_slice(&evm_amount.to_be_bytes::<32>());
    (sys_addr, buf)
}

/// Encode CoreWriter v1 SpotSend action (version=1, actionId=6, ABI(address dest, uint64 token, uint64 wei)).
/// Zero heap allocations (4-byte header + 3 * 32-byte ABI words = 100 bytes).
#[inline]
pub fn encode_corewriter_spot_send(destination: Address, token_index: u64, core_wei: u64) -> [u8; 100] {
    let mut buf = [0u8; 100];
    buf[0] = CORE_WRITER_V1;
    let aid = ACTION_SPOT_SEND.to_be_bytes();
    buf[1] = aid[1];
    buf[2] = aid[2];
    buf[3] = aid[3];
    buf[16..36].copy_from_slice(destination.as_slice());
    buf[60..68].copy_from_slice(&token_index.to_be_bytes());
    buf[92..100].copy_from_slice(&core_wei.to_be_bytes());
    buf
}

/// HIP-1 / HIP-3 Dutch auction gas state (spotDeployState / perpDeployAuctionStatus).
#[derive(Clone, Copy, Debug, Default)]
pub struct DeployAuctionState {
    pub start_time_unix: u64,
    pub duration_secs: u64,
    /// Auction starting gas in 1e-6 HYPE/USDC units.
    pub start_gas_e6: u64,
    /// Latest observed current gas in 1e-6 units.
    pub current_gas_e6: u64,
    /// Ending floor gas in 1e-6 units.
    pub end_gas_e6: u64,
    pub has_end_gas: bool,
}

impl DeployAuctionState {
    /// Whether the Dutch auction window is currently live at now_unix.
    #[inline]
    pub fn is_active(&self, now_unix: u64) -> bool {
        self.duration_secs > 0
            && now_unix >= self.start_time_unix
            && now_unix < self.start_time_unix.saturating_add(self.duration_secs)
    }

    /// Deterministic linear Dutch auction gas projection at now_unix in 1e-6 units.
    #[inline]
    pub fn projected_gas_e6(&self, now_unix: u64) -> u64 {
        if self.duration_secs == 0 || self.start_gas_e6 == 0 {
            return self.current_gas_e6;
        }
        let floor = if self.has_end_gas {
            self.end_gas_e6.min(self.start_gas_e6)
        } else {
            0
        };
        if now_unix <= self.start_time_unix {
            return self.start_gas_e6;
        }
        let elapsed = now_unix - self.start_time_unix;
        if elapsed >= self.duration_secs {
            return floor;
        }
        let drop_total = self.start_gas_e6 - floor;
        let dropped = ((drop_total as u128) * (elapsed as u128) / (self.duration_secs as u128)) as u64;
        self.start_gas_e6.saturating_sub(dropped).max(floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_address_derivation_and_roundtrip() {
        let purr_sys = hip1_system_address(1);
        assert_eq!(purr_sys, alloy_primitives::address!("0x2000000000000000000000000000000000000001"));
        assert!(is_hip1_system_address(purr_sys));
        assert_eq!(token_index_from_system_address(purr_sys), Some(1));

        let hype_sys = hip1_system_address(HYPE_TOKEN_INDEX);
        assert_eq!(hype_sys, addrs::HYPE_SYSTEM_ADDR);
        assert!(is_hip1_system_address(hype_sys));
        assert_eq!(token_index_from_system_address(hype_sys), Some(HYPE_TOKEN_INDEX));

        let ubtc_sys = hip1_system_address(197);
        assert_eq!(ubtc_sys, alloy_primitives::address!("0x20000000000000000000000000000000000000c5"));
        assert_eq!(token_index_from_system_address(ubtc_sys), Some(197));

        assert!(!is_hip1_system_address(addrs::USDC));
        assert_eq!(token_index_from_system_address(addrs::USDC), None);
    }

    #[test]
    fn decimal_conversion_usdc_and_purr() {
        let core_usdc = evm_to_core_wei(U256::from(1_000_000u64), -2);
        assert_eq!(core_usdc, 100_000_000u64);
        assert_eq!(core_to_evm_wei(core_usdc, -2), U256::from(1_000_000u64));

        let one_e18 = U256::from(1_000_000_000_000_000_000u128);
        let core_purr = evm_to_core_wei(one_e18, 13);
        assert_eq!(core_purr, 100_000u64);
        assert_eq!(core_to_evm_wei(core_purr, 13), one_e18);
    }

    #[test]
    fn bridge_and_corewriter_encoding() {
        let (sys, cd) = encode_erc20_bridge_to_core(1, U256::from(42u64));
        assert_eq!(sys, hip1_system_address(1));
        assert_eq!(&cd[0..4], &[0xa9, 0x05, 0x9c, 0xbb]);
        assert_eq!(&cd[16..36], sys.as_slice());
        assert_eq!(cd[67], 42);

        let cw = encode_corewriter_spot_send(addrs::WHYPE, 150, 1_000_000_000);
        assert_eq!(cw[0], 1);
        assert_eq!(&cw[1..4], &[0, 0, 6]);
        assert_eq!(&cw[16..36], addrs::WHYPE.as_slice());
        assert_eq!(u64::from_be_bytes(cw[60..68].try_into().unwrap()), 150);
        assert_eq!(u64::from_be_bytes(cw[92..100].try_into().unwrap()), 1_000_000_000);
    }

    #[test]
    fn dutch_auction_monotonic_decay() {
        let a = DeployAuctionState {
            start_time_unix: 1000,
            duration_secs: 1000,
            start_gas_e6: 1_000_000_000,
            current_gas_e6: 750_000_000,
            end_gas_e6: 200_000_000,
            has_end_gas: true,
        };
        assert!(a.is_active(1500));
        assert!(!a.is_active(2000));
        assert_eq!(a.projected_gas_e6(1000), 1_000_000_000);
        assert_eq!(a.projected_gas_e6(1500), 600_000_000);
        assert_eq!(a.projected_gas_e6(2000), 200_000_000);
        assert_eq!(a.projected_gas_e6(3000), 200_000_000);
    }

    #[test]
    fn registry_lookup_and_update() {
        let mut reg = Hip1Registry::with_mainnet_defaults();
        assert!(reg.count >= 6);
        let hype = reg.find_by_evm_contract(addrs::WHYPE).expect("HYPE registered");
        assert_eq!(hype.token_index, HYPE_TOKEN_INDEX);
        assert_eq!(hype.evm_decimals(), 18);
        assert_eq!(hype.system_address, addrs::HYPE_SYSTEM_ADDR);
        let prev = reg.count;
        reg.register(HYPE_TOKEN_INDEX, b"HYPE", 2, 8, 10, addrs::WHYPE, 107, true);
        assert_eq!(reg.count, prev);
    }
}
