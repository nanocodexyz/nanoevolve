//! Cross-chain HyperCore <-> Ethereum Mainnet CEX-DEX & bridge arbitrage engine.
//! Zero-allocation hot path, DST-verified, live shadow scanner.
pub mod types;
pub mod planner;
pub mod dst;
pub mod shadow;
