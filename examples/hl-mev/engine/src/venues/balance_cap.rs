//! Real ERC-20 token balance caps & stuck/empty pool quarantine registry.
//!
//! Permanently eliminates phantom spread bugs (such as the stuck 0xe4919984... pool
//! reporting virtual liquidity and +315 bps spot dislocation while holding zero real
//! ERC-20 reserves) and slashes flash_shadow's InsufficientProfit revert rate.

use alloy_primitives::{Address, U256};
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

/// Known stuck/empty HyperEVM pool prefixes (e.g. 0xe4919984... phantom +315 bps pool).
/// Any pool matching these prefixes OR observed with zero real ERC-20 output balance
/// is automatically quarantined.
pub const KNOWN_STUCK_POOL_PREFIXES: &[[u8; 4]] = &[
    [0xe4, 0x91, 0x99, 0x84],
];

/// Conservative output safety haircut (99.5%) when capping AMM quotes against real ERC-20 balance.
pub const BALANCE_CAP_SAFETY_BPS: u64 = 9950;

/// Real on-chain ERC-20 balances held by a pool contract plus quarantine metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolBalances {
    pub balance0: U256,
    pub balance1: U256,
    pub block_number: u64,
    pub quarantined: bool,
    pub reason: Option<&'static str>,
}

impl PoolBalances {
    /// Available output token balance for a swap direction (zero_for_one => token1 out).
    #[inline]
    pub fn available_out(&self, zero_for_one: bool) -> U256 {
        if self.quarantined {
            return U256::ZERO;
        }
        let raw = if zero_for_one { self.balance1 } else { self.balance0 };
        // Apply 50 bps safety haircut so rounding/protocol fees never drain the last wei.
        raw.saturating_mul(U256::from(BALANCE_CAP_SAFETY_BPS)) / U256::from(10_000u64)
    }

    /// True if either side has zero real ERC-20 balance or the pool is quarantined.
    #[inline]
    pub fn is_empty_side(&self, zero_for_one: bool) -> bool {
        self.available_out(zero_for_one).is_zero()
    }
}

/// Returns true if an address matches a known stuck/broken HyperEVM pool prefix.
#[inline]
pub fn is_known_stuck_pool(addr: Address) -> bool {
    let bytes = addr.as_slice();
    KNOWN_STUCK_POOL_PREFIXES
        .iter()
        .any(|prefix| bytes.len() >= 4 && &bytes[..4] == prefix)
}

/// Evaluates whether a pool should be quarantined based on its address and live ERC-20 balances.
pub fn evaluate_pool_health(
    addr: Address,
    balance0: U256,
    balance1: U256,
    block_number: u64,
) -> PoolBalances {
    if is_known_stuck_pool(addr) {
        return PoolBalances {
            balance0,
            balance1,
            block_number,
            quarantined: true,
            reason: Some("known_stuck_pool"),
        };
    }
    if balance0.is_zero() && balance1.is_zero() {
        return PoolBalances {
            balance0,
            balance1,
            block_number,
            quarantined: true,
            reason: Some("both_erc20_balances_zero"),
        };
    }
    PoolBalances {
        balance0,
        balance1,
        block_number,
        quarantined: false,
        reason: None,
    }
}

/// Explicit per-session pool balance registry (deterministic for unit tests & live ticks).
#[derive(Clone, Debug, Default)]
pub struct PoolBalanceRegistry {
    entries: HashMap<Address, PoolBalances>,
}

impl PoolBalanceRegistry {
    pub fn new() -> Self {
        Self { entries: HashMap::new() }
    }

    pub fn record(&mut self, addr: Address, balance0: U256, balance1: U256, block_number: u64) -> PoolBalances {
        let entry = evaluate_pool_health(addr, balance0, balance1, block_number);
        self.entries.insert(addr, entry);
        entry
    }

    pub fn quarantine(&mut self, addr: Address, reason: &'static str, block_number: u64) {
        let e = self.entries.entry(addr).or_insert(PoolBalances {
            balance0: U256::ZERO,
            balance1: U256::ZERO,
            block_number,
            quarantined: true,
            reason: Some(reason),
        });
        e.quarantined = true;
        e.reason = Some(reason);
        e.block_number = block_number;
    }

    pub fn get(&self, addr: Address) -> Option<PoolBalances> {
        self.entries.get(&addr).copied()
    }

