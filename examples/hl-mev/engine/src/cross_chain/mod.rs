//! Cross-chain HyperCore <-> Ethereum Mainnet CEX-DEX & bridge arbitrage engine.
//! Zero-allocation hot path, DST-verified, Multicall3 live shadow scanner, WebSocket L2 stream & EIP-712 coordinator.
pub mod types;
pub mod planner;
pub mod dst;
pub mod shadow;
pub mod hl_exec;
pub mod hl_ws;
pub mod coordinator;
pub mod eth_exec;
pub mod quote;
