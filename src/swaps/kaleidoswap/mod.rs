//! KaleidoSwap — the high-level surface.
//!
//! One verb per step — `quote`, `start`, `resume` — over the routes the maker
//! serves on Boltz `/v2`: Lightning to on-chain BTC or L-BTC (reverse) and
//! on-chain BTC or L-BTC to Lightning (submarine). The protocol a quote rides
//! on is reported, never chosen by the caller. The engine below stays public;
//! this layer holds no key material of its own: keys come from the injected
//! [`SwapSigner`], and every byte a swap needs to finish or unwind after a
//! restart goes through the injected [`SwapStore`] before the irreversible

//! step it precedes.

//!

//! The maker and the chain steps sit behind two seams, [`MakerApi`] and

//! [`SwapFlows`], so the phase machine is tested without a network and every

//! binding inherits the same one.

mod asset;
mod client;
mod errors;
mod flows;
mod options;
mod pricing;
mod quote;
mod record;
mod signer;
mod store;
mod swap;
#[cfg(test)]
mod tests;

pub use crate::swaps::signing::MusigSession;
pub use secp256k1_musig::musig;

pub use asset::*;
pub use client::*;
pub use errors::*;
pub use flows::*;
pub use options::*;
pub use pricing::*;
pub use quote::*;
pub use record::*;
pub use signer::*;
pub use store::*;
pub use swap::*;
