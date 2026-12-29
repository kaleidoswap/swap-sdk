//!
//! ### Boltz v2 API
//! ## Estimate fees
//!
//! ### Example
//! ```
//! let client = BoltzApiClient::new(BOLTZ_MAINNET_URL);
//! let pairs = client.get_pairs()?;
//! let btc_pair = pairs.get_btc_pair();
//! let output_amount = 75_000;
//! let base_fees = btc_pair.fees.reverse_base(output_amount)?;
//! let claim_fee = btc_pair.fees.reverse_claim_estimate();
//! println!("CALCULATED FEES: {}", base_fees);

//! println!("ONCHAIN LOCKUP: {}", output_amount - base_fees);

//! println!(

//!     "ONCHAIN RECIEVABLE: {}",

//!     output_amount - base_fees - claim_fee

//! );

use crate::network::{BitcoinChain, Currency, LiquidChain, Network};
use crate::partner::{ApiKey, MakerAttribution, API_KEY_HEADER, ATTRIBUTION_HEADER};
use crate::swaps::corridor;
use crate::swaps::magic_routing::validate_magic_routing_hint;
use crate::swaps::rgb::RgbLock;
use crate::swaps::timeout;
#[cfg(feature = "ws")]
use crate::util::ensure_rustls_crypto_provider;
use crate::util::response_body;
use crate::{error::Error, network::Chain, util::secrets::Preimage};
use crate::{BtcSwapScript, LiquidAssetContext, LiquidSwapScript};
use bitcoin::secp256k1;
use bitcoin::{
    hashes::{hash160, sha256},
    hex::DisplayHex,
    PublicKey,
};
use lightning_invoice::Bolt11Invoice;
use reqwest::header::HeaderValue;
use reqwest::Method;
use secp256k1_musig::musig;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::str::FromStr;
use std::time::Duration;

mod checks;
mod corridor_routes;
#[cfg(test)]
mod maker_tests;
mod pair_cards;
mod quote;
mod redact;
mod rgb_routes;
mod swap_auth;
mod transport;

use checks::*;
use pair_cards::*;
pub use quote::*;
pub(crate) use swap_auth::*;
pub(crate) use transport::*;

pub const BOLTZ_TESTNET_URL_V2: &str = "https://api.testnet.boltz.exchange/v2";
pub const BOLTZ_MAINNET_URL_V2: &str = "https://api.boltz.exchange/v2";
pub const BOLTZ_REGTEST: &str = "http://localhost:9001/v2";
/// The KaleidoSwap maker — the SDK's [`Network::Signet`] default. It settles on
/// Mutinynet, so pair it with [`BitcoinChain::BitcoinSignet`] chain access
/// rather than testnet3.
///
/// [`BitcoinChain::BitcoinSignet`]: BitcoinChain::BitcoinSignet
pub const KALEIDOSWAP_SIGNET_URL_V2: &str = "https://maker.signet.kaleidoswap.com/v2";

/// Maker JSON can include transaction hex and RGB consignments, so its bound
/// is intentionally larger than the LNURL bound while remaining finite.
const MAKER_RESPONSE_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// The deadline of a maker request, body included, when the caller sets none.
/// Creating a swap can take the maker longer than a plain read.
pub const DEFAULT_MAKER_TIMEOUT: Duration = Duration::from_secs(60);

/// Header carrying the per-swap taker credential the KaleidoSwap maker issues
/// as `swapAuth` on a create response.
///
/// See [`CreateChainResponse::swap_auth`] for what the credential is and
/// [`BoltzApiClientV2::accept_quote`] for re-quote authorization; cooperative refunds also require it.
pub const SWAP_AUTH_HEADER: &str = "X-Swap-Auth";

#[cfg(feature = "ws")]
pub use crate::swaps::status_stream::{BoltzWsApi, BoltzWsConfig};
use reqwest::RequestBuilder;
#[cfg(feature = "ws")]
pub use tokio_tungstenite_wasm;
#[cfg(feature = "ws")]
use tokio_tungstenite_wasm::{connect, connect_with_protocols, WebSocketStream};

#[derive(Serialize, Deserialize, Debug)]
pub struct HeightResponse {
    #[serde(rename = "BTC")]
    pub btc: u32,
    #[serde(rename = "L-BTC")]
    pub lbtc: u32,
}

/// Various limits of swap parameters
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PairLimits {
    /// Maximum swap amount
    pub maximal: u64,
    /// Minimum swap amount
    pub minimal: u64,
    /// Maximum amount allowed for zero-conf
    pub maximal_zero_conf: u64,
}

