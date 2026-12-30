//! USDT-RGB swaps, by how they settle.
//!
//! - [`htlc`]: Boltz submarine and reverse swaps between USDT-RGB on L1 and
//!   BTC over Lightning. The on-chain leg is a time-locked HTLC that carries an
//!   RGB allocation, so it can be claimed or refunded.
//! - [`onchain`]: BTC <-> USDT-RGB, both on L1, in one transaction the maker and
//!   the taker build together. No HTLC, no timelock, no refund.
//!
//! The HTLC types are also re-exported here, their path before the split.

pub mod htlc;
pub mod onchain;

pub use htlc::*;