    pub fn is_quarantined(&self, addr: Address) -> bool {
        is_known_stuck_pool(addr) || self.entries.get(&addr).is_some_and(|b| b.quarantined)
    }

    /// Cap a quoted output amount by the pool's real ERC-20 balance if known.
    /// Returns `None` if the pool is quarantined or its real output balance is zero.
    pub fn cap_output(&self, addr: Address, zero_for_one: bool, quoted_out: U256) -> Option<U256> {
        if is_known_stuck_pool(addr) {
            return None;
        }
        match self.entries.get(&addr) {
            Some(b) => {
                if b.quarantined {
                    return None;
                }
                let avail = b.available_out(zero_for_one);
                if avail.is_zero() {
                    return None;
                }
                Some(quoted_out.min(avail))
            }
            None => Some(quoted_out),
        }
    }

    pub fn quarantined_count(&self) -> usize {
        self.entries.values().filter(|b| b.quarantined).count()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn global_registry() -> &'static RwLock<PoolBalanceRegistry> {
    static REG: OnceLock<RwLock<PoolBalanceRegistry>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(PoolBalanceRegistry::new()))
}

/// Update the process-wide pool balance cache from a live Multicall3 hydration tick.
pub fn record_global_pool_balance(addr: Address, balance0: U256, balance1: U256, block_number: u64) -> PoolBalances {
    if let Ok(mut reg) = global_registry().write() {
        reg.record(addr, balance0, balance1, block_number)
    } else {
        evaluate_pool_health(addr, balance0, balance1, block_number)
    }
}

/// Quarantine a pool globally (e.g. detected stuck/empty or repeated revert during live quotes).
pub fn quarantine_global_pool(addr: Address, reason: &'static str, block_number: u64) {
    if let Ok(mut reg) = global_registry().write() {
        reg.quarantine(addr, reason, block_number);
    }
}

/// Look up cached real ERC-20 balances for a pool.
pub fn get_global_pool_balance(addr: Address) -> Option<PoolBalances> {
    global_registry().read().ok().and_then(|r| r.get(addr))
}

/// Check if a pool is globally quarantined (including known stuck pool prefixes).
pub fn is_global_pool_quarantined(addr: Address) -> bool {
    if is_known_stuck_pool(addr) {
        return true;
    }
    global_registry().read().ok().is_some_and(|r| r.is_quarantined(addr))
}

/// Cap quoted output against the global ERC-20 balance cache.
pub fn cap_output_global(addr: Address, zero_for_one: bool, quoted_out: U256) -> Option<U256> {
    if is_known_stuck_pool(addr) {
        return None;
    }
    match global_registry().read() {
        Ok(reg) => reg.cap_output(addr, zero_for_one, quoted_out),
        Err(_) => Some(quoted_out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    #[test]
    fn stuck_pool_e4919984_is_always_quarantined() {
        let stuck = address!("0xe49199841234567890abcdef1234567890abcdef");
        assert!(is_known_stuck_pool(stuck));
        let mut reg = PoolBalanceRegistry::new();
        let entry = reg.record(stuck, U256::from(1000u64), U256::from(1000u64), 100);
        assert!(entry.quarantined);
        assert_eq!(entry.reason, Some("known_stuck_pool"));
        assert_eq!(reg.cap_output(stuck, true, U256::from(500u64)), None);
    }

    #[test]
    fn real_erc20_balance_caps_output_and_quarantines_empty() {
        let mut reg = PoolBalanceRegistry::new();
        let pool = address!("0x12df9913e9e08453440e3c4b1ae73819160b513e");
        reg.record(pool, U256::from(10_000u64), U256::from(2_000u64), 42);
        // zero_for_one => token1 out, capped at 2000 * 99.5% = 1990
        assert_eq!(reg.cap_output(pool, true, U256::from(5_000u64)), Some(U256::from(1_990u64)));
        assert_eq!(reg.cap_output(pool, true, U256::from(500u64)), Some(U256::from(500u64)));
        // Empty pool gets quarantined automatically
        let empty = address!("0x2222222222222222222222222222222222222222");
        let b = reg.record(empty, U256::ZERO, U256::ZERO, 42);
        assert!(b.quarantined);
        assert_eq!(reg.cap_output(empty, false, U256::from(10u64)), None);
    }
}