impl PairLimits {
    /// Check whether the output amount intended is within the Limits
    pub fn within(&self, output_amount: u64) -> Result<(), Error> {
        check_limits_within(self.maximal, self.minimal, output_amount)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubmarinePairLimits {
    /// Maximum swap amount
    pub maximal: u64,
    /// Minimum swap amount
    pub minimal: u64,
    /// Maximum amount allowed for zero-conf
    pub maximal_zero_conf: u64,
    /// Minimum batch swap amount
    pub minimal_batched: Option<u64>,
}

impl SubmarinePairLimits {
    /// Check whether the output amount intended is within the Limits
    pub fn within(&self, output_amount: u64) -> Result<(), Error> {
        let minimal = self.minimal_batched.unwrap_or(self.minimal);
        check_limits_within(self.maximal, minimal, output_amount)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReverseLimits {
    /// Maximum swap amount
    pub maximal: u64,
    /// Minimum swap amount
    pub minimal: u64,
}

impl ReverseLimits {
    /// Check whether the output amount intended is within the Limits
    pub fn within(&self, output_amount: u64) -> Result<(), Error> {
        check_limits_within(self.maximal, self.minimal, output_amount)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PairMinerFees {
    pub lockup: u64,
    pub claim: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChainMinerFees {
    pub server: u64,
    pub user: PairMinerFees,
}

/// The partner fee's part of a service fee `total` charged on `amount`, given
/// the card's `partnerPercentage`.
///
/// The maker charges the partner fee as `floor(amount × partner%)`, on top of
/// its own fee; this computes the same floor in integer basis points and never
/// returns more than `total`, so `total − partner` is the maker's own part. A
/// missing, non-finite or non-positive percentage is no partner fee.
pub fn partner_fee_part(total: u64, amount: u64, partner_percentage: Option<f64>) -> u64 {
    let Some(percent) = partner_percentage.filter(|p| p.is_finite() && *p > 0.0) else {
        return 0;
    };
    // Percent to hundredths of a basis point, so 0.1 % is 1 000 exactly
    // instead of 999.999… as a float.
    let scaled = (percent * 10_000.0).round();
    if scaled >= 1_000_000.0 {
        return total;
    }
    let part = (amount as u128 * scaled as u128) / 1_000_000;
    (part.min(total as u128)) as u64
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChainFees {
    /// The service fee in percent, including the partner fee when there is
    /// one.
    pub percentage: f64,
    pub miner_fees: ChainMinerFees,
    /// The partner fee's part of `percentage`, when the request carried a
    /// partner `kld_` key whose partner sets one. `percentage` already
    /// includes it, so amounts computed from `percentage` alone are right;
    /// this is only the line to show. `None` when the maker sent none, which
    /// is every anonymous caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partner_percentage: Option<f64>,
}

impl ChainFees {
    pub fn total(&self, amount_sat: u64) -> u64 {
        self.boltz(amount_sat)
            .saturating_add(self.claim_estimate())
            .saturating_add(self.lockup())
            .saturating_add(self.server())
    }

    pub fn boltz(&self, amount_sat: u64) -> u64 {
        ((self.percentage / 100.0) * amount_sat as f64).ceil() as u64
    }

    /// The partner fee's part of [`Self::boltz`], for display: see
    /// [`partner_fee_part`].
    pub fn partner(&self, amount_sat: u64) -> u64 {
        partner_fee_part(self.boltz(amount_sat), amount_sat, self.partner_percentage)
    }

    pub fn claim_estimate(&self) -> u64 {
        self.miner_fees.user.claim
    }

    pub fn lockup(&self) -> u64 {
        self.miner_fees.user.lockup
    }

    pub fn server(&self) -> u64 {
        self.miner_fees.server
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReverseFees {
    /// The service fee in percent, including the partner fee when there is
    /// one.
    pub percentage: f64,
    pub miner_fees: PairMinerFees,
    /// The partner fee's part of `percentage`, when the request carried a
    /// partner `kld_` key whose partner sets one. `percentage` already
    /// includes it, so amounts computed from `percentage` alone are right;
    /// this is only the line to show. `None` when the maker sent none, which
    /// is every anonymous caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partner_percentage: Option<f64>,
}

impl ReverseFees {
    pub fn total(&self, invoice_amount_sat: u64) -> u64 {
        self.boltz(invoice_amount_sat)
            .saturating_add(self.claim_estimate())
            .saturating_add(self.lockup())
    }

    pub fn boltz(&self, invoice_amount_sat: u64) -> u64 {
        ((self.percentage / 100.0) * invoice_amount_sat as f64).ceil() as u64
    }

    /// The partner fee's part of [`Self::boltz`], for display: see
    /// [`partner_fee_part`].
    pub fn partner(&self, invoice_amount_sat: u64) -> u64 {
        partner_fee_part(
            self.boltz(invoice_amount_sat),
            invoice_amount_sat,
            self.partner_percentage,
        )
    }

    pub fn claim_estimate(&self) -> u64 {
        self.miner_fees.claim
    }

    pub fn lockup(&self) -> u64 {
        self.miner_fees.lockup
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubmarineFees {
    /// The percentage of the "send amount" that is charged by Boltz as "Boltz Fee".
    pub percentage: f64,
    /// The network fees charged for locking up and claiming funds onchain. These values are absolute, denominated in 10 ** -8 of the quote asset.
    pub miner_fees: u64,
    /// The partner fee's part of `percentage`, when the request carried a
    /// partner `kld_` key whose partner sets one. `percentage` already
    /// includes it, so amounts computed from `percentage` alone are right;
    /// this is only the line to show. `None` when the maker sent none, which
    /// is every anonymous caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partner_percentage: Option<f64>,
    /// What the maker charges in place of `partner_percentage` when this swap
    /// pays the invoice of a reverse swap created on the same maker with the
    /// same key: the partner fee is charged once for the two. The swap then
    /// costs `percentage - partner_percentage + hop_partner_percentage`. `None`
    /// when the maker publishes no such rate, and both swaps charge the fee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop_partner_percentage: Option<f64>,
}

impl SubmarineFees {
    pub fn total(&self, invoice_amount_sat: u64) -> u64 {
        self.boltz(invoice_amount_sat) + self.network()
    }

    pub fn boltz(&self, invoice_amount_sat: u64) -> u64 {
        ((self.percentage / 100.0) * invoice_amount_sat as f64).ceil() as u64
    }

    /// The partner fee's part of [`Self::boltz`], for display: see
    /// [`partner_fee_part`].
    pub fn partner(&self, invoice_amount_sat: u64) -> u64 {
        partner_fee_part(
            self.boltz(invoice_amount_sat),
            invoice_amount_sat,
            self.partner_percentage,
        )
    }

    pub fn network(&self) -> u64 {
        self.miner_fees
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChainPair {
    /// Pair hash, representing an id for an asset-pair swap
    pub hash: String,
    /// The exchange rate of the pair
    pub rate: f64,
    /// The swap limits
    pub limits: PairLimits,
    /// Total fees required for the swap
    pub fees: ChainFees,
    /// Asset locked on the input side when it is a Liquid asset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_asset_id: Option<String>,
    /// Asset paid on the output side when it is a Liquid asset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_asset_id: Option<String>,
    /// Elements policy asset used for transaction fees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_asset_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReversePair {
    /// Pair hash, representing an id for an asset-pair swap
    pub hash: String,
    /// The exchange rate of the pair
    pub rate: f64,
    /// The swap limits
    pub limits: ReverseLimits,
    /// Total fees required for the swap
    pub fees: ReverseFees,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_asset_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubmarinePair {
    /// Pair hash, representing an id for an asset-pair swap
    pub hash: String,
    /// The exchange rate of the pair
    pub rate: f64,
    /// The swap limits
    pub limits: SubmarinePairLimits,
    /// Total fees required for the swap
    pub fees: SubmarineFees,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_asset_id: Option<String>,
}

/// `from` currency → `to` currency → pair, exactly as the server sends it.
///
/// A map rather than one field per currency. With named fields, serde drops
/// any currency the struct has no field for — silently, since there is no
/// error to raise for an unknown key — so a route the server publishes never
/// reaches the caller and the map simply comes back shorter. `ARKD` submarine
/// pairs disappeared that way. A map also means a new venue is a server-side
/// change alone, where a field per currency made it an SDK release.
///
/// A currency the server does not serve is absent, which is what an empty
/// lookup already meant; `{}` deserializes to an empty map, so the tolerance
/// the old `default` attributes provided is inherent here.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GetSubmarinePairsResponse {
    pub pairs: HashMap<String, HashMap<String, SubmarinePair>>,
}

impl GetSubmarinePairsResponse {
    /// The pair for one `from`/`to` currency pair, if the server serves it.
    ///
    /// The general lookup the named accessors below are shorthand for. Use it
    /// for currencies that have no named accessor.
    pub fn get(&self, from: &str, to: &str) -> Option<&SubmarinePair> {
        self.pairs.get(from)?.get(to)
    }

    /// Get the BtcBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_btc_to_btc_pair(&self) -> Option<SubmarinePair> {
        self.get("BTC", "BTC").cloned()
    }

    /// Get the BtcLBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_btc_to_lbtc_pair(&self) -> Option<SubmarinePair> {
        self.get("BTC", "L-BTC").cloned()
    }

    /// Get the LBtcBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_lbtc_to_btc_pair(&self) -> Option<SubmarinePair> {
        self.get("L-BTC", "BTC").cloned()
    }

    /// Get the LBtcLBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_lbtc_to_lbtc_pair(&self) -> Option<SubmarinePair> {
        self.get("L-BTC", "L-BTC").cloned()
    }

    /// Get the L-USDT to BTC pair data from the response.
    pub fn get_lusdt_to_btc_pair(&self) -> Option<SubmarinePair> {
        self.get("L-USDT", "BTC").cloned()
    }

    /// Get the USDT-RGB to BTC (Lightning) pair. Its limits are in the RGB
    /// contract's units.
    pub fn get_usdt_rgb_to_btc_pair(&self) -> Option<SubmarinePair> {
        self.get("USDT-RGB", "BTC").cloned()
    }

    /// The Liquid assets the selected public pair card advertises.
    ///
    /// This is the maker's claim, not a trust anchor: resolve the trusted
    /// context with [`LiquidAssetContext::trusted_lusdt`], pass this to its
    /// `cross_check_pair_card`, and validate the create response against the
    /// trusted context.
    pub fn expected_liquid_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        match (from, to) {
            (Currency::LUsdt, Currency::Btc) => self
                .get("L-USDT", "BTC")
                .ok_or_else(|| Error::Protocol("L-USDT/BTC submarine pair missing".to_string()))
                .and_then(|pair| {
                    require_pair_asset_context(
                        pair.from_asset_id.as_deref(),
                        pair.fee_asset_id.as_deref(),
                        "L-USDT/BTC submarine pair",
                    )
                    .map(Some)
                }),
            (Currency::LUsdt, _) | (_, Currency::LUsdt) => Err(Error::Protocol(
                "Unsupported L-USDT submarine pair".to_string(),
            )),
            _ => Ok(None),
        }
    }
}

/// `from` currency → `to` currency → pair. See [`GetSubmarinePairsResponse`]
/// for why this is a map.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GetReversePairsResponse {
    pub pairs: HashMap<String, HashMap<String, ReversePair>>,
}

impl GetReversePairsResponse {
    /// The pair behind `pair_hash` in this response snapshot, or `None` when
    /// no hash was pinned. Errors when the snapshot carries a different hash.
    pub fn accepted(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<&ReversePair>, Error> {
        accepted_pair(
            self.get(from, to),
            |p| p.hash.as_str(),
            pair_hash,
            "reverse",
        )
    }
}

impl GetChainPairsResponse {
    /// See [`GetReversePairsResponse::accepted`].
    pub fn accepted(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<&ChainPair>, Error> {
        accepted_pair(self.get(from, to), |p| p.hash.as_str(), pair_hash, "chain")
    }
}

impl GetSubmarinePairsResponse {
    /// See [`GetReversePairsResponse::accepted`].
    pub fn accepted(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<&SubmarinePair>, Error> {
        accepted_pair(
            self.get(from, to),
            |p| p.hash.as_str(),
            pair_hash,
            "submarine",
        )
    }
}

impl GetReversePairsResponse {
    /// The pair for one `from`/`to` currency pair, if the server serves it.
    ///
    /// The general lookup the named accessors below are shorthand for. Use it
    /// for currencies that have no named accessor.
    pub fn get(&self, from: &str, to: &str) -> Option<&ReversePair> {
        self.pairs.get(from)?.get(to)
    }

    /// Get the BtcBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_btc_to_btc_pair(&self) -> Option<ReversePair> {
        self.get("BTC", "BTC").cloned()
    }

    /// Get the BtcLBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_btc_to_lbtc_pair(&self) -> Option<ReversePair> {
        self.get("BTC", "L-BTC").cloned()
    }

    /// Get the BTC to L-USDT pair data from the response.
    pub fn get_btc_to_lusdt_pair(&self) -> Option<ReversePair> {
        self.get("BTC", "L-USDT").cloned()
    }

    /// Get the BTC (Lightning) to USDT-RGB pair. Its rate and fees are in the
    /// RGB contract's units.
    pub fn get_btc_to_usdt_rgb_pair(&self) -> Option<ReversePair> {
        self.get("BTC", "USDT-RGB").cloned()
    }

    /// The Liquid assets the selected public pair card advertises.
    ///
    /// This is the maker's claim, not a trust anchor: resolve the trusted
    /// context with [`LiquidAssetContext::trusted_lusdt`], pass this to its
    /// `cross_check_pair_card`, and validate the create response against the
    /// trusted context.
    pub fn expected_liquid_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        match (from, to) {
            (Currency::Btc, Currency::LUsdt) => self
                .get("BTC", "L-USDT")
                .ok_or_else(|| Error::Protocol("BTC/L-USDT reverse pair missing".to_string()))
                .and_then(|pair| {
                    require_pair_asset_context(
                        pair.to_asset_id.as_deref(),
                        pair.fee_asset_id.as_deref(),
                        "BTC/L-USDT reverse pair",
                    )
                    .map(Some)
                }),
            (Currency::LUsdt, _) | (_, Currency::LUsdt) => Err(Error::Protocol(
                "Unsupported L-USDT reverse pair".to_string(),
            )),
            _ => Ok(None),
        }
    }
}

/// `from` currency → `to` currency → pair. See [`GetSubmarinePairsResponse`]
/// for why this is a map.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GetChainPairsResponse {
    pub pairs: HashMap<String, HashMap<String, ChainPair>>,
}

impl GetChainPairsResponse {
    /// The pair for one `from`/`to` currency pair, if the server serves it.
    ///
    /// The general lookup the named accessors below are shorthand for. Use it
    /// for currencies that have no named accessor.
    pub fn get(&self, from: &str, to: &str) -> Option<&ChainPair> {
        self.pairs.get(from)?.get(to)
    }

    /// Get the BtcLBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_btc_to_lbtc_pair(&self) -> Option<ChainPair> {
        self.get("BTC", "L-BTC").cloned()
    }

    /// Get the LBtcBtc Pair data from the response.
    /// Returns None if not found.
    pub fn get_lbtc_to_btc_pair(&self) -> Option<ChainPair> {
        self.get("L-BTC", "BTC").cloned()
    }

    /// Get the BTC to L-USDT atomic pair data from the response.
    pub fn get_btc_to_lusdt_pair(&self) -> Option<ChainPair> {
        self.get("BTC", "L-USDT").cloned()
    }

    /// Get the L-BTC to L-USDT pair data from the response.
    pub fn get_lbtc_to_lusdt_pair(&self) -> Option<ChainPair> {
        self.get("L-BTC", "L-USDT").cloned()
    }

    /// Get the L-USDT to L-BTC pair data from the response.
    pub fn get_lusdt_to_lbtc_pair(&self) -> Option<ChainPair> {
        self.get("L-USDT", "L-BTC").cloned()
    }

    /// The Liquid assets the selected public pair card advertises for the
    /// L-USDT side of the swap: `toAssetId` for `BTC -> L-USDT` and
    /// `L-BTC -> L-USDT`, `fromAssetId` for `L-USDT -> L-BTC`.
    ///
    /// This is the maker's claim, not a trust anchor: resolve the trusted
    /// context with [`LiquidAssetContext::trusted_lusdt`], pass this to its
    /// `cross_check_pair_card`, and validate the create response against the
    /// trusted context.
    pub fn expected_liquid_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let lusdt_asset_id = |pair: &ChainPair| match (from, to) {
            (Currency::LUsdt, _) => pair.from_asset_id.clone(),
            _ => pair.to_asset_id.clone(),
        };
        match (from, to) {
            (Currency::Btc | Currency::LBtc, Currency::LUsdt)
            | (Currency::LUsdt, Currency::LBtc) => {
                let name = format!("{from}/{to} chain pair");
                let pair = self
                    .get(&from.to_string(), &to.to_string())
                    .ok_or_else(|| Error::Protocol(format!("{name} missing")))?;
                require_pair_asset_context(
                    lusdt_asset_id(pair).as_deref(),
                    pair.fee_asset_id.as_deref(),
                    &name,
                )
                .map(Some)
            }
            (Currency::LUsdt, _) | (_, Currency::LUsdt) => {
                Err(Error::Protocol("Unsupported L-USDT chain pair".to_string()))
            }
            _ => Ok(None),
        }
    }
}

/// Reference Documnetation: <https://api.boltz.exchange/swagger>
#[derive(Debug, Clone)]
pub struct BoltzApiClientV2 {
    base_url: String,
    parsed_base_url: reqwest::Url,
    http_client: reqwest::Client,
    timeout: Duration,
    /// The partner organization this client attributes its swaps to, when one
    /// was configured through [`KaleidoMakerClient`]. `None` for every generic
    /// constructor here — the Boltz-compatible client attributes nothing.
    ///
    /// [`KaleidoMakerClient`]: crate::partner::KaleidoMakerClient
    attribution: Option<Attribution>,
    /// The last [`ATTRIBUTION_HEADER`] value a successful maker response
    /// carried. Shared by clones of this client: they are one client.
    last_attribution: std::sync::Arc<std::sync::Mutex<Option<MakerAttribution>>>,
    /// Complete pair cards previously returned to this client. Create helpers
    /// use these immutable snapshots rather than fetching replacement cards.
    retained_pair_cards: std::sync::Arc<std::sync::Mutex<RetainedPairCards>>,
}

/// How a client names its partner organization to the maker.
#[derive(Debug, Clone)]
enum Attribution {
    /// The partner's `kld_` key, on every request to the maker.
    ApiKey(ApiKey),
}

impl BoltzApiClientV2 {
    /// Build a client for a secure maker endpoint.
    ///
    /// Maker traffic may carry per-swap authorization, so the endpoint must
    /// use HTTPS. Plain HTTP is accepted only for a literal loopback host used
    /// by local development and regtest harnesses. URL userinfo is never
    /// accepted because it creates an implicit `Authorization` header.
    ///
    /// `timeout` bounds each request, body included; `None` is
    /// [`DEFAULT_MAKER_TIMEOUT`].
    pub fn new(base_url: String, timeout: Option<Duration>) -> Result<Self, Error> {
        let (base_url, parsed_base_url) = Self::validate_maker_url(base_url)?;
        Ok(Self {
            base_url,
            parsed_base_url,
            http_client: Self::default_http_client(),
            timeout: timeout.unwrap_or(DEFAULT_MAKER_TIMEOUT),
            attribution: None,
            last_attribution: Default::default(),
            retained_pair_cards: Default::default(),
        })
    }

    /// Send a request to the maker and read its answer in full.
    ///
    /// Native: reqwest sends it. The client from [`Self::default_http_client`]
    /// follows no redirects, and a caller-supplied one ([`Self::with_client`])
    /// is the caller's own policy, which
    /// [`Self::reject_credential_leaking_redirect`] then reports on.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    async fn send(&self, req_builder: RequestBuilder) -> Result<MakerResponse, Error> {
        MakerResponse::from_reqwest(req_builder.send().await?).await
    }

    /// Send a request to the maker and read its answer in full.
    ///
    /// Browser: reqwest only *builds* the request. Its wasm backend hands
    /// `fetch` a `RequestInit` with no `redirect` set, so the browser follows
    /// every redirect — and `fetch` strips only `Authorization` and the other
    /// CORS non-wildcard headers across an origin hop, not a custom one.
    /// [`SWAP_AUTH_HEADER`] would therefore ride a `302` to whatever host the
    /// `Location` names; that host answers its own CORS preflight, so the
    /// preflight is no barrier either. Reporting the hop afterwards
    /// ([`Self::reject_credential_leaking_redirect`]) cannot undo it, and
    /// cannot even see a detour that ends back at the maker.
    ///
    /// So the fetch is issued here with `redirect: "error"`, which makes the
    /// browser reject the request at the first `3xx` without following it —
    /// the credential never leaves for another host. This applies to every
    /// maker request, not only the credential-bearing ones, matching the
    /// native client: the maker API redirects nowhere, so a redirect is a
    /// fault to surface, not a route to take.
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    async fn send(&self, req_builder: RequestBuilder) -> Result<MakerResponse, Error> {
        use wasm_bindgen::{JsCast, JsValue};
        use wasm_bindgen_futures::JsFuture;

        let request = req_builder.build()?;
        let url = request.url().clone();
        let failure = |cause: JsValue| fetch_failure(&url, cause);
        let (js_request, abort) = browser_fetch_request(&request)?;
        // Aborts the fetch if the deadline passes, and is a no-op once the body
        // is in: the timer and the controller both live to the end of this
        // function.
        let _timer = request.timeout().map(|timeout| {
            let controller = abort.0.clone();
            gloo_timers::callback::Timeout::new(
                timeout.as_millis().min(u32::MAX as u128) as u32,
                move || controller.abort(),
            )
        });
        let global = js_sys::global();
        let fetch = js_sys::Reflect::get(&global, &JsValue::from_str("fetch"))
            .map_err(failure)?
            .dyn_into::<js_sys::Function>()
            .map_err(failure)?;
        let promise = fetch
            .call1(&global, &js_request)
            .map_err(failure)?
            .dyn_into::<js_sys::Promise>()
            .map_err(failure)?;
        let response = JsFuture::from(promise)
            .await
            .map_err(failure)?
            .dyn_into::<web_sys::Response>()
            .map_err(failure)?;
        // `redirect: "error"` makes this unreachable; it stays as the assertion
        // that the policy was in force rather than as a second line of defence.
        if response.redirected() {
            return Err(Error::Protocol(format!(
                "a request to {url} was redirected although redirects are refused"
            )));
        }
        MakerResponse::from_browser(response, url).await
    }

    /// Client pointed at the default **KaleidoSwap maker** for a network.
    ///
    /// Every value this returns is a KaleidoSwap endpoint. A network we run no
    /// maker on is an error, never a third-party fallback: the caller asked for
    /// *our* maker, and quietly handing them somebody else's would put their
    /// swap in front of a counterparty they never chose.
    ///
    /// - `Signet` → the KaleidoSwap maker ([`KALEIDOSWAP_SIGNET_URL_V2`]), which
    ///   settles on Mutinynet. Use [`BitcoinChain::BitcoinSignet`] chain access
    ///   with it; testnet3 endpoints cannot see these transactions.
    /// - `Regtest` → the local regtest harness ([`BOLTZ_REGTEST`]).
    /// - `Testnet` → **errors**: KaleidoSwap runs no testnet3 maker. Our testing
    ///   network is signet — use [`Network::Signet`].
    /// - `Mainnet` → **errors**: no mainnet KaleidoSwap maker is live yet.
    ///
    /// Third-party makers stay reachable, but only by name: pass an explicit
    /// `base_url` to [`BoltzApiClientV2::new`] (e.g. [`BOLTZ_MAINNET_URL_V2`] or
    /// [`BOLTZ_TESTNET_URL_V2`] for Boltz).
    ///
    /// [`BitcoinChain::BitcoinSignet`]: crate::network::BitcoinChain::BitcoinSignet
    pub fn default(network: Network) -> Result<Self, Error> {
        let base_url = match network {
            Network::Mainnet => {
                return Err(Error::Protocol(
                    "no mainnet KaleidoSwap maker yet — pass an explicit base_url \
                     via BoltzApiClientV2::new"
                        .to_string(),
                ))
            }
            Network::Testnet => {
                return Err(Error::Protocol(
                    "no KaleidoSwap testnet3 maker — our maker runs on signet, so use \
                     Network::Signet; for a third-party testnet3 maker pass an explicit \
                     base_url via BoltzApiClientV2::new (e.g. BOLTZ_TESTNET_URL_V2)"
                        .to_string(),
                ))
            }
            Network::Signet => KALEIDOSWAP_SIGNET_URL_V2.to_string(),
            Network::Regtest => BOLTZ_REGTEST.to_string(),
        };
        Self::new(base_url, None)
    }

    /// Client over a caller-supplied `reqwest::Client`, keeping its proxy, TLS
    /// and pool configuration.
    ///
    /// Build it with [`reqwest::redirect::Policy::none`] if it will carry a
    /// `swapAuth`: reqwest forwards custom headers across a cross-origin
    /// redirect, so a redirect-following client can hand [`SWAP_AUTH_HEADER`]
    /// to another host. [`Self::new`] does this for you — see
    /// [`Self::default_http_client`]. In the browser the client's own policy is
    /// moot: reqwest only builds the request there, and [`Self::send`] issues
    /// the fetch with `redirect: "error"` regardless of the client passed in.
    pub fn with_client(
        base_url: String,
        http_client: reqwest::Client,
        timeout: Option<Duration>,
    ) -> Result<Self, Error> {
        let (base_url, parsed_base_url) = Self::validate_maker_url(base_url)?;
        Ok(Self {
            base_url,
            parsed_base_url,
            http_client,
            timeout: timeout.unwrap_or(DEFAULT_MAKER_TIMEOUT),
            attribution: None,
            last_attribution: Default::default(),
            retained_pair_cards: Default::default(),
        })
    }

    /// Bind a partner key to this client.
    ///
    /// Crate-private: a key may only be paired with a URL [`KaleidoMakerClient`]
    /// has already vetted, which is what makes "this client sends the key" and
    /// "this client is allowed to" the same statement.
    ///
    /// [`KaleidoMakerClient`]: crate::partner::KaleidoMakerClient
    pub(crate) fn with_api_key(mut self, api_key: ApiKey) -> Self {
        self.attribution = Some(Attribution::ApiKey(api_key));
        self
    }

    /// The partner key this client carries, if any. The key's
    /// secret is not reachable through it — see [`ApiKey`].
    pub fn api_key(&self) -> Option<&ApiKey> {
        match &self.attribution {
            Some(Attribution::ApiKey(api_key)) => Some(api_key),
            None => None,
        }
    }

    /// What the maker last answered in [`ATTRIBUTION_HEADER`], on any
    /// successful response that carried it: a rate card, a quote or a create.
    ///
    /// For a client with a partner key, [`MakerAttribution::ApiKey`] means the
    /// maker priced (or stored) the request for that partner, and
    /// [`MakerAttribution::Unattributed`] means it did not recognise the key —
    /// unknown, revoked, or for the other environment — and answered with the
    /// public price and no attribution. That is not an error, so an app with a
    /// rotated key keeps working; check this value to notice it. `None` until a
    /// response carried the header: a maker that predates it, or a browser
    /// whose maker edge does not expose it.
    ///
    /// Shared by clones of this client; with concurrent requests it is
    /// whichever answer arrived last.
    pub fn last_attribution(&self) -> Option<MakerAttribution> {
        self.last_attribution
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns the WebSocket URL for the Boltz server.
    ///
    /// The partner key is not carried on it. `/v2/ws` publishes swap
    /// status for ids the subscriber already holds and creates nothing, so there
    /// is nothing on it to attribute — and the WebSocket client this SDK uses
    /// sends no custom headers on the handshake in the browser regardless.
    /// The `/v2` base URL this client was built with.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn get_ws_url(&self) -> String {
        let mut ws_url = self.parsed_base_url.clone();
        let scheme = if ws_url.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        ws_url.set_scheme(scheme).expect("validated HTTP(S) URL");
        ws_url
            .path_segments_mut()
            .expect("maker URL has an authority")
            .pop_if_empty()
            .push("ws");
        ws_url.to_string()
    }

    /// Returns the web socket connection to the boltz server
    #[cfg(feature = "ws")]
    pub async fn connect_ws(&self) -> Result<WebSocketStream, Error> {
        ensure_rustls_crypto_provider();
        Ok(connect(self.get_ws_url()).await?)
    }

    /// Same as `connect_ws` but with protocols
    #[cfg(feature = "ws")]
    pub async fn connect_ws_with_protocols(
        &self,
        protocols: &[&str],
    ) -> Result<WebSocketStream, Error> {
        ensure_rustls_crypto_provider();
        Ok(connect_with_protocols(self.get_ws_url(), protocols).await?)
    }

    #[cfg(feature = "ws")]
    pub fn ws(&self, config: BoltzWsConfig) -> BoltzWsApi {
        BoltzWsApi::new(self.get_ws_url(), config)
    }

    pub(crate) async fn get_json<T: DeserializeOwned>(&self, end_point: &str) -> Result<T, Error> {
        let response = self.get_response(end_point).await?;
        Self::parse_json_response(response)
    }

    pub(crate) async fn post_json<T: DeserializeOwned>(
        &self,
        end_point: &str,
        data: impl Serialize,
    ) -> Result<T, Error> {
        self.post_json_with_swap_auth(end_point, data, None).await
    }

    fn parse_json_response<T: DeserializeOwned>(response: MakerResponse) -> Result<T, Error> {
        let status = response.status();
        Self::json_from_body(status, response.into_text())
    }

    /// How many bytes of body key names [`Self::describe_parse_error`] will
    /// list. A create response carries about a dozen short field names; a
    /// server sending more than this is one we do not recognise, and the error
    /// should stay a log line rather than become a payload.
    const PARSE_ERROR_KEY_BUDGET: usize = 200;

    /// What replaces a value the body owned.
    const REDACTED: &'static str = "<redacted>";

    /// Make a PATCH request. Returns the Response
    async fn patch(&self, end_point: &str, data: impl Serialize) -> Result<Value, Error> {
        let url = format!("{}/{}", self.base_url, end_point);

        self.request(Method::PATCH, url, data).await
    }

    pub async fn get_fee_estimation(&self) -> Result<GetFeeEstimationResponse, Error> {
        self.get_json("chain/fees").await
    }

    pub async fn get_height(&self) -> Result<HeightResponse, Error> {
        self.get_json("chain/heights").await
    }

    pub async fn get_submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
        let pairs = self.get_json("swap/submarine").await?;
        self.retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remember_submarine(&pairs)?;
        Ok(pairs)
    }

    pub async fn get_reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
        let pairs = self.get_json("swap/reverse").await?;
        self.retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remember_reverse(&pairs)?;
        Ok(pairs)
    }

    pub async fn get_chain_pairs(&self) -> Result<GetChainPairsResponse, Error> {
        let pairs = self.get_json("swap/chain").await?;
        self.retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remember_chain(&pairs)?;
        Ok(pairs)
    }

    pub async fn post_swap_req(
        &self,
        swap_request: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error> {
        let data = serde_json::to_value(swap_request)?;
        self.post_json("swap/submarine", data).await
    }

    pub async fn post_reverse_req(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error> {
        self.post_json("swap/reverse", req).await
    }

    pub async fn post_chain_req(
        &self,
        req: CreateChainRequest,
    ) -> Result<CreateChainResponse, Error> {
        self.post_json("swap/chain", req).await
    }

    pub async fn get_submarine_claim_tx_details(
        &self,
        id: &String,
    ) -> Result<SubmarineClaimTxResponse, Error> {
        let endpoint = format!("swap/submarine/{id}/claim");
        self.get_json(&endpoint).await
    }

    pub async fn get_chain_claim_tx_details(
        &self,
        id: &String,
    ) -> Result<Option<ChainClaimTxResponse>, Error> {
        let endpoint = format!("swap/chain/{id}/claim");
        let res = self.get(&endpoint).await?;

        match serde_json::from_str(&res) {
            Ok(response) => Ok(response),
            Err(e) => {
                let error: ErrorResponse = serde_json::from_str(&res)?;
                if error.error == "server claim succeeded already" {
                    Ok(None)
                } else {
                    Err(Error::JSON(e))
                }
            }
        }
    }

    pub async fn post_submarine_claim_tx_details(
        &self,
        id: &String,
        pub_nonce: musig::PublicNonce,
        partial_sig: musig::PartialSignature,
    ) -> Result<Value, Error> {
        let data = json!(
            {
                "pubNonce": pub_nonce.serialize().to_lower_hex_string(),
                "partialSignature": partial_sig.serialize().to_lower_hex_string()
            }
        );
        let endpoint = format!("swap/submarine/{id}/claim");
        self.post_json(&endpoint, data).await
    }

    pub async fn post_chain_claim_tx_details(
        &self,
        id: &String,
        preimage: &Preimage,
        signature: Option<(musig::PartialSignature, musig::PublicNonce)>,
        to_sign: ToSign,
    ) -> Result<PartialSig, Error> {
        let data = match signature {
            Some((partial_sig, pub_nonce)) => json!(
                {
                "preimage": preimage.bytes.ok_or(Error::Protocol("Preimage bytes not available to post chain claim".to_string()))?.to_lower_hex_string(),
                "signature": PartialSig {
                    pub_nonce: pub_nonce.serialize().to_lower_hex_string(),
                    partial_signature: partial_sig.serialize().to_lower_hex_string(),
                },
                "toSign": to_sign,
            }
            ),
            None => json!(
                {
                    "preimage": preimage.bytes.ok_or(Error::Protocol("Preimage bytes not available to post chain claim".to_string()))?.to_lower_hex_string(),
                    "toSign": to_sign,
                }
            ),
        };
        let endpoint = format!("swap/chain/{id}/claim");
        self.post_json(&endpoint, data).await
    }

    pub async fn get_reverse_tx(&self, id: &str) -> Result<ReverseSwapTxResp, Error> {
        self.get_json(&format!("swap/reverse/{id}/transaction"))
            .await
    }

    pub async fn get_submarine_tx(&self, id: &str) -> Result<SubmarineSwapTxResp, Error> {
        self.get_json(&format!("swap/submarine/{id}/transaction"))
            .await
    }

    pub async fn get_submarine_preimage(
        &self,
        id: &str,
    ) -> Result<SubmarineSwapPreimageResp, Error> {
        self.get_json(&format!("swap/submarine/{id}/preimage"))
            .await
    }

    pub async fn get_chain_txs(&self, id: &str) -> Result<ChainSwapTxResp, Error> {
        self.get_json(&format!("swap/chain/{id}/transactions"))
            .await
    }

    pub async fn get_reverse_partial_sig(
        &self,
        id: &String,
        preimage: &Preimage,
        pub_nonce: &musig::PublicNonce,
        claim_tx_hex: &String,
    ) -> Result<PartialSig, Error> {
        let data = json!(
            {
                "preimage": preimage.bytes.ok_or(Error::Protocol("Preimage bytes not available to post chain claim".to_string()))?.to_lower_hex_string(),
                "pubNonce": pub_nonce.serialize().to_lower_hex_string(),
                "transaction": claim_tx_hex,
                "index": 0
            }
        );

        let endpoint = format!("swap/reverse/{id}/claim");
        self.post_json(&endpoint, data).await
    }

    pub async fn get_submarine_partial_sig(
        &self,
        id: &String,
        input_index: usize,
        pub_nonce: &musig::PublicNonce,
        refund_tx_hex: &String,
    ) -> Result<PartialSig, Error> {
        self.get_submarine_partial_sig_with_swap_auth(
            id,
            input_index,
            pub_nonce,
            refund_tx_hex,
            None,
        )
        .await
    }

    pub async fn get_chain_partial_sig(
        &self,
        id: &String,
        input_index: usize,
        pub_nonce: &musig::PublicNonce,
        refund_tx_hex: &String,
    ) -> Result<PartialSig, Error> {
        self.get_chain_partial_sig_with_swap_auth(id, input_index, pub_nonce, refund_tx_hex, None)
            .await
    }

    pub async fn get_mrh_bip21(&self, invoice: &str) -> Result<MrhResponse, Error> {
        let request = format!("swap/reverse/{invoice}/bip21");
        self.get_json(&request).await
    }

    pub async fn broadcast_tx(&self, chain: Chain, tx_hex: &String) -> Result<Value, Error> {
        let data = json!(
            {
                "hex": tx_hex
            }
        );

        let chain = match chain {
            Chain::Bitcoin(_) => "BTC",
            Chain::Liquid(_) => "L-BTC",
        };

        let end_point = format!("chain/{chain}/transaction");
        self.post_json(&end_point, data).await
    }

    /// Creates a BOLT12 offer
    pub async fn post_bolt12_offer(&self, req: CreateBolt12OfferRequest) -> Result<(), Error> {
        let data = serde_json::to_value(req)?;
        let end_point = "lightning/BTC/bolt12".to_string();
        self.post_json::<Value>(&end_point, data).await?;
        Ok(())
    }

    /// Updates the webhook URL for a BOLT12 offer
    ///
    /// # Arguments
    ///   * `req` - The request object containing the offer and the new webhook URL
    ///     * `offer` - The BOLT12 offer
    ///     * `url` - The updated webhook URL. Setting to None will remove the webhook URL from the registered offer
    ///     * `signature` - The schnorr signature of the SHA256 hash of the webhook URL or "UPDATE" when not set
    pub async fn patch_bolt12_offer(&self, req: UpdateBolt12OfferRequest) -> Result<(), Error> {
        let data = serde_json::to_value(req)?;
        let end_point = "lightning/BTC/bolt12".to_string();
        self.patch(&end_point, data).await?;
        Ok(())
    }

    /// Deletes a BOLT12 offer
    ///
    /// # Arguments
    ///    * `offer` - The BOLT12 offer
    ///    * `signature` - This schnorr signature of the SHA256 hash of "DELETE"
    pub async fn delete_bolt12_offer(&self, offer: &str, signature: &str) -> Result<(), Error> {
        let data = json!(
            {
                "offer": offer,
                "signature": signature,
            }
        );

        let end_point = "lightning/BTC/bolt12/delete".to_string();
        self.post_json::<Value>(&end_point, data).await?;
        Ok(())
    }

    /// Fetch an invoice for the specified BOLT12 offer
    pub async fn get_bolt12_invoice(
        &self,
        req: GetBolt12FetchRequest,
    ) -> Result<GetBolt12FetchResponse, Error> {
        let data = serde_json::to_value(req)?;
        let end_point = "lightning/BTC/bolt12/fetch".to_string();
        self.post_json(&end_point, data).await
    }

    /// Gets parameters for a BOLT12 offer
    pub async fn get_bolt12_params(&self) -> Result<GetBolt12ParamsResponse, Error> {
        let end_point = "lightning/BTC/bolt12/L-BTC".to_string();
        self.get_json(&end_point).await
    }

    /// Fetch information about the Lightning nodes the backend is connected to
    pub async fn get_nodes(&self) -> Result<GetNodesResponse, Error> {
        let end_point = "nodes".to_string();
        self.get_json(&end_point).await
    }

    /// Gets a quote for a Zero-Amount or over- or underpaid Chain Swap.
    ///
    /// If the user locked up a valid amount, it will return the server lockup amount. In all other
    /// cases, it will return an error.
    ///
    /// Needs no `swapAuth`: it reads a proposal the maker itself published and
    /// commits nothing. Only [`Self::accept_quote`] is gated, so seeing a
    /// re-quote here says nothing about being able to accept it.
    pub async fn get_quote(&self, swap_id: &str) -> Result<GetQuoteResponse, Error> {
        let end_point = format!("swap/chain/{swap_id}/quote");
        self.get_json(&end_point).await
    }

    /// Accepts a specific quote for a Zero-Amount or over- or underpaid Chain Swap.
    ///
    /// `swap_auth` is the per-swap taker credential the KaleidoSwap maker
    /// returned as `swapAuth` when the swap was created — see
    /// [`CreateChainResponse::swap_auth`]. Accepting a re-quote commits the
    /// maker's payout at the re-quoted amount, so the maker authorizes it with
    /// the credential rather than with the swap id: the id travels through
    /// status polls, `/v2/ws`, webhooks and logs, and anyone who saw one could
    /// otherwise settle — or refuse and force a refund on — a stranger's live
    /// swap. Without the credential the KaleidoSwap maker answers
    /// `401 invalid_swap_auth`, and no other route resolves the re-quote: the
    /// swap sits until it expires into its refund path.
    ///
    /// Pass `None` for a maker that issues no credential (upstream Boltz
    /// declares no auth on this route). A stored `swapAuth` for a swap created
    /// against KaleidoSwap must be passed. XPUB restore does not return it;
    /// use [`Self::recover_swap_auth`] with a restored taker key to recover it.
    pub async fn accept_quote(
        &self,
        swap_id: &str,
        amount_sat: u64,
        swap_auth: Option<&str>,
    ) -> Result<(), Error> {
        let data = json!(
            {
                "amount": amount_sat
            }
        );

        let end_point = format!("swap/chain/{swap_id}/quote");
        self.post_json_with_swap_auth::<Value>(&end_point, data, swap_auth)
            .await?;
        Ok(())
    }

    /// Gets the latest status of the Swap
    pub async fn get_swap(&self, swap_id: &str) -> Result<GetSwapResponse, Error> {
        let end_point = format!("swap/{swap_id}");
        self.get_json(&end_point).await
    }

    /// Restore swaps from an xpub.
    ///
    /// `derivation_path` is the path boltz appends `/{index}` to when deriving
    /// child keys from `xpub`. Pass `"m"` when `xpub` is already the
    /// swap-account key returned by `SwapMasterKey::get_master_xpub`
    /// (`m/26589'/0'/0'`), so boltz derives `xpub/{index}` to match our per-swap
    /// keys. Omitting the path makes boltz apply its own default
    /// and find nothing.
    pub async fn post_swap_restore(
        &self,
        xpub: &String,
        derivation_path: Option<String>,
        gap_limit: Option<u32>,
    ) -> Result<Vec<SwapRestoreResponse>, Error> {
        let mut data = json!({ "xpub": xpub });
        if let Some(path) = derivation_path {
            data["derivationPath"] = json!(path);
        }
        if let Some(gap) = gap_limit {
            data["gapLimit"] = json!(gap);
        }

        self.post_json("swap/restore", data).await
    }

    /// Highest swap-key derivation index boltz has seen for `xpub` (-1 if none).
    /// See [`Self::post_swap_restore`] for the `derivation_path` semantics.
    pub async fn post_swap_restore_index(
        &self,
        xpub: &String,
        derivation_path: Option<String>,
        gap_limit: Option<u32>,
    ) -> Result<SwapRestoreIndexResponse, Error> {
        let mut data = json!({ "xpub": xpub });
        if let Some(path) = derivation_path {
            data["derivationPath"] = json!(path);
        }
        if let Some(gap) = gap_limit {
            data["gapLimit"] = json!(gap);
        }

        self.post_json("swap/restore/index", data).await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainClaimTxResponse {
    pub pub_nonce: String,
    pub public_key: PublicKey,
    pub transaction_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmarineClaimTxResponse {
    pub preimage: String,
    pub pub_nonce: String,
    pub public_key: PublicKey,
    pub transaction_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MrhResponse {
    pub bip21: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
pub struct Webhook<T> {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_swap_id: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Vec<T>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
pub struct CreateSubmarineRequest {
    pub from: String,
    pub to: String,
    pub invoice: String,
    #[cfg_attr(feature = "typescript", ts(as = "String"))]
    pub refund_public_key: PublicKey,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referral_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook: Option<Webhook<SubSwapStates>>,
}

/// Attribution of a payment settled internally by the maker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct InternalHopRef {
    pub payee_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct CreateSubmarineResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_hop: Option<InternalHopRef>,
    pub accept_zero_conf: bool,
    pub address: String,
    pub bip21: String,
    #[cfg_attr(feature = "typescript", ts(as = "String"))]
    pub claim_public_key: PublicKey,
    pub expected_amount: u64,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referral_id: Option<String>,
    pub swap_tree: SwapTree,
    pub timeout_block_height: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blinding_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_asset_id: Option<String>,
    /// Per-swap taker credential, returned on creation by the
    /// KaleidoSwap maker. Pass it to cooperative refunds through
    /// [`crate::swaps::TransactionOptions::with_swap_auth`], and on a
    /// `USDT-RGB` route to [`BoltzApiClientV2::post_submarine_rgb_lock`]. Persist it with
    /// the swap, or recover it with [`BoltzApiClientV2::recover_swap_auth`].
    /// See [`CreateChainResponse::swap_auth`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_auth: Option<String>,
    /// The RGB allocation to lock, on a KaleidoSwap `USDT-RGB` route. Validate
    /// it with [`CreateSubmarineResponse::validate_rgb`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rgb: Option<RgbLock>,
}

impl CreateReverseResponse {
    /// Refuse to pay a reverse swap whose lockup timeout is already mature or
    /// closer than `min_headroom_blocks` to `current_height`, the lockup
    /// chain's tip from a trusted chain client (never the maker's `/chain/heights`).
    /// The maker refunds this lockup at the timeout, so a claim against a
    /// nearly mature one hands over the preimage for a payout the maker can
    /// take back.
    pub fn validate_timeout_headroom(
        &self,
        current_height: u32,
        min_headroom_blocks: u32,
    ) -> Result<(), Error> {
        ensure_timeout_headroom(
            "Reverse swap",
            self.timeout_block_height,
            current_height,
            min_headroom_blocks,
        )
    }
}

impl CreateChainResponse {
    /// Refuse a chain swap whose timing is unsafe to fund, given trusted
    /// current heights for both chains: the claim leg (`to_chain`, the
    /// server's lock) must be at least `min_claim_headroom_blocks` away from
    /// its timeout, and our lock on `from_chain` must outlast it.
    pub fn validate_timeout_headroom(
        &self,
        from_chain: Chain,
        from_height: u32,
        to_chain: Chain,
        to_height: u32,
        min_claim_headroom_blocks: u32,
    ) -> Result<(), Error> {
        ensure_chain_swap_timing(
            self.lockup_details.timeout_block_height,
            from_chain,
            from_height,
            self.claim_details.timeout_block_height,
            to_chain,
            to_height,
            min_claim_headroom_blocks,
        )
    }
}

impl CreateSubmarineResponse {
    /// Validate a KaleidoSwap `USDT-RGB → BTC` submarine response before the
    /// asset is locked.
    ///
    /// On top of the Boltz checks (hashlock, timelock, our refund key, the
    /// address), the `rgb` lock must name `expected_contract_id` and exactly
    /// `expectedAmount` of it, and its script and recipient id must be this
    /// swap's HTLC. The contract id has to come from the caller: the pair card
    /// does not carry one. Submarine BTC collateral defaults to a 1000-sat cap;
    /// use `validate_rgb_with_max_htlc_sat` for a deliberate local override.
    pub fn validate_rgb(
        &self,
        invoice: &str,
        our_pubkey: &PublicKey,
        chain: BitcoinChain,
        expected_contract_id: &str,
    ) -> Result<(), Error> {
        self.validate_rgb_with_max_htlc_sat(
            invoice,
            our_pubkey,
            chain,
            expected_contract_id,
            crate::swaps::rgb::DEFAULT_MAX_SUBMARINE_HTLC_SAT,
        )
    }

    /// Validate with a caller-approved BTC collateral cap, in sats.
    /// This cap is local and must be chosen before reading the maker response.
    /// On success the maker receives the entire HTLC value, not just its fee.
    pub fn validate_rgb_with_max_htlc_sat(
        &self,
        invoice: &str,
        our_pubkey: &PublicKey,
        chain: BitcoinChain,
        expected_contract_id: &str,
        max_htlc_sat: u64,
    ) -> Result<(), Error> {
        let htlc_sat = self
            .rgb
            .as_ref()
            .ok_or_else(|| Error::Protocol("USDT-RGB swap response has no RGB lock".into()))?
            .htlc_sat;
        if htlc_sat > max_htlc_sat {
            return Err(Error::Protocol(format!(
                "RGB submarine HTLC of {htlc_sat} sat exceeds the {max_htlc_sat} sat collateral cap"
            )));
        }
        let preimage = Preimage::from_invoice_str(invoice)?;
        let script = BtcSwapScript::submarine_from_swap_resp(self, *our_pubkey)?;
        script.validate_response_tree(&self.swap_tree)?;
        ensure_hashlock(&script.hashlock, &preimage.hash160)?;
        script.validate_address(chain, self.address.clone())?;
        script
            .rgb
            .as_ref()
            .ok_or_else(|| Error::Protocol("USDT-RGB swap response has no RGB lock".to_string()))?
            .validate_swap(
                &script,
                chain,
                &self.address,
                self.expected_amount,
                expected_contract_id,
            )
    }

    /// Check the funding instructions against the caller's invoice and the
    /// pair card they accepted: the amount to lock may not exceed what the
    /// invoice plus the card's rate and fees imply, and a non-empty `bip21`
    /// has to agree with `address`, `expectedAmount` and `assetId`. Without a
    /// pair only the `bip21` is checked.
    pub fn validate_amounts(
        &self,
        invoice: &str,
        pair: Option<&SubmarinePair>,
    ) -> Result<(), Error> {
        if self.expected_amount == 0 {
            return Err(Error::Protocol(
                "Submarine swap response asks for a zero expectedAmount".to_string(),
            ));
        }
        if let Some(pair) = pair {
            let invoice = Bolt11Invoice::from_str(invoice)?;
            let amount_msat = invoice.amount_milli_satoshis().ok_or_else(|| {
                Error::Protocol(
                    "Submarine swap invoice carries no amount to check the accepted pair against"
                        .to_string(),
                )
            })?;
            let invoice_amount = amount_msat.div_ceil(1_000);
            let maximum =
                maximum_funding(invoice_amount, pair.rate, |amount| pair.fees.total(amount))?;
            if self.expected_amount > maximum {
                return Err(Error::Protocol(format!(
                    "Submarine swap expectedAmount {} is above the {maximum} the accepted pair card implies for the invoice",
                    self.expected_amount
                )));
            }
        }
        self.validate_bip21()
    }

    fn validate_bip21(&self) -> Result<(), Error> {
        ensure_bip21(
            "Submarine",
            &self.bip21,
            &self.address,
            self.expected_amount,
            self.asset_id.as_deref(),
        )
    }

    /// Ensure submarine swap redeem script uses the preimage hash used in the invoice
    pub fn validate(
        &self,
        invoice: &str,
        our_pubkey: &PublicKey,
        chain: Chain,
    ) -> Result<(), Error> {
        self.validate_with_currency(invoice, our_pubkey, chain, None)
    }

    pub fn validate_with_currency(
        &self,
        invoice: &str,
        our_pubkey: &PublicKey,
        chain: Chain,
        currency: Option<Currency>,
    ) -> Result<(), Error> {
        self.validate_with_currency_and_asset_context(invoice, our_pubkey, chain, currency, None)
    }

    /// Validate a create response against both the requested currency and the
    /// asset ids from the pair card the caller accepted.
    pub fn validate_with_currency_and_asset_context(
        &self,
        invoice: &str,
        our_pubkey: &PublicKey,
        chain: Chain,
        currency: Option<Currency>,
        expected_asset_context: Option<LiquidAssetContext>,
    ) -> Result<(), Error> {
        let preimage = Preimage::from_invoice_str(invoice)?;

        match chain {
            Chain::Bitcoin(bitcoin_chain) => {
                ensure_plain_btc_response(chain.resolve_currency(currency)?, self.rgb.as_ref())?;
                let boltz_sub_script = BtcSwapScript::submarine_from_swap_resp(self, *our_pubkey)?;
                ensure_hashlock(&boltz_sub_script.hashlock, &preimage.hash160)?;

                boltz_sub_script.validate_address(bitcoin_chain, self.address.clone())
            }
            Chain::Liquid(liquid_chain) => {
                let boltz_sub_script =
                    LiquidSwapScript::submarine_from_swap_resp(self, *our_pubkey)?;
                boltz_sub_script.validate_currency(
                    liquid_chain,
                    chain.resolve_currency(currency)?,
                    expected_asset_context,
                )?;
                ensure_hashlock(&boltz_sub_script.hashlock, &preimage.hash160)?;

                boltz_sub_script.validate_address(liquid_chain, self.address.clone())
            }
        }
    }

    /// Ensure the user's lockup can be refunded neither already nor too late,
    /// given the current tip of the lockup chain.
    pub fn validate_timeout(&self, chain: Chain, tip: u32) -> Result<(), Error> {
        let timeout = u32::try_from(self.timeout_block_height).map_err(|_| {
            Error::Protocol(format!(
                "Timeout out of range: {}",
                self.timeout_block_height
            ))
        })?;
        timeout::validate_refund_timeout(chain, timeout, tip)
    }

    /// [`Self::validate_timeout`] for any network: the fourteen-day bound on
    /// mainnet, and only a timeout ahead of the tip on test networks, whose
    /// block times differ. Run before funding the lockup, with `tip` from a
    /// trusted chain client.
    pub fn validate_refund_timeout(&self, chain: Chain, tip: u32) -> Result<(), Error> {
        let timeout = u32::try_from(self.timeout_block_height).map_err(|_| {
            Error::Protocol(format!(
                "Timeout out of range: {}",
                self.timeout_block_height
            ))
        })?;
        timeout::validate_user_lockup_timeout(chain, timeout, tip)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct SwapTree {
    pub claim_leaf: Leaf,
    pub refund_leaf: Leaf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct Leaf {
    pub output: String,
    pub version: u8,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct ClaimDetails {
    /// Canonical maker restore discriminator; older servers may omit it.
    #[serde(rename = "type", default)]
    pub detail_type: Option<String>,
    pub tree: SwapTree,
    pub amount: Option<u64>,
    pub key_index: u32,
    pub transaction: Option<TransactionOut>,
    pub lockup_address: String,
    pub server_public_key: String,
    pub timeout_block_height: u32,
    pub blinding_key: Option<String>,
    pub preimage_hash: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct RefundDetails {
    /// Canonical maker restore discriminator; older servers may omit it.
    #[serde(rename = "type", default)]
    pub detail_type: Option<String>,
    pub tree: SwapTree,
    pub amount: Option<u64>,
    pub key_index: u32,
    pub transaction: Option<TransactionOut>,
    pub lockup_address: String,
    pub server_public_key: String,
    pub timeout_block_height: u32,
    pub blinding_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum SwapRestoreType {
    Reverse,
    Submarine,
    Chain,
    /// A type this version does not know. It is listed so that the other
    /// swaps still restore; it cannot be rebuilt.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct SwapRestoreResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub swap_type: SwapRestoreType,
    pub status: String,
    pub created_at: u64,
    pub from: String,
    pub to: String,
    /// Payment hash retained by the maker for submarine refund recovery.
    #[serde(default)]
    pub preimage_hash: Option<String>,
    /// Lightning invoice; boltz only returns it for submarine/reverse swaps.
    pub invoice: Option<String>,
    pub claim_details: Option<ClaimDetails>,
    pub refund_details: Option<RefundDetails>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct SwapRestoreIndexResponse {
    pub index: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum SubscriptionChannel {
    #[serde(rename = "swap.update")]
    SwapUpdate,
    #[serde(rename = "invoice.request")]
    InvoiceRequest,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct InvoiceRequestParams {
    pub offer: String,
    pub signature: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "channel")]
pub enum SubscribeRequest {
    #[serde(rename = "swap.update")]
    SwapUpdate { args: Vec<String> },
    #[serde(rename = "invoice.request")]
    InvoiceRequest { args: Vec<InvoiceRequestParams> },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct UnsubscribeRequest {
    pub channel: SubscriptionChannel,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct InvoiceCreated {
    pub id: String,
    pub invoice: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct InvoiceError {
    pub id: String,
    pub error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum WsRequest {
    #[serde(rename = "subscribe")]
    Subscribe(SubscribeRequest),
    #[serde(rename = "unsubscribe")]
    Unsubscribe(UnsubscribeRequest),
    #[serde(rename = "invoice")]
    Invoice(InvoiceCreated),
    #[serde(rename = "invoice.error")]
    InvoiceError(InvoiceError),
    #[serde(rename = "ping")]
    Ping,
}

impl WsRequest {
    pub fn subscribe_swap_request(swap_id: &str) -> Self {
        Self::subscribe_swaps_request(vec![swap_id.to_string()])
    }

    pub fn subscribe_swaps_request(swap_ids: Vec<String>) -> Self {
        Self::Subscribe(SubscribeRequest::SwapUpdate { args: swap_ids })
    }

    pub fn subscribe_invoice_request(params: InvoiceRequestParams) -> Self {
        Self::subscribe_invoice_requests(vec![params])
    }

    pub fn subscribe_invoice_requests(params: Vec<InvoiceRequestParams>) -> Self {
        Self::Subscribe(SubscribeRequest::InvoiceRequest { args: params })
    }
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
pub struct SubscribeResponse {
    pub channel: SubscriptionChannel,
    pub args: Vec<String>,

    pub timestamp: String,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
pub struct UnsubscribeResponse {
    pub channel: SubscriptionChannel,
    pub args: Vec<String>,

    pub timestamp: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct TransactionInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta: Option<u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct FailureReasonIncorrectAmounts {
    pub expected: u64,
    pub actual: u64,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct ChannelInfo {
    #[serde(rename = "fundingTransactionId")]
    pub funding_transaction_id: String,
    #[serde(rename = "fundingTransactionVout")]
    pub funding_transaction_vout: u64,
}

#[derive(Deserialize, Serialize, Default, Debug, Clone, PartialEq)]
pub struct SwapStatus {
    pub id: String,
    pub status: String,

    #[serde(rename = "zeroConfRejected", skip_serializing_if = "Option::is_none")]
    pub zero_conf_rejected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction: Option<TransactionInfo>,

    #[serde(rename = "failureReason", skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(rename = "failureDetails", skip_serializing_if = "Option::is_none")]
    pub failure_details: Option<FailureReasonIncorrectAmounts>,

    #[serde(rename = "channel", skip_serializing_if = "Option::is_none")]
    pub channel_info: Option<ChannelInfo>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct InvoiceRequest {
    pub id: String,

    pub offer: String,
    #[serde(rename = "invoiceRequest")]
    pub invoice_request: String,
}

#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
pub struct ErrorResponse {
    pub error: String,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
pub struct UpdateResponse<T> {
    pub channel: SubscriptionChannel,
    pub args: Vec<T>,

    pub timestamp: String,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(tag = "event")]
pub enum WsResponse {
    #[serde(rename = "subscribe")]
    Subscribe(SubscribeResponse),
    #[serde(rename = "unsubscribe")]
    Unsubscribe(UnsubscribeResponse),
    #[serde(rename = "update")]
    Update(UpdateResponse<SwapStatus>),
    #[serde(rename = "request")]
    InvoiceRequest(UpdateResponse<InvoiceRequest>),
    #[serde(rename = "error")]
    Error(ErrorResponse),
    #[serde(rename = "pong")]
    Pong,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
pub struct CreateReverseRequest {
    pub from: String,
    pub to: String,
    #[cfg_attr(feature = "typescript", ts(as = "String"))]
    pub claim_public_key: PublicKey,
    /// The BOLT12 invoice
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoice: Option<String>,
    /// The invoice amount if the invoice is not provided
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoice_amount: Option<u64>,
    /// The amount to receive on-chain, in place of `invoice_amount`: the
    /// maker locks exactly this much and its invoice asks what that costs.
    /// Set one of the two, never both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onchain_amount: Option<u64>,
    /// The preimage hash if the invoice is not provided
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(as = "Option<String>"))]
    pub preimage_hash: Option<sha256::Hash>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referral_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook: Option<Webhook<RevSwapStates>>,
    /// Hash of the rate card the caller priced against, as
    /// [`CreateSubmarineRequest::pair_hash`] and
    /// [`CreateChainRequest::pair_hash`] already carry.
    ///
    /// Without it the maker cannot check the rate the caller agreed to, so a
    /// reverse swap is created at whatever the rate happens to be now — the
    /// one route of the three where the rate lock silently did nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_hash: Option<String>,
    /// Liquid lockups of a non-L-BTC asset (L-USDT) only: ask the maker's
    /// lockup to also pay L-BTC to the same HTLC, so the claim can pay its
    /// fee from it and the claiming wallet needs no L-BTC. The response's
    /// `claim_fee_output` says whether it does; claim such a lockup with
    /// [`crate::LiquidFeeOutputClaim`]. Makers that support it list
    /// `liquid_claim_fee_output_v1` in their version capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_fee_output: Option<bool>,
}

/// The L-BTC claim-fee output a maker's Liquid lockup carries beside a
/// non-L-BTC asset, when the create request asked for one
/// ([`CreateReverseRequest::claim_fee_output`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct ClaimFeeOutput {
    /// The policy asset (L-BTC); must equal the response's `fee_asset_id`.
    pub asset_id: String,
    /// Sats at the lockup address, beside the asset output.
    pub amount: u64,
}

impl ClaimFeeOutput {
    /// `amount`, once `asset_id` is checked against the response's
    /// `fee_asset_id`.
    pub fn validated_amount(&self, fee_asset_id: Option<&str>) -> Result<u64, Error> {
        if fee_asset_id != Some(self.asset_id.as_str()) {
            return Err(Error::Protocol(
                "claimFeeOutput is not in the response's fee asset".to_string(),
            ));
        }
        if self.amount == 0 {
            return Err(Error::Protocol("claimFeeOutput amount is zero".to_string()));
        }
        Ok(self.amount)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct CreateReverseResponse {
    pub id: String,
    pub invoice: Option<String>,
    pub swap_tree: SwapTree,
    pub lockup_address: String,
    #[cfg_attr(feature = "typescript", ts(as = "String"))]
    pub refund_public_key: PublicKey,
    pub timeout_block_height: u32,
    pub onchain_amount: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blinding_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_asset_id: Option<String>,
    /// Per-swap taker credential, returned on creation by the
    /// KaleidoSwap maker. On a `USDT-RGB` route,
    /// [`BoltzApiClientV2::get_reverse_rgb_lock`] needs it; persist it with the
    /// swap rather than lose it. See [`CreateChainResponse::swap_auth`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_auth: Option<String>,
    /// The RGB allocation the maker locks, on a KaleidoSwap `USDT-RGB` route.
    /// Validate it with [`CreateReverseResponse::validate_rgb`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rgb: Option<RgbLock>,
    /// The lockup's L-BTC claim-fee output, when the request asked for one
    /// and the maker added it. Claim with [`crate::LiquidFeeOutputClaim`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_fee_output: Option<ClaimFeeOutput>,
}
impl CreateReverseResponse {
    /// Validate a KaleidoSwap `BTC → USDT-RGB` reverse response before the
    /// invoice is paid.
    ///
    /// On top of the Boltz checks (invoice payment hash, hashlock, timelock,
    /// our claim key, the address), the `rgb` lock must name
    /// `expected_contract_id` and exactly `onchainAmount` of it, its script and
    /// recipient id must be this swap's HTLC, and `htlcSat` must fund our claim
    /// at the advertised `claimFeeRate`. The contract id has to come from the
    /// caller: with a substituted one, the claim would pay out a different
    /// asset.
    pub fn validate_rgb(
        &self,
        preimage: &Preimage,
        our_pubkey: &PublicKey,
        chain: BitcoinChain,
        expected_contract_id: &str,
    ) -> Result<(), Error> {
        self.validate_invoice(preimage, Chain::Bitcoin(chain))?;
        let script = BtcSwapScript::reverse_from_swap_resp(self, *our_pubkey)?;
        script.validate_response_tree(&self.swap_tree)?;
        ensure_hashlock(&script.hashlock, &preimage.hash160)?;
        script.validate_address(chain, self.lockup_address.clone())?;
        script
            .rgb
            .as_ref()
            .ok_or_else(|| Error::Protocol("USDT-RGB swap response has no RGB lock".to_string()))?
            .validate_swap(
                &script,
                chain,
                &self.lockup_address,
                self.onchain_amount,
                expected_contract_id,
            )
    }

    /// Check the maker-generated invoice, when there is one, against the
    /// preimage and the swap's network.
    ///
    /// The network check keeps a response from steering the payer onto another
    /// chain's Lightning network: an invoice for a chain other than the one the
    /// swap was created on is rejected before anything is paid.
    fn validate_invoice(&self, preimage: &Preimage, chain: Chain) -> Result<(), Error> {
        if let Some(invoice) = &self.invoice {
            // Boltz will only return a BOLT11 invoice if the invoice is not provided
            let invoice = Bolt11Invoice::from_str(invoice)?;
            if invoice.payment_hash().to_string() != preimage.sha256.to_string() {
                return Err(Error::Protocol(format!(
                    "Preimage hash mismatch : {},{}",
                    invoice.payment_hash(),
                    preimage.sha256
                )));
            }
            ensure_invoice_network(&invoice, chain)?;
        }
        Ok(())
    }

    /// Bind the response's economic terms to the request that produced it.
    ///
    /// The tree, hashlock and address checks prove the maker built the HTLC
    /// the caller asked for; they say nothing about *how much* the caller is
    /// about to pay. When the request carried `invoiceAmount`, the maker
    /// generates the invoice, so this requires that invoice to be present,
    /// to carry an amount, and for that amount to be exactly
    /// `invoiceAmount` sats (compared in millisatoshis with checked
    /// arithmetic). Without it an automated payer takes the amount from the
    /// invoice and pays whatever the maker put there.
    ///
    /// With `pair` — the rate card the caller accepted before creating the
    /// swap, not one fetched again now — `onchainAmount` must also be at least
    /// `floor(invoiceAmount × rate) − fees.total(that payout)`. The card's
    /// fees are in the payout's units, so the percentage is taken on the
    /// converted notional, not on the invoice. That is a floor, not an
    /// equality: a maker that charges less than its card advertises passes,
    /// one that pays out less than the card promised does not. A rate of 1
    /// leaves the previous bound.
    ///
    /// When the request carried `onchainAmount` instead, the maker picks the
    /// invoice, so `pair` is required: `onchainAmount` in the response must be
    /// exactly the requested amount, the invoice must carry an amount, and
    /// that amount may be at most what the accepted card asks for that payout
    /// (see [`maximum_funding`]).
    ///
    /// Call this alongside [`Self::validate`] (or its variants) before paying
    /// the invoice. A request that supplied its own invoice has nothing to
    /// bind here: the caller already holds the amount it agreed to.
    pub fn validate_amounts(
        &self,
        request: &CreateReverseRequest,
        pair: Option<&ReversePair>,
    ) -> Result<(), Error> {
        if let Some(onchain_amount) = request.onchain_amount {
            return self.validate_onchain_amount(request, onchain_amount, pair);
        }
        let Some(invoice_amount) = request.invoice_amount else {
            // A caller-supplied invoice fixes the amount itself; the accepted
            // pair still bounds what the maker may promise on-chain for it.
            if let (Some(pair), Some(invoice)) = (pair, request.invoice.as_deref()) {
                let invoice = Bolt11Invoice::from_str(invoice)?;
                let amount_msat = invoice.amount_milli_satoshis().ok_or_else(|| {
                    Error::Protocol(
                        "Reverse swap invoice carries no amount to check the accepted pair against"
                            .to_string(),
                    )
                })?;
                self.check_payout_floor(amount_msat.div_ceil(1_000), pair)?;
            }
            return Ok(());
        };
        if invoice_amount == 0 {
            return Err(Error::Protocol(
                "Reverse swap invoiceAmount must be positive".to_string(),
            ));
        }
        let expected_msat = invoice_amount.checked_mul(1_000).ok_or_else(|| {
            Error::Protocol("Reverse swap invoiceAmount does not fit in millisatoshis".to_string())
        })?;
        let invoice = self.invoice.as_deref().ok_or_else(|| {
            Error::Protocol(
                "Reverse swap response carries no invoice for the requested invoiceAmount"
                    .to_string(),
            )
        })?;
        let invoice = Bolt11Invoice::from_str(invoice)?;
        match invoice.amount_milli_satoshis() {
            Some(amount_msat) if amount_msat == expected_msat => {}
            Some(amount_msat) => {
                return Err(Error::Protocol(format!(
                    "Reverse swap invoice amount mismatch: invoice carries {amount_msat} msat, requested {expected_msat} msat"
                )));
            }
            None => {
                return Err(Error::Protocol(
                    "Reverse swap invoice carries no amount; requested a fixed invoiceAmount"
                        .to_string(),
                ));
            }
        }
        if let Some(pair) = pair {
            self.check_payout_floor(invoice_amount, pair)?;
        }
        Ok(())
    }

    fn validate_onchain_amount(
        &self,
        request: &CreateReverseRequest,
        onchain_amount: u64,
        pair: Option<&ReversePair>,
    ) -> Result<(), Error> {
        if request.invoice_amount.is_some() || request.invoice.is_some() {
            return Err(Error::Protocol(
                "Reverse swap request sets onchainAmount together with an invoice amount"
                    .to_string(),
            ));
        }
        if onchain_amount == 0 {
            return Err(Error::Protocol(
                "Reverse swap onchainAmount must be positive".to_string(),
            ));
        }
        if self.onchain_amount != onchain_amount {
            return Err(Error::Protocol(format!(
                "Reverse swap onchainAmount mismatch: response locks {}, requested {onchain_amount}",
                self.onchain_amount
            )));
        }
        let pair = pair.ok_or_else(|| {
            Error::Protocol(
                "Reverse swap onchainAmount needs the accepted pair card to bound the invoice"
                    .to_string(),
            )
        })?;
        let invoice_amount = self.invoice_amount_sat()?;
        let maximum = maximum_funding(onchain_amount, pair.rate, |amount| pair.fees.total(amount))?;
        if invoice_amount > maximum {
            return Err(Error::Protocol(format!(
                "Reverse swap invoice of {invoice_amount} sat is above the {maximum} the accepted pair card implies for onchainAmount {onchain_amount}"
            )));
        }
        Ok(())
    }

    /// The amount the maker's invoice asks, in sats rounded up.
    ///
    /// An error when the response carries no invoice, or one without an
    /// amount: a payer must never take the amount from anywhere else.
    pub fn invoice_amount_sat(&self) -> Result<u64, Error> {
        let invoice = self.invoice.as_deref().ok_or_else(|| {
            Error::Protocol("Reverse swap response carries no invoice".to_string())
        })?;
        Bolt11Invoice::from_str(invoice)?
            .amount_milli_satoshis()
            .map(|msat| msat.div_ceil(1_000))
            .ok_or_else(|| Error::Protocol("Reverse swap invoice carries no amount".to_string()))
    }

    fn check_payout_floor(&self, invoice_amount: u64, pair: &ReversePair) -> Result<(), Error> {
        let minimum = minimum_payout(invoice_amount, pair.rate, |amount| pair.fees.total(amount))?;
        if self.onchain_amount < minimum {
            return Err(Error::Protocol(format!(
                "Reverse swap onchainAmount {} is below the {minimum} the accepted pair card implies for invoiceAmount {invoice_amount}",
                self.onchain_amount
            )));
        }
        Ok(())
    }

    /// Validate reverse swap response
    /// Ensure reverse swap invoice uses the provided preimage
    /// Ensure reverse swap redeem script matches locally constructured SwapScript
    pub fn validate(
        &self,
        preimage: &Preimage,
        our_pubkey: &PublicKey,
        chain: Chain,
    ) -> Result<(), Error> {
        self.validate_with_currency(preimage, our_pubkey, chain, None)
    }

    pub fn validate_with_currency(
        &self,
        preimage: &Preimage,
        our_pubkey: &PublicKey,
        chain: Chain,
        currency: Option<Currency>,
    ) -> Result<(), Error> {
        self.validate_with_currency_and_asset_context(preimage, our_pubkey, chain, currency, None)
    }

    /// Validate a create response against both the requested currency and the
    /// asset ids from the pair card the caller accepted.
    pub fn validate_with_currency_and_asset_context(
        &self,
        preimage: &Preimage,
        our_pubkey: &PublicKey,
        chain: Chain,
        currency: Option<Currency>,
        expected_asset_context: Option<LiquidAssetContext>,
    ) -> Result<(), Error> {
        self.validate_with_source_and_asset_context(
            preimage,
            our_pubkey,
            chain,
            chain,
            currency,
            expected_asset_context,
        )
    }

    /// Validate the invoice against the source Lightning network and the HTLC
    /// against the destination chain. Liquid testnet can receive from Signet
    /// or Bitcoin testnet, so the destination alone cannot identify the source.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_with_source_and_asset_context(
        &self,
        preimage: &Preimage,
        our_pubkey: &PublicKey,
        source: Chain,
        chain: Chain,
        currency: Option<Currency>,
        expected_asset_context: Option<LiquidAssetContext>,
    ) -> Result<(), Error> {
        self.validate_invoice(preimage, source)?;

        match chain {
            Chain::Bitcoin(bitcoin_chain) => {
                ensure_plain_btc_response(chain.resolve_currency(currency)?, self.rgb.as_ref())?;
                let boltz_rev_script = BtcSwapScript::reverse_from_swap_resp(self, *our_pubkey)?;
                ensure_hashlock(&boltz_rev_script.hashlock, &preimage.hash160)?;

                boltz_rev_script.validate_address(bitcoin_chain, self.lockup_address.clone())
            }
            Chain::Liquid(liquid_chain) => {
                let boltz_rev_script = LiquidSwapScript::reverse_from_swap_resp(self, *our_pubkey)?;
                boltz_rev_script.validate_currency(
                    liquid_chain,
                    chain.resolve_currency(currency)?,
                    expected_asset_context,
                )?;
                ensure_hashlock(&boltz_rev_script.hashlock, &preimage.hash160)?;

                boltz_rev_script.validate_address(liquid_chain, self.lockup_address.clone())
            }
        }
    }

    /// Ensure Boltz's lockup leaves time to claim before Boltz can refund it,
    /// given the current tip of the lockup chain.
    pub fn validate_timeout(&self, chain: Chain, tip: u32) -> Result<(), Error> {
        timeout::validate_claim_timeout(chain, self.timeout_block_height, tip)
    }

    /// Ensure the invoice carries the magic routing hint with our claim key,
    /// so a payer paying the hint's address directly pays an address only we
    /// signed. Required whenever the swap was requested with an address
    /// signature.
    pub fn validate_magic_routing_hint(&self, our_pubkey: &PublicKey) -> Result<(), Error> {
        let invoice = self.invoice.as_deref().ok_or(Error::Protocol(
            "No invoice to check the magic routing hint in".to_string(),
        ))?;
        validate_magic_routing_hint(invoice, our_pubkey)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Side {
    Lockup,
    Claim,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct ChainSwapDetails {
    pub swap_tree: SwapTree,
    pub lockup_address: String,
    #[cfg_attr(feature = "typescript", ts(as = "String"))]
    pub server_public_key: PublicKey,
    pub timeout_block_height: u32,
    pub amount: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blinding_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refund_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bip21: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_asset_id: Option<String>,
    /// On `claim_details`: the maker lockup's L-BTC claim-fee output, as
    /// [`CreateReverseResponse::claim_fee_output`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_fee_output: Option<ClaimFeeOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
pub struct CreateChainRequest {
    pub from: String,
    pub to: String,
    #[cfg_attr(feature = "typescript", ts(as = "String"))]
    pub preimage_hash: sha256::Hash,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(as = "Option<String>"))]
    pub claim_public_key: Option<PublicKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(as = "Option<String>"))]
    pub refund_public_key: Option<PublicKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_lock_amount: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_lock_amount: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referral_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook: Option<Webhook<ChainSwapStates>>,
    /// As [`CreateReverseRequest::claim_fee_output`], for the maker's Liquid
    /// lockup (`claim_details`) of a non-L-BTC asset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_fee_output: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct CreateChainResponse {
    pub id: String,
    pub claim_details: ChainSwapDetails,
    pub lockup_details: ChainSwapDetails,
    /// Per-swap taker credential, returned on creation by the
    /// KaleidoSwap maker and required to accept a chain re-quote — pass it to
    /// [`BoltzApiClientV2::accept_quote`], which sends it in
    /// [`SWAP_AUTH_HEADER`].
    ///
    /// It is `HMAC-SHA256` of the swap id under a key only the maker holds,
    /// and it is the taker's full capability over that swap: treat it as secret
    /// material, and persist it alongside the swap so a re-quote created in one
    /// session can still be accepted in the next. XPUB restore does not return
    /// it; [`BoltzApiClientV2::recover_swap_auth`] recovers it after proof of
    /// taker-key ownership.
    ///
    /// `None` against a maker that issues none: this is a KaleidoSwap
    /// extension, and upstream Boltz declares no auth on the accept route.
    ///
    /// `Debug` on these responses redacts it, so `{:?}` on a whole create
    /// response is safe to log. The generated UniFFI `__str__` does not — that
    /// is generated code, and dropping the field from the FFI surface would
    /// take the credential away from the Python, Kotlin and Swift callers who
    /// need to persist it — so on those bindings log the swap id instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_auth: Option<String>,
}
impl CreateChainResponse {
    /// Validate both sides of a chain swap against the requested preimage hash.
    pub fn validate(
        &self,
        claim_pubkey: &PublicKey,
        refund_pubkey: &PublicKey,
        from_chain: Chain,
        to_chain: Chain,
        preimage_hash: &sha256::Hash,
    ) -> Result<(), Error> {
        self.validate_with_currency(
            claim_pubkey,
            refund_pubkey,
            from_chain,
            to_chain,
            preimage_hash,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn validate_with_currency(
        &self,
        claim_pubkey: &PublicKey,
        refund_pubkey: &PublicKey,
        from_chain: Chain,
        to_chain: Chain,
        preimage_hash: &sha256::Hash,
        from_currency: Option<Currency>,
        to_currency: Option<Currency>,
    ) -> Result<(), Error> {
        self.validate_with_currency_and_asset_context(
            claim_pubkey,
            refund_pubkey,
            from_chain,
            to_chain,
            preimage_hash,
            from_currency,
            to_currency,
            None,
            None,
        )
    }

    /// Bind both legs' amounts to the request that produced the response.
    ///
    /// The tree, hashlock and address checks prove the maker built the HTLCs
    /// the caller asked for, and the later lockup checks only enforce whatever
    /// amounts this response carries. Nothing else ties those amounts to the
    /// request: a response could ask the caller to lock ten times
    /// `userLockAmount`, or promise a fraction of `serverLockAmount`, and
    /// still validate. So whenever the request fixed a leg, that leg must
    /// come back exactly as requested: `lockupDetails.amount ==
    /// userLockAmount` and `claimDetails.amount == serverLockAmount`. Both
    /// legs must be non-zero.
    ///
    /// The leg the maker computed is bounded with `pair` — the rate card the
    /// caller accepted before creating the swap, not one fetched again now.
    /// With `userLockAmount` fixed, `claimDetails.amount` must be at least
    /// `floor(userLockAmount × rate) − fees.total(that payout)`. The card's
    /// fees are in the payout's units, so the percentage is taken on the
    /// converted notional, not on the lock amount. With `serverLockAmount`
    /// fixed, the lockup is at most the gross payout (the claim plus the
    /// card's fee on that gross) converted back at `rate`. Both are bounds,
    /// not equalities: a maker charging less than its card advertises passes,
    /// one pricing off a card the caller never accepted does not. A rate of 1
    /// leaves the previous bounds.
    ///
    /// A `bip21` on the lockup leg has to ask for exactly that leg's address,
    /// amount and asset.
    ///
    /// Call this alongside [`Self::validate`] (or its variants) before
    /// funding the lockup.
    pub fn validate_amounts(
        &self,
        request: &CreateChainRequest,
        pair: Option<&ChainPair>,
    ) -> Result<(), Error> {
        if self.lockup_details.amount == 0 || self.claim_details.amount == 0 {
            return Err(Error::Protocol(
                "Chain swap response carries a zero lockup or claim amount".to_string(),
            ));
        }
        if let Some(user_lock_amount) = request.user_lock_amount {
            if self.lockup_details.amount != user_lock_amount {
                return Err(Error::Protocol(format!(
                    "Chain swap lockup amount mismatch: response asks for {}, requested userLockAmount {user_lock_amount}",
                    self.lockup_details.amount
                )));
            }
            if let Some(pair) = pair {
                let minimum = minimum_payout(user_lock_amount, pair.rate, |amount| {
                    pair.fees.total(amount)
                })?;
                if self.claim_details.amount < minimum {
                    return Err(Error::Protocol(format!(
                        "Chain swap claim amount {} is below the {minimum} the accepted pair card implies for userLockAmount {user_lock_amount}",
                        self.claim_details.amount
                    )));
                }
            }
        }
        if let Some(server_lock_amount) = request.server_lock_amount {
            if self.claim_details.amount != server_lock_amount {
                return Err(Error::Protocol(format!(
                    "Chain swap claim amount mismatch: response promises {}, requested serverLockAmount {server_lock_amount}",
                    self.claim_details.amount
                )));
            }
            if let Some(pair) = pair {
                let maximum = maximum_funding(server_lock_amount, pair.rate, |amount| {
                    pair.fees.total(amount)
                })?;
                if self.lockup_details.amount > maximum {
                    return Err(Error::Protocol(format!(
                        "Chain swap lockup amount {} is above the {maximum} the accepted pair card implies for serverLockAmount {server_lock_amount}",
                        self.lockup_details.amount
                    )));
                }
            }
        }
        ensure_bip21(
            "Chain",
            self.lockup_details.bip21.as_deref().unwrap_or_default(),
            &self.lockup_details.lockup_address,
            self.lockup_details.amount,
            self.lockup_details.asset_id.as_deref(),
        )
    }

    /// Validate both create-response legs against their requested currencies
    /// and the asset ids from the pair card the caller accepted.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_with_currency_and_asset_context(
        &self,
        claim_pubkey: &PublicKey,
        refund_pubkey: &PublicKey,
        from_chain: Chain,
        to_chain: Chain,
        preimage_hash: &sha256::Hash,
        from_currency: Option<Currency>,
        to_currency: Option<Currency>,
        from_asset_context: Option<LiquidAssetContext>,
        to_asset_context: Option<LiquidAssetContext>,
    ) -> Result<(), Error> {
        let expected_hashlock = Preimage::hash160_from_sha256(preimage_hash)?;
        self.validate_side(
            Side::Lockup,
            from_chain,
            from_currency,
            from_asset_context,
            &self.lockup_details,
            refund_pubkey,
            &expected_hashlock,
        )?;
        self.validate_side(
            Side::Claim,
            to_chain,
            to_currency,
            to_asset_context,
            &self.claim_details,
            claim_pubkey,
            &expected_hashlock,
        )
    }

    /// Ensure the user's lockup is refundable neither already nor too late,
    /// and Boltz's lockup leaves time to claim, given each chain's tip.
    pub fn validate_timeouts(
        &self,
        from_chain: Chain,
        from_tip: u32,
        to_chain: Chain,
        to_tip: u32,
    ) -> Result<(), Error> {
        timeout::validate_refund_timeout(
            from_chain,
            self.lockup_details.timeout_block_height,
            from_tip,
        )?;
        timeout::validate_claim_timeout(to_chain, self.claim_details.timeout_block_height, to_tip)
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_side(
        &self,
        side: Side,
        chain: Chain,
        currency: Option<Currency>,
        expected_asset_context: Option<LiquidAssetContext>,
        details: &ChainSwapDetails,
        our_pubkey: &PublicKey,
        expected_hashlock: &hash160::Hash,
    ) -> Result<(), Error> {
        match chain {
            Chain::Bitcoin(bitcoin_chain) => {
                // A chain swap carries no RGB lock: the maker's RGB on-chain
                // route is the atomic PSBT swap, not a Boltz chain swap.
                ensure_plain_btc_response(chain.resolve_currency(currency)?, None)?;
                let boltz_chain_script =
                    BtcSwapScript::chain_from_swap_resp(side, details.clone(), *our_pubkey)?;
                ensure_hashlock(&boltz_chain_script.hashlock, expected_hashlock)?;

                boltz_chain_script.validate_address(bitcoin_chain, details.lockup_address.clone())
            }
            Chain::Liquid(liquid_chain) => {
                let boltz_chain_script =
                    LiquidSwapScript::chain_from_swap_resp(side, details.clone(), *our_pubkey)?;
                boltz_chain_script.validate_currency(
                    liquid_chain,
                    chain.resolve_currency(currency)?,
                    expected_asset_context,
                )?;
                ensure_hashlock(&boltz_chain_script.hashlock, expected_hashlock)?;

                boltz_chain_script.validate_address(liquid_chain, details.lockup_address.clone())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainSwapTx {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainSwapTxTimeout {
    pub block_height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainSwapTxLock {
    pub transaction: ChainSwapTx,
    pub timeout: ChainSwapTxTimeout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainSwapTxResp {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_lock: Option<ChainSwapTxLock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_lock: Option<ChainSwapTxLock>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReverseSwapTxResp {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
    pub timeout_block_height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmarineSwapTxResp {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_block_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_eta: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmarineSwapPreimageResp {
    pub preimage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialSig {
    pub pub_nonce: String,
    pub partial_signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToSign {
    pub pub_nonce: String,
    pub transaction: String,
    pub index: u32,
}

#[derive(Clone)]
pub struct Cooperative<'a> {
    pub boltz_api: &'a BoltzApiClientV2,
    pub swap_id: String,
    /// The signature (partial_sig + pub_nonce) is needed to post the claim tx details of the Chain swap
    /// It may be omitted for a chain swap if we've already sent the signature to Boltz
    pub signature: Option<(musig::PartialSignature, musig::PublicNonce)>,
    /// Credential for cooperative refund requests; omitted for upstream Boltz.
    pub swap_auth: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapUpdateTxDetails {
    pub id: String,
    pub hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RespError {
    pub id: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SwapTxKind {
    Claim,
    Refund,
}

/// States for a submarine swap.
///
/// See <https://docs.boltz.exchange/v/api/lifecycle#normal-submarine-swaps>
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum SubSwapStates {
    /// Initial state of the swap; optionally the initial state can also be `invoice.set` in case
    /// the invoice was already specified in the request that created the swap.
    #[serde(rename = "swap.created")]
    Created,
    /// The lockup transaction was found in the mempool, meaning the user sent funds to the
    /// lockup address.
    #[serde(rename = "transaction.mempool")]
    TransactionMempool,
    /// The lockup transaction was included in a block.
    #[serde(rename = "transaction.confirmed")]
    TransactionConfirmed,
    /// The swap has an invoice that should be paid.
    /// Can be the initial state when the invoice was specified in the request that created the swap
    #[serde(rename = "invoice.set")]
    InvoiceSet,
    /// Boltz successfully paid the invoice.
    #[serde(rename = "invoice.paid")]
    InvoicePaid,
    /// Boltz started paying the invoice.
    #[serde(rename = "invoice.pending")]
    InvoicePending,
    /// Boltz failed to pay the invoice. In this case the user needs to broadcast a refund
    /// transaction to reclaim the locked up onchain coins.
    #[serde(rename = "invoice.failedToPay")]
    InvoiceFailedToPay,
    /// Indicates that after the invoice was successfully paid, the onchain were successfully
    /// claimed by Boltz. This is the final status of a successful Normal Submarine Swap.
    #[serde(rename = "transaction.claimed")]
    TransactionClaimed,
    /// Indicates that Boltz is ready for the creation of a cooperative signature for a key path
    /// spend. Taproot Swaps are not claimed immediately by Boltz after the invoice has been paid,
    /// but instead Boltz waits for the API client to post a signature for a key path spend. If the
    /// API client does not cooperate in a key path spend, Boltz will eventually claim via the script path.
    #[serde(rename = "transaction.claim.pending")]
    TransactionClaimPending,
    /// Indicates the lockup failed, which is usually because the user sent too little.
    #[serde(rename = "transaction.lockupFailed")]
    TransactionLockupFailed,
    /// Indicates the user didn't send onchain (lockup) and the swap expired (approximately 24h).
    /// This means that it was cancelled and chain L-BTC shouldn't be sent anymore.
    #[serde(rename = "swap.expired")]
    SwapExpired,
}

impl Display for SubSwapStates {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            SubSwapStates::Created => "swap.created".to_string(),
            SubSwapStates::TransactionMempool => "transaction.mempool".to_string(),
            SubSwapStates::TransactionConfirmed => "transaction.confirmed".to_string(),
            SubSwapStates::InvoiceSet => "invoice.set".to_string(),
            SubSwapStates::InvoicePaid => "invoice.paid".to_string(),
            SubSwapStates::InvoicePending => "invoice.pending".to_string(),
            SubSwapStates::InvoiceFailedToPay => "invoice.failedToPay".to_string(),
            SubSwapStates::TransactionClaimed => "transaction.claimed".to_string(),
            SubSwapStates::TransactionClaimPending => "transaction.claim.pending".to_string(),
            SubSwapStates::TransactionLockupFailed => "transaction.lockupFailed".to_string(),
            SubSwapStates::SwapExpired => "swap.expired".to_string(),
        };
        write!(f, "{str}")
    }
}

impl FromStr for SubSwapStates {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "swap.created" => Ok(SubSwapStates::Created),
            "transaction.mempool" => Ok(SubSwapStates::TransactionMempool),
            "transaction.confirmed" => Ok(SubSwapStates::TransactionConfirmed),
            "invoice.set" => Ok(SubSwapStates::InvoiceSet),
            "invoice.paid" => Ok(SubSwapStates::InvoicePaid),
            "invoice.pending" => Ok(SubSwapStates::InvoicePending),
            "invoice.failedToPay" => Ok(SubSwapStates::InvoiceFailedToPay),
            "transaction.claimed" => Ok(SubSwapStates::TransactionClaimed),
            "transaction.claim.pending" => Ok(SubSwapStates::TransactionClaimPending),
            "transaction.lockupFailed" => Ok(SubSwapStates::TransactionLockupFailed),
            "swap.expired" => Ok(SubSwapStates::SwapExpired),
            _ => Err(()),
        }
    }
}

/// States for a reverse swap.
///
/// See <https://docs.boltz.exchange/v/api/lifecycle#reverse-submarine-swaps>
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum RevSwapStates {
    /// Initial state of a newly created Reverse Submarine Swap.
    #[serde(rename = "swap.created")]
    Created,
    /// Optional and currently not enabled on Boltz. If Boltz requires prepaying miner fees via a
    /// separate Lightning invoice, this state is set when the miner fee invoice was successfully paid.
    #[serde(rename = "minerfee.paid")]
    MinerFeePaid,
    /// Boltz's lockup transaction is found in the mempool which will only happen after the user
    /// paid the Lightning hold invoice.
    #[serde(rename = "transaction.mempool")]
    TransactionMempool,
    /// The lockup transaction was included in a block. This state is skipped, if the client
    /// optionally accepts the transaction without confirmation. Boltz broadcasts chain transactions
    /// non-RBF only.
    #[serde(rename = "transaction.confirmed")]
    TransactionConfirmed,
    /// The transaction claiming onchain was broadcast by the user's client and Boltz used the
    /// preimage of this transaction to settle the Lightning invoice. This is the final status of a
    /// successful Reverse Submarine Swap.
    #[serde(rename = "invoice.settled")]
    InvoiceSettled,
    /// Set when the invoice of Boltz expired and pending HTLCs are cancelled. Boltz invoices
    /// currently expire after 50% of the swap timeout window.
    #[serde(rename = "invoice.expired")]
    InvoiceExpired,
    /// This is the final status of a swap, if the swap expires without the lightning invoice being paid.
    #[serde(rename = "swap.expired")]
    SwapExpired,
    /// Set in the unlikely event that Boltz is unable to send the agreed amount of onchain coins
    /// after the user set up the payment to the provided Lightning invoice. If this happens, the
    /// pending Lightning HTLC will also be cancelled. The Lightning bitcoin automatically bounce
    /// back to the user, no further action or refund is required and the user didn't pay any fees.
    #[serde(rename = "transaction.failed")]
    TransactionFailed,
    /// This is the final status of a swap, if the user successfully set up the Lightning payment
    /// and Boltz successfully locked up coins onchain, but the Boltz API Client did not claim
    /// the locked oncahin coins before swap expiry. In this case, Boltz will also automatically refund
    /// its own locked onchain coins and the Lightning payment is cancelled.
    /// The taker locked nothing on-chain; this is the maker's lockup, not a taker refund.
    #[serde(rename = "transaction.refunded")]
    TransactionRefunded,
    /// The maker's refund of its own lockup is confirmed. The taker has no
    /// on-chain deposit in a reverse swap.
    #[serde(rename = "transaction.refunded.confirmed")]
    TransactionRefundedConfirmed,
    /// Not emitted. Accepted so a client that sees it treats it as the maker
    /// reclaiming its own lockup, the same as [`Self::TransactionRefundedConfirmed`].
    #[serde(rename = "transaction.refunded.mempool")]
    TransactionRefundedMempool,
}

impl Display for RevSwapStates {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            RevSwapStates::Created => "swap.created".to_string(),
            RevSwapStates::MinerFeePaid => "minerfee.paid".to_string(),
            RevSwapStates::TransactionMempool => "transaction.mempool".to_string(),
            RevSwapStates::TransactionConfirmed => "transaction.confirmed".to_string(),
            RevSwapStates::InvoiceSettled => "invoice.settled".to_string(),
            RevSwapStates::InvoiceExpired => "invoice.expired".to_string(),
            RevSwapStates::SwapExpired => "swap.expired".to_string(),
            RevSwapStates::TransactionFailed => "transaction.failed".to_string(),
            RevSwapStates::TransactionRefunded => "transaction.refunded".to_string(),
            RevSwapStates::TransactionRefundedConfirmed => {
                "transaction.refunded.confirmed".to_string()
            }
            RevSwapStates::TransactionRefundedMempool => "transaction.refunded.mempool".to_string(),
        };
        write!(f, "{str}")
    }
}

impl FromStr for RevSwapStates {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "swap.created" => Ok(RevSwapStates::Created),
            "minerfee.paid" => Ok(RevSwapStates::MinerFeePaid),
            "transaction.mempool" => Ok(RevSwapStates::TransactionMempool),
            "transaction.confirmed" => Ok(RevSwapStates::TransactionConfirmed),
            "invoice.settled" => Ok(RevSwapStates::InvoiceSettled),
            "invoice.expired" => Ok(RevSwapStates::InvoiceExpired),
            "swap.expired" => Ok(RevSwapStates::SwapExpired),
            "transaction.failed" => Ok(RevSwapStates::TransactionFailed),
            "transaction.refunded" => Ok(RevSwapStates::TransactionRefunded),
            "transaction.refunded.confirmed" => Ok(RevSwapStates::TransactionRefundedConfirmed),
            "transaction.refunded.mempool" => Ok(RevSwapStates::TransactionRefundedMempool),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum ChainSwapStates {
    /// The initial state of the chain swap.
    #[serde(rename = "swap.created")]
    Created,
    /// The server has rejected a 0-conf transaction for this swap.
    #[serde(rename = "transaction.zeroconf.rejected")]
    TransactionZeroConfRejected,
    /// The lockup transaction of the client was found in the mempool.
    #[serde(rename = "transaction.mempool")]
    TransactionMempool,
    /// The lockup transaction of the client was confirmed in a block. When the server accepts 0-conf,
    /// for the lockup transaction, this state is skipped.
    #[serde(rename = "transaction.confirmed")]
    TransactionConfirmed,
    /// The lockup transaction of the server has been broadcast.
    #[serde(rename = "transaction.server.mempool")]
    TransactionServerMempool,
    /// The lockup transaction of the server has been included in a block.
    #[serde(rename = "transaction.server.confirmed")]
    TransactionServerConfirmed,
    /// A cooperative taproot claim transaction has been broadcast but is not yet confirmed.
    #[serde(rename = "transaction.claim.pending")]
    TransactionClaimPending,
    /// The server claimed the coins that the client locked.
    #[serde(rename = "transaction.claimed")]
    TransactionClaimed,
    /// Indicates the lockup failed, which is usually because the user sent too little.
    #[serde(rename = "transaction.lockupFailed")]
    TransactionLockupFailed,
    /// This is the final status of a swap, if the swap expires without a chain bitcoin transaction.
    #[serde(rename = "swap.expired")]
    SwapExpired,
    /// Set in the unlikely event that Boltz is unable to lock the agreed amount of chain bitcoin.
    /// The user needs to submit a refund transaction to reclaim the chain bitcoin if bitcoin were
    /// already sent.
    #[serde(rename = "transaction.failed")]
    TransactionFailed,
    /// If the user and Boltz both successfully locked up bitcoin on the chain, but the user did not
    /// claim the locked chain bitcoin until swap expiry, Boltz will automatically refund its own locked
    /// chain bitcoin. This is the maker's lockup, not the taker's deposit: the
    /// taker's lockup is still refundable while it is unspent.
    #[serde(rename = "transaction.refunded")]
    TransactionRefunded,
    /// The maker's refund of its own lockup is confirmed. The taker's lockup
    /// is unchanged.
    #[serde(rename = "transaction.refunded.confirmed")]
    TransactionRefundedConfirmed,
    /// Not emitted. Accepted so a client that sees it treats it as the maker
    /// reclaiming its own lockup, the same as [`Self::TransactionRefundedConfirmed`].
    #[serde(rename = "transaction.refunded.mempool")]
    TransactionRefundedMempool,
}

impl Display for ChainSwapStates {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            ChainSwapStates::Created => "swap.created".to_string(),
            ChainSwapStates::TransactionZeroConfRejected => {
                "transaction.zeroconf.rejected".to_string()
            }
            ChainSwapStates::TransactionMempool => "transaction.mempool".to_string(),
            ChainSwapStates::TransactionConfirmed => "transaction.confirmed".to_string(),
            ChainSwapStates::TransactionServerMempool => "transaction.server.mempool".to_string(),
            ChainSwapStates::TransactionServerConfirmed => {
                "transaction.server.confirmed".to_string()
            }
            ChainSwapStates::TransactionClaimPending => "transaction.claim.pending".to_string(),
            ChainSwapStates::TransactionClaimed => "transaction.claimed".to_string(),
            ChainSwapStates::TransactionLockupFailed => "transaction.lockupFailed".to_string(),
            ChainSwapStates::SwapExpired => "swap.expired".to_string(),
            ChainSwapStates::TransactionFailed => "transaction.failed".to_string(),
            ChainSwapStates::TransactionRefunded => "transaction.refunded".to_string(),
            ChainSwapStates::TransactionRefundedConfirmed => {
                "transaction.refunded.confirmed".to_string()
            }
            ChainSwapStates::TransactionRefundedMempool => {
                "transaction.refunded.mempool".to_string()
            }
        };
        write!(f, "{str}")
    }
}

impl FromStr for ChainSwapStates {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "swap.created" => Ok(ChainSwapStates::Created),
            "transaction.zeroconf.rejected" => Ok(ChainSwapStates::TransactionZeroConfRejected),
            "transaction.mempool" => Ok(ChainSwapStates::TransactionMempool),
            "transaction.confirmed" => Ok(ChainSwapStates::TransactionConfirmed),
            "transaction.server.mempool" => Ok(ChainSwapStates::TransactionServerMempool),
            "transaction.server.confirmed" => Ok(ChainSwapStates::TransactionServerConfirmed),
            "transaction.claim.pending" => Ok(ChainSwapStates::TransactionClaimPending),
            "transaction.claimed" => Ok(ChainSwapStates::TransactionClaimed),
            "transaction.lockupFailed" => Ok(ChainSwapStates::TransactionLockupFailed),
            "swap.expired" => Ok(ChainSwapStates::SwapExpired),
            "transaction.failed" => Ok(ChainSwapStates::TransactionFailed),
            "transaction.refunded" => Ok(ChainSwapStates::TransactionRefunded),
            "transaction.refunded.confirmed" => Ok(ChainSwapStates::TransactionRefundedConfirmed),
            "transaction.refunded.mempool" => Ok(ChainSwapStates::TransactionRefundedMempool),
            _ => Err(()),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum SwapType {
    Submarine,
    ReverseSubmarine,
    Chain,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum OrderSide {
    Buy,
    Sell,
}

impl Display for OrderSide {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            OrderSide::Buy => "buy",
            OrderSide::Sell => "sell",
        };
        f.write_str(str)
    }
}

impl FromStr for OrderSide {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "buy" => Ok(OrderSide::Buy),
            "sell" => Ok(OrderSide::Sell),
            _ => Err(()),
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct GetFeeEstimationResponse {
    #[serde(rename = "BTC")]
    pub btc: f64,
    #[serde(rename = "L-BTC")]
    pub lbtc: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateBolt12OfferRequest {
    pub offer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBolt12OfferRequest {
    pub offer: String,
    /// The updated webhook URL.
    /// Setting to None will remove the webhook URL from the registered Offer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The schnorr signature of the SHA256 hash of the webhook URL or "UPDATE" when None
    pub signature: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MagicRoutingHint {
    pub bip21: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetBolt12FetchRequest {
    /// The offer to fetch an invoice for
    pub offer: String,
    /// The amount to pay, in satoshi
    pub amount: u64,
    /// The optional payer note
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetBolt12FetchResponse {
    /// BOLT12 invoice
    pub invoice: String,
    /// The invoice magic routing hint
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magic_routing_hint: Option<MagicRoutingHint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetBolt12ParamsResponse {
    /// Minimum CLTV value
    pub min_cltv: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    /// The public key
    pub public_key: secp256k1::PublicKey,
    /// The public URIs
    pub uris: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetNodesResponse {
    #[serde(rename = "BTC")]
    pub btc: HashMap<String, Node>,
}

impl GetNodesResponse {
    /// Get the BTC LND node data from the response.
    /// Returns None if not found.
    pub fn get_btc_lnd_node(&self) -> Option<Node> {
        self.btc.get("LND").cloned()
    }

    /// Get the BTC CLN node data from the response.
    /// Returns None if not found.
    pub fn get_btc_cln_node(&self) -> Option<Node> {
        self.btc.get("CLN").cloned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetQuoteResponse {
    /// Server lockup amount, in sat
    pub amount: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct TransactionResponse {
    pub id: String,
    pub hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct TransactionOut {
    pub id: String,
    pub vout: u32,
}

/// Open JSON audit payload, exposed as JSON text by the native bindings.
pub type SwapEventData = serde_json::Value;

/// One entry of a swap's history, as served in [`GetSwapResponse::events`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct SwapEvent {
    /// What happened, e.g. `invoice_issued`, `expired`.
    pub kind: String,
    /// Unix seconds.
    pub ts: i64,
    /// Maker payment audit details. Consumers must narrow this open JSON value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    pub data: Option<SwapEventData>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct GetSwapResponse {
    pub status: String,
    pub zero_conf_rejected: Option<bool>,
    pub transaction: Option<TransactionResponse>,
    /// Everything below is optional: the KaleidoSwap maker serves all of it,
    /// a Boltz server only some of it. An unmodelled field is dropped by
    /// serde, and callers were getting back `status` alone with no way to see
    /// what a swap had done or why it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// `submarine` / `reverse` / `chain`. Named around the `type` keyword.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub swap_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// Detail on why the swap failed, as text. A server may send it as a
    /// string or as a JSON object (Boltz sends `{"expected", "actual"}` for an
    /// amount mismatch); an object is kept as its compact JSON text, so the
    /// shape of this one field never fails the whole status.
    #[serde(
        default,
        with = "string_or_json_text",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "typescript", ts(as = "Option<String>"))]
    pub failure_details: Option<String>,
    /// The swap's history, oldest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<SwapEvent>>,
    /// Direct payout progress on maker pay-through swaps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payout: Option<SwapPayoutStatus>,
}

/// An optional text field that reads a JSON string as itself, `null` as
/// `None`, and any other JSON value as its compact JSON text. It is written
/// back out as a plain string.
mod string_or_json_text {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    pub fn serialize<S: Serializer>(
        text: &Option<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        text.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        Ok(match Option::<Value>::deserialize(deserializer)? {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text),
            Some(other) => Some(other.to_string()),
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct SwapPayoutStatus {
    pub mode: String,
    pub destination: String,
    pub layer: Option<String>,
    pub reference: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

    // Every test below that drives a live third-party API is native-only.
    //
    // Their value is proving this crate still parses what a real maker sends,
    // and the native job proves exactly that. Running them under `wasm-pack
    // test` adds a browser between the assertion and the answer, and that
    // browser brings failure modes the SDK does not control: the maker sends no
    // CORS headers, and against a blackholed host the tests stopped reporting
    // entirely — `wasm-bindgen-test` gave up with "failed to detect test as
    // having been run", which names no assertion and points at no line. A
    // 10-second `reqwest` timeout did not settle it, and reqwest does arm a
    // real `AbortController` on wasm, so the remaining cause is in the browser
    // rather than anywhere a change here would reach.
    //
    // Keeping them on wasm therefore bought no coverage the native job lacks
    // and handed a third party's uptime a veto over the browser job — the exact
    // failure this whole helper exists to remove. The wasm-specific surface is
    // covered by the tests that do not leave the machine.

    /// The skip-or-fail decision, and the bound that makes "absent" decidable,
    /// both live in [`crate::util::live_test`]: the Electrum tests need the same
    /// two outcomes, and one copy is what keeps the two transports agreeing on
    /// what an outage is.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    use crate::util::live_test::{live, LIVE_API_TIMEOUT};

    /// A client for a live third-party API, bounded by [`LIVE_API_TIMEOUT`].
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    fn live_client(base_url: &str) -> BoltzApiClientV2 {
        BoltzApiClientV2::new(base_url.to_string(), Some(LIVE_API_TIMEOUT)).unwrap()
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_get_fee_estimation() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let result = client.get_fee_estimation().await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_fee_estimation");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_get_height() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let result = client.get_height().await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_height");
    }

    // Hits the live mainnet swap/restore endpoint with the swap-master xpub
    // derived from a known wallet mnemonic, and prints what boltz returns.
    // Run: cargo test test_swap_restore_endpoint_print -- --nocapture
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_swap_restore_endpoint_print() {
        let wallet_mnemonic =
            "slogan prevent affair connect autumn crop together earn track ribbon horn copy";
        let swap_master_key =
            crate::util::secrets::SwapMasterKey::new(wallet_mnemonic, None, Network::Mainnet)
                .unwrap();
        let xpub = swap_master_key.get_master_xpub().to_string();
        println!("SWAP_RESTORE_TEST xpub: {xpub}");

        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let Some(responses) = live(
            client
                .post_swap_restore(&xpub, Some("m".to_string()), Some(100))
                .await,
            BOLTZ_MAINNET_URL_V2,
            "post_swap_restore",
        ) else {
            return;
        };
        println!("SWAP_RESTORE_TEST returned {} swaps", responses.len());
        for r in &responses {
            println!(
                "SWAP_RESTORE_TEST   {} type={:?} status={} {}->{}",
                r.id, r.swap_type, r.status, r.from, r.to
            );
        }
    }

    // Creates a fresh BTC->L-BTC chain swap at swap-key indexes 0 (refund) and
    // 1 (claim) using the seed's xpub-derived keys, then immediately calls
    // swap/restore (and swap/restore/index) with the same xpub to see whether
    // boltz matches the just-registered leaf pubkeys.
    // Run: cargo test test_create_chain_then_restore -- --nocapture
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_create_chain_then_restore() {
        use crate::util::secrets::{Preimage, SwapMasterKey};
        let wallet_mnemonic =
            "slogan prevent affair connect autumn crop together earn track ribbon horn copy";
        let smk = SwapMasterKey::new(wallet_mnemonic, None, Network::Mainnet).unwrap();
        let xpub = smk.get_master_xpub().to_string();
        let refund_kps = smk.derive_swapkey(0).unwrap();
        let claim_kps = smk.derive_swapkey(1).unwrap();
        let refund_public_key = PublicKey {
            inner: refund_kps.public_key(),
            compressed: true,
        };
        let claim_public_key = PublicKey {
            inner: claim_kps.public_key(),
            compressed: true,
        };
        let preimage = Preimage::from_swap_key(&claim_kps);
        println!("CREATE_RESTORE xpub         : {xpub}");
        println!("CREATE_RESTORE refund pubkey: {refund_public_key} (index 0)");
        println!("CREATE_RESTORE claim pubkey : {claim_public_key} (index 1)");

        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let req = CreateChainRequest {
            from: "BTC".to_string(),
            to: "L-BTC".to_string(),
            preimage_hash: preimage.sha256,
            claim_public_key: Some(claim_public_key),
            refund_public_key: Some(refund_public_key),
            user_lock_amount: Some(100_000),
            server_lock_amount: None,
            pair_hash: None,
            referral_id: None,
            webhook: None,
            claim_fee_output: None,
        };
        let created = client.post_chain_req(req).await;
        match &created {
            Ok(resp) => println!("CREATE_RESTORE created chain swap: {}", resp.id),
            Err(e) => println!("CREATE_RESTORE create FAILED: {e:?}"),
        }
        let created_id = created.ok().map(|r| r.id);

        match client
            .post_swap_restore_index(&xpub, Some("m".to_string()), Some(100))
            .await
        {
            Ok(idx) => println!("CREATE_RESTORE restore/index for xpub = {}", idx.index),
            Err(e) => println!("CREATE_RESTORE restore/index FAILED: {e:?}"),
        }

        let Some(responses) = live(
            client
                .post_swap_restore(&xpub, Some("m".to_string()), Some(100))
                .await,
            BOLTZ_MAINNET_URL_V2,
            "post_swap_restore",
        ) else {
            return;
        };
        println!("CREATE_RESTORE restore returned {} swaps", responses.len());
        for r in &responses {
            let ck = r
                .claim_details
                .as_ref()
                .map(|d| d.key_index as i64)
                .unwrap_or(-1);
            let rk = r
                .refund_details
                .as_ref()
                .map(|d| d.key_index as i64)
                .unwrap_or(-1);
            println!(
                "CREATE_RESTORE   {} type={:?} status={} {}->{} claimIdx={} refundIdx={}",
                r.id, r.swap_type, r.status, r.from, r.to, ck, rk
            );
        }
        if let Some(id) = created_id {
            let found = responses.iter().any(|r| r.id == id);
            println!("CREATE_RESTORE just-created swap {id} found in restore: {found}");
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_get_submarine_pairs() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let result = client.get_submarine_pairs().await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_submarine_pairs");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_get_reverse_pairs() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let result = client.get_reverse_pairs().await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_reverse_pairs");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_get_chain_pairs() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let result = client.get_chain_pairs().await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_chain_pairs");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    #[ignore]
    async fn test_get_submarine_claim_tx_details() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let id = "G6c6GJJY8eXz".to_string();
        let result = client.get_submarine_claim_tx_details(&id).await;
        live(
            result,
            BOLTZ_MAINNET_URL_V2,
            "get_submarine_claim_tx_details",
        );
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    #[ignore]
    async fn test_get_chain_claim_tx_details() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let id = "3BIJf8UqGaSC".to_string();
        let result = client.get_chain_claim_tx_details(&id).await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_chain_claim_tx_details");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    #[ignore]
    async fn test_get_reverse_tx() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let id = "G6c6GJJY8eXz";
        let result = client.get_reverse_tx(id).await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_reverse_tx");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    #[ignore]
    async fn test_get_submarine_tx() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let id = "G6c6GJJY8eXz";
        let result = client.get_submarine_tx(id).await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_submarine_tx");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    #[ignore = "reads a fixed Boltz mainnet swap id, which Boltz no longer keeps; run with --ignored and a current id"]
    async fn test_get_chain_txs() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let id = "G6c6GJJY8eXz";
        let result = client.get_chain_txs(id).await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_chain_txs");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    #[ignore = "reads a fixed Boltz mainnet swap id, which Boltz no longer keeps; run with --ignored and a current id"]
    async fn test_get_swap() {
        let client = live_client(BOLTZ_MAINNET_URL_V2);
        let id = "G6c6GJJY8eXz";
        let result = client.get_swap(id).await;
        live(result, BOLTZ_MAINNET_URL_V2, "get_swap");
    }

    // The same read-only routes against the KaleidoSwap signet maker.
    //
    // These are not a replacement for the Boltz coverage above and must not
    // become one. This client's contract is that it speaks to both a
    // KaleidoSwap maker and an upstream Boltz maker, so each side needs its own
    // witness: the Boltz tests are what would catch upstream schema drift, and
    // these are what catch drift in the maker we operate. Losing either leaves
    // half the contract untested.
    //
    // Signet, not mainnet, because nothing here needs real value to prove a
    // response parses.
    //
    // Native only, and not because of the runner: as of writing the signet
    // maker returns no `Access-Control-Allow-Origin` on these routes and
    // answers `OPTIONS` with `405`, so a browser `fetch` cannot read the
    // response. Under `wasm-pack test` every one of these could only ever
    // reach `live`'s unreachable branch and skip, which would read as coverage
    // while proving nothing. The cfg records why instead of leaving a run of
    // SKIPPED lines to be rediscovered. A browser consumer hits the same wall,
    // so if that changes on the maker, drop the cfg.

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_kaleidoswap_signet_get_height() {
        let client = live_client(KALEIDOSWAP_SIGNET_URL_V2);
        let result = client.get_height().await;
        live(result, KALEIDOSWAP_SIGNET_URL_V2, "signet get_height");
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_kaleidoswap_signet_get_fee_estimation() {
        let client = live_client(KALEIDOSWAP_SIGNET_URL_V2);
        let result = client.get_fee_estimation().await;
        live(
            result,
            KALEIDOSWAP_SIGNET_URL_V2,
            "signet get_fee_estimation",
        );
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_kaleidoswap_signet_get_submarine_pairs() {
        let client = live_client(KALEIDOSWAP_SIGNET_URL_V2);
        let result = client.get_submarine_pairs().await;
        live(
            result,
            KALEIDOSWAP_SIGNET_URL_V2,
            "signet get_submarine_pairs",
        );
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_kaleidoswap_signet_get_reverse_pairs() {
        let client = live_client(KALEIDOSWAP_SIGNET_URL_V2);
        let result = client.get_reverse_pairs().await;
        live(
            result,
            KALEIDOSWAP_SIGNET_URL_V2,
            "signet get_reverse_pairs",
        );
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[macros::async_test]
    async fn test_kaleidoswap_signet_get_chain_pairs() {
        let client = live_client(KALEIDOSWAP_SIGNET_URL_V2);
        let result = client.get_chain_pairs().await;
        live(result, KALEIDOSWAP_SIGNET_URL_V2, "signet get_chain_pairs");
    }
}
