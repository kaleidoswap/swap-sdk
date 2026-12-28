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

use crate::kaleido::{ApiKey, MakerAttribution, API_KEY_HEADER, ATTRIBUTION_HEADER};
use crate::network::{BitcoinChain, Currency, LiquidChain, Network};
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

fn check_limits_within(maximal: u64, minimal: u64, output_amount: u64) -> Result<(), Error> {
    if output_amount < minimal {
        return Err(Error::Protocol(format!(
            "Output amount is below minimum {minimal}"
        )));
    }
    if output_amount > maximal {
        return Err(Error::Protocol(format!(
            "Output amount is above maximum {maximal}"
        )));
    }
    Ok(())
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

/// How many routes of each kind a client keeps cards for, and how many cards
/// for each. Past the second, the cards the maker stopped serving longest ago
/// go first. A read serves one card a route, so other routes never push a
/// card out.
const MAX_RETAINED_ROUTES: usize = 256;
const MAX_RETAINED_CARDS_PER_ROUTE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PairCardKey {
    from: String,
    to: String,
    hash: String,
}

#[derive(Debug)]
struct RetainedPairCard<P> {
    /// `None` once the maker served other terms under the same hash.
    card: Option<P>,
    /// The read that last served it.
    last_read: u64,
}

/// A pair card as a client retains it. A maker moves the limits with its
/// inventory and the miner fees with the chain without a new `hash`; every
/// other field is fixed by the hash.
trait PairCard: Clone + PartialEq {
    fn hash(&self) -> &str;
    fn copy_live_values(&mut self, from: &Self);

    fn same_terms(&self, other: &Self) -> bool {
        let mut card = self.clone();
        card.copy_live_values(other);
        card == *other
    }
}

macro_rules! impl_pair_card {
    ($($pair:ty),+) => {$(
        impl PairCard for $pair {
            fn hash(&self) -> &str {
                &self.hash
            }
            fn copy_live_values(&mut self, from: &Self) {
                self.limits = from.limits.clone();
                self.fees.miner_fees = from.fees.miner_fees.clone();
            }
        }
    )+};
}

impl_pair_card!(SubmarinePair, ReversePair, ChainPair);

#[derive(Debug, Default)]
struct RetainedPairCards {
    submarine: HashMap<PairCardKey, RetainedPairCard<SubmarinePair>>,
    reverse: HashMap<PairCardKey, RetainedPairCard<ReversePair>>,
    chain: HashMap<PairCardKey, RetainedPairCard<ChainPair>>,
    reads: u64,
}

impl RetainedPairCards {
    fn remember<P: PairCard>(
        retained: &mut HashMap<PairCardKey, RetainedPairCard<P>>,
        pairs: &HashMap<String, HashMap<String, P>>,
        read: u64,
        kind: &str,
    ) -> Result<(), Error> {
        let mut routes: HashSet<(&str, &str)> = retained
            .keys()
            .map(|key| (key.from.as_str(), key.to.as_str()))
            .collect();
        for (from, pairs) in pairs {
            routes.extend(pairs.keys().map(|to| (from.as_str(), to.as_str())));
        }
        if routes.len() > MAX_RETAINED_ROUTES {
            return Err(Error::Protocol(format!(
                "Too many distinct {kind} routes were served by this maker"
            )));
        }
        for (from, pairs) in pairs {
            for (to, pair) in pairs {
                let key = PairCardKey {
                    from: from.clone(),
                    to: to.clone(),
                    hash: pair.hash().to_owned(),
                };
                let entry = retained.entry(key).or_insert_with(|| RetainedPairCard {
                    card: Some(pair.clone()),
                    last_read: read,
                });
                entry.last_read = read;
                entry.card = entry
                    .card
                    .take()
                    .filter(|card| card.same_terms(pair))
                    .map(|_| pair.clone());
            }
        }
        for (from, pairs) in pairs {
            for to in pairs.keys() {
                let route = || {
                    retained
                        .iter()
                        .filter(|(key, _)| key.from == *from && key.to == *to)
                };
                if route().count() > MAX_RETAINED_CARDS_PER_ROUTE {
                    let oldest = route()
                        .min_by_key(|(_, entry)| entry.last_read)
                        .map(|(key, _)| key.clone());
                    oldest.and_then(|key| retained.remove(&key));
                }
            }
        }
        Ok(())
    }

    fn accepted<P: Clone>(
        retained: &HashMap<PairCardKey, RetainedPairCard<P>>,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
        kind: &str,
    ) -> Result<Option<P>, Error> {
        let Some(pair_hash) = pair_hash else {
            return Ok(None);
        };
        let key = PairCardKey {
            from: from.to_owned(),
            to: to.to_owned(),
            hash: pair_hash.to_owned(),
        };
        match retained.get(&key) {
            Some(RetainedPairCard {
                card: Some(pair), ..
            }) => Ok(Some(pair.clone())),
            Some(_) => Err(Error::Protocol(format!(
                "The maker served different {kind} pair cards with the same pairHash"
            ))),
            None => Err(Error::Protocol(format!(
                "No retained {kind} pair card matches pairHash; fetch the pair card with this client before creating the swap"
            ))),
        }
    }

    fn remember_submarine(&mut self, pairs: &GetSubmarinePairsResponse) -> Result<(), Error> {
        self.reads += 1;
        Self::remember(&mut self.submarine, &pairs.pairs, self.reads, "submarine")
    }

    fn remember_reverse(&mut self, pairs: &GetReversePairsResponse) -> Result<(), Error> {
        self.reads += 1;
        Self::remember(&mut self.reverse, &pairs.pairs, self.reads, "reverse")
    }

    fn remember_chain(&mut self, pairs: &GetChainPairsResponse) -> Result<(), Error> {
        self.reads += 1;
        Self::remember(&mut self.chain, &pairs.pairs, self.reads, "chain")
    }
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

/// Resolve a pair card within a caller-retained response snapshot. `None` when
/// no `pair_hash` was pinned (the response is then a fresh quote); otherwise
/// the card in this snapshot has to carry exactly that hash. This does not turn
/// a later response into the snapshot the caller originally accepted.
fn accepted_pair<'a, P>(
    pair: Option<&'a P>,
    hash_of: impl Fn(&P) -> &str,
    pair_hash: Option<&str>,
    kind: &str,
) -> Result<Option<&'a P>, Error> {
    let Some(pair_hash) = pair_hash else {
        return Ok(None);
    };
    match pair {
        Some(pair) if hash_of(pair) == pair_hash => Ok(Some(pair)),
        Some(_) => Err(Error::Protocol(format!(
            "The served {kind} pair no longer matches the accepted pairHash; fetch the pair card again"
        ))),
        None => Err(Error::Protocol(format!(
            "The maker serves no {kind} pair for the accepted pairHash"
        ))),
    }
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

fn require_pair_asset_context(
    asset_id: Option<&str>,
    fee_asset_id: Option<&str>,
    pair: &str,
) -> Result<LiquidAssetContext, Error> {
    LiquidAssetContext::from_asset_ids(asset_id, fee_asset_id)?.ok_or_else(|| {
        Error::Protocol(format!(
            "{pair} must provide both the swap and fee asset ids"
        ))
    })
}

/// Whether two URLs share an origin — scheme, host and effective port.
///
/// The unit a credential is scoped to. A different port on the same host is a
/// different server, and `http` to a host is a different server from `https` to
/// it, so neither is folded away here.
pub(crate) fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether a *single* hop from `sent_to` to `came_from` made an HTTP client strip
/// [`API_KEY_HEADER`] on the way.
///
/// Deliberately *not* [`same_origin`]. `reqwest` compares host and effective
/// port and ignores the scheme entirely, so this mirrors that rule rather than
/// the stricter one the SDK uses to decide what counts as the maker. The gap
/// between the two is `https://h` → `http://h:443`, where the key is re-sent in
/// the clear.
///
/// "Single" is the load-bearing word, and the reason the caller of this cannot
/// promise the key stayed put. `reqwest` applies its rule to each hop against
/// the one before it (`remove_sensitive_headers(headers, next, previous)`),
/// while a [`reqwest::Response`] carries only the URL the chain *ended* at — no
/// hop list, no `redirected` flag, on either target. So `https://maker` →
/// `http://maker:443` → `https://elsewhere` ends somewhere this returns `true`
/// for, having leaked the key in the clear on the first hop.
fn redirect_strips_api_key(sent_to: &reqwest::Url, came_from: &reqwest::Url) -> bool {
    sent_to.host_str() != came_from.host_str()
        || sent_to.port_or_known_default() != came_from.port_or_known_default()
}

/// What a caller should do about the partner key after a redirect off
/// the maker. See [`BoltzApiClientV2::reject_credential_leaking_redirect`].
///
/// Neither branch claims more than the SDK can see, which is the origin the
/// response came back from and nothing about how it got there — see
/// [`redirect_strips_api_key`]. So the reassuring branch is scoped to the hop it
/// can actually account for, and names the chain it cannot: an intermediate hop
/// that changed only the scheme would have kept the key, and a partner told
/// flatly that there was nothing to revoke would leave a leaked permanent
/// credential live.
fn api_key_redirect_advice(sent_to: &reqwest::Url, came_from: &reqwest::Url) -> String {
    if redirect_strips_api_key(sent_to, came_from) {
        return format!(
            "; the response came back from a different host or port, so a direct hop \
             there dropped {API_KEY_HEADER} and the partner key did not \
             travel — but nothing this response says came from the maker. If the \
             maker answered with a chain of redirects rather than one, an earlier hop \
             could have changed only the scheme and kept the key: this SDK sees only \
             where the chain ended, so treat the key as exposed unless you can rule \
             that out"
        );
    }
    "; the redirect changed only the scheme, which native HTTP clients do not treat \
     as cross-origin — assume the partner key reached that host, in the \
     clear if the hop was to http, and revoke it"
        .to_string()
}

/// The `/v2` routes that create a swap, relative to the client's base URL —
/// the ones the maker attributes. The corridor's `POST /v1/swap` is the fifth;
/// it hangs off the origin rather than `/v2`, so
/// `BoltzApiClientV2::is_swap_creation` checks it separately.
const SWAP_CREATION_ENDPOINTS: [&str; 4] =
    ["swap/submarine", "swap/reverse", "swap/chain", "swap/pay"];

/// A maker's answer, read within the transport limit as it arrived: the
/// status, the URL the request ended at, the headers and the body text.
///
/// One shape on both targets. Native fills it from a [`reqwest::Response`];
/// the browser from the [`web_sys::Response`] of a `fetch` that
/// [`BoltzApiClientV2::send`] issued itself, so that the redirect policy and
/// body-size policy are the SDK's on both. Every caller reads the body, and
/// reading it here keeps the per-request deadline covering the whole exchange.
#[derive(Debug)]
pub(crate) struct MakerResponse {
    status: reqwest::StatusCode,
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    body: String,
}

impl MakerResponse {
    pub fn status(&self) -> reqwest::StatusCode {
        self.status
    }

    /// The URL the response came from. With redirects refused it is the one
    /// the request was addressed to; a caller-supplied native client that
    /// follows them may end elsewhere, which
    /// [`BoltzApiClientV2::reject_credential_leaking_redirect`] reports.
    pub fn url(&self) -> &reqwest::Url {
        &self.url
    }

    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        &self.headers
    }

    pub fn into_text(self) -> String {
        self.body
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    async fn from_reqwest(response: reqwest::Response) -> Result<Self, Error> {
        let status = response.status();
        let url = response.url().clone();
        let headers = response.headers().clone();
        let body =
            response_body::reqwest_text(response, MAKER_RESPONSE_BODY_LIMIT, "maker").await?;
        Ok(Self {
            status,
            url,
            headers,
            body,
        })
    }

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    async fn from_browser(
        response: web_sys::Response,
        sent_to: reqwest::Url,
    ) -> Result<Self, Error> {
        let failure = |cause: wasm_bindgen::JsValue| fetch_failure(&sent_to, cause);
        let status = reqwest::StatusCode::from_u16(response.status()).map_err(|_| {
            Error::Protocol(format!(
                "the maker at {sent_to} answered with HTTP status {}, which is not one",
                response.status()
            ))
        })?;
        // `Response.url` is the final URL of the fetch, or empty for a
        // synthetic response; an empty one is read as "where it was sent".
        let url = match response.url() {
            url if url.is_empty() => sent_to.clone(),
            url => reqwest::Url::parse(&url)?,
        };
        let mut headers = reqwest::header::HeaderMap::new();
        // The browser exposes only the headers CORS lets this origin read; the
        // rest are absent here as they are absent to any script on the page.
        for entry in js_sys::try_iter(&response.headers().entries())
            .map_err(failure)?
            .into_iter()
            .flatten()
        {
            let entry = entry.map_err(failure)?;
            let pair = js_sys::Array::from(&entry);
            let (Some(name), Some(value)) = (pair.get(0).as_string(), pair.get(1).as_string())
            else {
                continue;
            };
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.append(name, value);
            }
        }
        let body =
            response_body::browser_text(&response, MAKER_RESPONSE_BODY_LIMIT, "maker", failure)
                .await?;
        Ok(Self {
            status,
            url,
            headers,
            body,
        })
    }
}

/// Owns a fetch's `AbortController` and aborts it on drop, so an exchange that
/// is abandoned — by its deadline or by the caller dropping the future — does
/// not keep running in the browser.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
struct AbortOnDrop(web_sys::AbortController);

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The browser's `fetch` request for a maker request reqwest has built:
/// method, URL, headers and body carried over, `redirect: "error"` set.
///
/// `redirect: "error"` is what keeps a credential on the maker's origin. The
/// browser rejects the fetch at the first `3xx` instead of following it, so
/// [`SWAP_AUTH_HEADER`] — a custom header, which `fetch` does *not* strip on a
/// cross-origin hop the way it strips `Authorization` — never leaves for the
/// host a `Location` names. No `credentials` mode is set: the maker API uses
/// no cookies, and the default (`same-origin`) attaches none cross-origin.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn browser_fetch_request(
    request: &reqwest::Request,
) -> Result<(web_sys::Request, AbortOnDrop), Error> {
    let url = request.url();
    let failure = |cause: wasm_bindgen::JsValue| fetch_failure(url, cause);
    let abort = AbortOnDrop(web_sys::AbortController::new().map_err(failure)?);
    let init = web_sys::RequestInit::new();
    init.set_method(request.method().as_str());
    init.set_redirect(web_sys::RequestRedirect::Error);
    init.set_signal(Some(&abort.0.signal()));
    let headers = web_sys::Headers::new().map_err(failure)?;
    for (name, value) in request.headers() {
        let value = value.to_str().map_err(|_| {
            Error::Protocol(format!(
                "header {name} is not text and cannot be sent by a browser"
            ))
        })?;
        headers.append(name.as_str(), value).map_err(failure)?;
    }
    init.set_headers(&headers);
    if let Some(body) = request.body() {
        let bytes = body.as_bytes().ok_or_else(|| {
            Error::Protocol(format!(
                "a streaming body cannot be sent to {url} from a browser"
            ))
        })?;
        init.set_body(&js_sys::Uint8Array::from(bytes));
    }
    let request = web_sys::Request::new_with_str_and_init(url.as_str(), &init).map_err(failure)?;
    Ok((request, abort))
}

/// A `fetch` that was rejected before any response arrived.
///
/// The browser reports a refused redirect, a CORS failure, a network error
/// and an aborted deadline all as one `TypeError`, so the message names each.
/// What it can promise is the negative: nothing was followed, so whatever the
/// request carried went to the maker's origin and nowhere else.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn fetch_failure(url: &reqwest::Url, cause: wasm_bindgen::JsValue) -> Error {
    use wasm_bindgen::JsCast;
    let cause = cause
        .dyn_ref::<js_sys::Error>()
        .map(|error| String::from(error.message()))
        .or_else(|| cause.as_string())
        .unwrap_or_else(|| "no detail".to_string());
    Error::Generic(format!(
        "the browser rejected the request to {url} ({cause}): a redirect the SDK refuses \
         to follow, a CORS failure, a network error or the deadline; nothing was sent \
         anywhere but that origin"
    ))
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
    /// [`KaleidoMakerClient`]: crate::kaleido::KaleidoMakerClient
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

/// Whether `host` is a literal name for this machine.
///
/// This deliberately does not resolve DNS: a hostname that happens to resolve
/// to loopback now can resolve elsewhere later and is not eligible for HTTP.
fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.trim_start_matches('[').trim_end_matches(']').parse() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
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

    /// Validate and normalize the base URL shared by every maker constructor.
    fn validate_maker_url(base_url: String) -> Result<(String, reqwest::Url), Error> {
        let url = reqwest::Url::parse(&base_url)?;
        let Some(host) = url.host_str() else {
            return Err(Error::Protocol(
                "maker URL must name a host so requests stay bound to one origin".to_string(),
            ));
        };
        let has_userinfo = base_url
            .split_once("://")
            .and_then(|(_, remainder)| remainder.split('/').next())
            .is_some_and(|authority| authority.contains('@'));
        if has_userinfo || !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Protocol(format!(
                "maker URL for {host} must not contain a username or password"
            )));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(Error::Protocol(format!(
                "maker URL for {host} must not contain a query or fragment"
            )));
        }
        match url.scheme() {
            "https" => {}
            "http" if is_loopback(host) => {}
            "http" => {
                return Err(Error::Protocol(format!(
                    "refusing plain HTTP for remote maker {host}; use HTTPS, or a literal \
                     loopback host for local development"
                )))
            }
            scheme => {
                return Err(Error::Protocol(format!(
                    "maker URL for {host} uses {scheme}; only HTTP(S) is supported"
                )))
            }
        }

        let normalized = url.as_str().trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&normalized)?;
        Ok((normalized, parsed))
    }

    /// The client every constructor here builds: `reqwest::Client::new` except
    /// that it never follows a redirect.
    ///
    /// [`Self::accept_quote`] sends the per-swap credential in
    /// [`SWAP_AUTH_HEADER`], and reqwest strips only `Authorization`, `Cookie`
    /// and `Proxy-Authorization` when a redirect crosses origins — a custom
    /// header rides along to whatever host the `Location` names. Against a
    /// plain-HTTP maker ([`BOLTZ_REGTEST`], or a self-hosted one) a network
    /// attacker answering `302` would collect the taker's full capability over
    /// that swap; a compromised maker could hand it to a third party the same
    /// way. The maker API redirects nowhere, so declining to follow costs
    /// nothing: a stray `3xx` surfaces as its own status instead of being
    /// chased.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    fn default_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            // Same failure mode as `reqwest::Client::new`, which panics here
            // too: nothing in this builder can fail but TLS backend init.
            .expect("reqwest client with a redirect policy and no other configuration")
    }

    /// `reqwest` sets no `RequestInit.redirect` on wasm, so a client built here
    /// carries no redirect policy — and none is needed, because in the browser
    /// this module does not let reqwest send at all. [`Self::send`] builds the
    /// request through reqwest, so the headers and the deadline are assembled
    /// the same way on both targets, then issues the `fetch` itself with
    /// `redirect: "error"`, which is the one place the browser lets a caller
    /// decline to follow a redirect.
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    fn default_http_client() -> reqwest::Client {
        reqwest::Client::new()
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
    /// [`KaleidoMakerClient`]: crate::kaleido::KaleidoMakerClient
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

    /// Keep the maker's [`ATTRIBUTION_HEADER`] answer, and warn when a create
    /// sent with a partner key came back unattributed.
    fn record_attribution(&self, response: &MakerResponse, creates: bool) {
        if !response.status().is_success() {
            return;
        }
        let Some(value) = response.headers().get(ATTRIBUTION_HEADER) else {
            return;
        };
        let answered = MakerAttribution::parse(value.to_str().unwrap_or("<not text>"));
        if creates {
            if let Some(api_key) = self.api_key() {
                if answered != MakerAttribution::ApiKey {
                    log::warn!(
                        "{} sent partner key {}, but the maker stored the swap with \
                         attribution `{answered}`: it did not recognise the key (unknown, \
                         revoked or for the other environment), so the swap is not \
                         attributed to that partner",
                        response.url().path(),
                        api_key.redacted(),
                    );
                }
            }
        }
        *self
            .last_attribution
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(answered);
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

    /// Make a GET request. Returns the Response
    async fn get_response(&self, end_point: &str) -> Result<MakerResponse, Error> {
        self.get_response_at(format!("{}/{}", self.base_url, end_point), None)
            .await
    }

    /// GET an absolute URL with every guard a `/v2` GET gets. Split out so
    /// the corridor, which lives beside `/v2` rather than under it, reaches
    /// the same origin through the same checks instead of a second client.
    async fn get_response_at(
        &self,
        url: String,
        swap_auth: Option<&str>,
    ) -> Result<MakerResponse, Error> {
        let req_builder = self.http_client.get(&url);
        let req_builder = req_builder.timeout(self.timeout);
        let req_builder = Self::maybe_add_swap_auth(req_builder, swap_auth)?;
        let req_builder = self.maybe_add_api_key(req_builder, &url)?;
        let response = self.send(req_builder).await?;
        self.reject_credential_leaking_redirect(&response, self.credentials_sent(swap_auth))?;
        self.record_attribution(&response, false);
        Ok(response)
    }

    /// Make a GET request. Returns the Response as text
    async fn get(&self, end_point: &str) -> Result<String, Error> {
        Ok(self.get_response(end_point).await?.into_text())
    }

    pub(crate) async fn get_json<T: DeserializeOwned>(&self, end_point: &str) -> Result<T, Error> {
        let response = self.get_response(end_point).await?;
        Self::parse_json_response(response)
    }

    fn parse_value(body: String) -> Value {
        serde_json::from_str::<Value>(&body).unwrap_or(Value::String(body))
    }

    pub(crate) async fn post_json<T: DeserializeOwned>(
        &self,
        end_point: &str,
        data: impl Serialize,
    ) -> Result<T, Error> {
        self.post_json_with_swap_auth(end_point, data, None).await
    }

    /// Same as [`Self::post_json`], with the per-swap taker credential in
    /// [`SWAP_AUTH_HEADER`] when the caller holds one.
    async fn post_json_with_swap_auth<T: DeserializeOwned>(
        &self,
        end_point: &str,
        data: impl Serialize,
        swap_auth: Option<&str>,
    ) -> Result<T, Error> {
        // `post_response` already checked the redirect: every credential this
        // client can send goes on in `request_response`, so that is the one place
        // that knows what a response might have carried away.
        let response = self.post_response(end_point, data, swap_auth).await?;
        Self::parse_json_response(response)
    }

    /// The credential headers a request just went out with: the per-swap
    /// `swapAuth` when the caller passed one, and the partner key when
    /// this client carries one.
    fn credentials_sent(&self, swap_auth: Option<&str>) -> Vec<&'static str> {
        let mut sent = Vec::new();
        if swap_auth.is_some() {
            sent.push(SWAP_AUTH_HEADER);
        }
        if self.api_key().is_some() {
            sent.push(API_KEY_HEADER);
        }
        sent
    }

    /// Fail a credential-bearing request that came back from a host other than
    /// the one it was addressed to.
    ///
    /// [`Self::default_http_client`] follows no redirects, and in the browser
    /// [`Self::send`] issues every fetch with `redirect: "error"`, so this
    /// cannot fire for a client built here on either target. It can for a
    /// caller-supplied native client ([`Self::with_client`]) built on reqwest's
    /// default policy, which follows. An *authenticated* client is narrower
    /// still: both [`KaleidoMakerClient`] constructors set `Policy::none()`
    /// themselves, so for one of those this is unreachable.
    ///
    /// The hop has already happened by the time this runs, so this prevents
    /// nothing. What it does is refuse to hand back a response the maker did not
    /// send, and — where a credential went with it — make the disclosure
    /// visible, which is the difference between a credential the caller knows to
    /// treat as burnt and one they do not.
    ///
    /// It is a backstop and not the guarantee, because a [`reqwest::Response`]
    /// reports only the URL the chain *ended* at — no hop list, no `redirected`
    /// flag. A chain that detoured through another host and came back to the
    /// maker is therefore indistinguishable from no redirect at all, and
    /// [`SWAP_AUTH_HEADER`] would have ridden along to the detour. Only owning
    /// the redirect policy closes that, which is what
    /// [`Self::default_http_client`], [`Self::send`] in the browser and both
    /// [`KaleidoMakerClient`] constructors do.
    ///
    /// [`KaleidoMakerClient`]: crate::kaleido::KaleidoMakerClient
    ///
    /// The two credentials do not travel alike, and the message says which
    /// happened, because the reactions differ. [`SWAP_AUTH_HEADER`] is a custom
    /// header and rides along unconditionally, so it is always disclosed and the
    /// swap is always burnt.
    ///
    /// [`API_KEY_HEADER`] is stripped by the redirect — but on a *narrower* rule
    /// than the one this function calls an origin. `reqwest` drops it when the
    /// host or the port changes and does not look at the scheme at all
    /// (`redirect::remove_sensitive_headers`), so an `https` maker redirected to
    /// `http://same-host:443/…` re-sends the key **in cleartext**. That is the
    /// case [`same_origin`] catches and reqwest does not, and telling the partner
    /// there was nothing to revoke would be exactly wrong there. So the reaction
    /// is chosen from reqwest's rule, not from ours. Browsers are stricter — a
    /// scheme change is cross-origin to `fetch`, which drops `Authorization`
    /// with the rest of the CORS non-wildcard headers — so the advice is
    /// pessimistic there rather than wrong.
    fn reject_credential_leaking_redirect(
        &self,
        response: &MakerResponse,
        carried: Vec<&'static str>,
    ) -> Result<(), Error> {
        if carried.is_empty() {
            return Ok(());
        }
        let sent_to = &self.parsed_base_url;
        let came_from = response.url();
        if same_origin(sent_to, came_from) {
            return Ok(());
        }

        // Named the way the destination differs, port included: a hop between
        // two ports on one host would otherwise read as a redirect to the host
        // it was already talking to, which reads like a bug in the SDK.
        let mut message = format!(
            "a request carrying {} was redirected to {}, which is not the maker it \
             was addressed to ({})",
            carried.join(" and "),
            came_from.origin().ascii_serialization(),
            sent_to.origin().ascii_serialization(),
        );
        if carried.contains(&SWAP_AUTH_HEADER) {
            message.push_str(&format!(
                "; {SWAP_AUTH_HEADER} is a custom header and follows a redirect, so \
                 the per-swap credential reached that host — treat it as disclosed \
                 and do not reuse the swap"
            ));
        }
        if carried.contains(&API_KEY_HEADER) {
            message.push_str(&api_key_redirect_advice(sent_to, came_from));
        }
        Err(Error::Protocol(message))
    }

    fn parse_json_response<T: DeserializeOwned>(response: MakerResponse) -> Result<T, Error> {
        let status = response.status();
        Self::json_from_body(status, response.into_text())
    }

    /// Decide what a response body means, given the status it arrived with.
    ///
    /// The two failures are not the same failure. A non-success status is the
    /// maker rejecting the request, and its body — `invalid_swap_auth`,
    /// `pair_hash_mismatch` — is what makes the rejection diagnosable, so it is
    /// kept verbatim. A success status whose body does not deserialize means the
    /// request worked and the two sides disagree on the schema; that reports as
    /// [`Error::HTTPResponseBodyInvalid`], describing the mismatch without
    /// reproducing the body.
    fn json_from_body<T: DeserializeOwned>(
        status: reqwest::StatusCode,
        body: String,
    ) -> Result<T, Error> {
        if !status.is_success() {
            return Err(Error::HTTPStatusNotSuccess(status, Self::parse_value(body)));
        }

        match serde_json::from_str::<T>(&body) {
            Ok(parsed) => Ok(parsed),
            Err(e) => Err(Error::HTTPResponseBodyInvalid(
                status,
                Self::describe_parse_error(&body, &e),
            )),
        }
    }

    /// How many bytes of body key names [`Self::describe_parse_error`] will
    /// list. A create response carries about a dozen short field names; a
    /// server sending more than this is one we do not recognise, and the error
    /// should stay a log line rather than become a payload.
    const PARSE_ERROR_KEY_BUDGET: usize = 200;

    /// What replaces a value the body owned.
    const REDACTED: &'static str = "<redacted>";

    /// Describe a body that did not deserialize, without reproducing it.
    ///
    /// The body of a create response is not safe to log. The maker returns
    /// `swapAuth` — the per-swap taker credential — on every create, and sends
    /// it whether or not the SDK models the field, so a schema disagreement
    /// anywhere in the response would otherwise put the credential wherever this
    /// error goes: `Error::message()` formats it, the WebAssembly binding turns
    /// it into a JS `Error` message, and callers log those.
    ///
    /// What is kept is serde_json's own message, because it is the diagnosis —
    /// the missing field, the type that did not fit, a line/column into the
    /// body. What that message may also contain is a value serde read out of the
    /// body, and serde puts every such value in a delimited run:
    ///
    /// - A double-quoted run is a string serde echoed with `{:?}`, from an
    ///   `invalid type` or `invalid value`. Always a body value, so always
    ///   replaced.
    /// - A backticked run is either a name out of the schema — `missing field`,
    ///   `expected one of` — or the value of an unknown enum variant, which
    ///   serde renders identically. The body is what tells them apart, so a
    ///   backticked run is replaced exactly when the body carries that string as
    ///   a scalar. `SwapRestoreResponse::swap_type` makes this reachable, and a
    ///   maker credential landing in an enum-typed field would otherwise have
    ///   survived verbatim.
    ///
    /// Prose outside a delimited run is never touched, so nothing can mangle the
    /// diagnosis. Then come the body's top-level keys, which serde does not
    /// report for a type mismatch: names are the schema under dispute, and the
    /// values are the secret.
    fn describe_parse_error(body: &str, e: &serde_json::Error) -> String {
        // One parse, shared by both halves. `None` when the body is not JSON at
        // all, in which case serde's error is a syntax error and carries no
        // body content to redact.
        let body = serde_json::from_str::<Value>(body).ok();

        let mut scalars = HashSet::new();
        if let Some(body) = &body {
            Self::collect_scalars(body, &mut scalars);
        }
        let mut described = Self::redact_body_values(&e.to_string(), &scalars);

        if let Some(keys) = body.as_ref().and_then(Self::top_level_keys) {
            described.push_str("; body keys: ");
            described.push_str(&keys);
        }

        described
    }

    /// Every scalar the body carries, rendered the way serde renders it in a
    /// message. Object keys are deliberately excluded: a key is a name from the
    /// schema under dispute, which [`Self::describe_parse_error`] reports on
    /// purpose. `serde_json` caps its own recursion when building a [`Value`],
    /// so the depth here is bounded by the parse that produced it.
    fn collect_scalars(body: &Value, into: &mut HashSet<String>) {
        match body {
            Value::Object(fields) => fields.values().for_each(|v| Self::collect_scalars(v, into)),
            Value::Array(items) => items.iter().for_each(|v| Self::collect_scalars(v, into)),
            Value::String(s) => {
                into.insert(s.clone());
            }
            Value::Number(n) => {
                into.insert(n.to_string());
            }
            Value::Bool(b) => {
                into.insert(b.to_string());
            }
            Value::Null => {}
        }
    }

    /// Replace the body's own values where serde quoted them back, leaving the
    /// rest of its message alone. See [`Self::describe_parse_error`] for which
    /// runs are body values and why.
    fn redact_body_values(message: &str, scalars: &HashSet<String>) -> String {
        let mut out = String::with_capacity(message.len());
        let mut run = String::new();
        let mut delimiter = None;
        let mut escaped = false;

        for c in message.chars() {
            let Some(opened) = delimiter else {
                out.push(c);
                if c == '"' || c == '`' {
                    delimiter = Some(c);
                    run.clear();
                }
                continue;
            };

            // Only `{:?}` escapes, and only inside the run it wrote, so a `\"`
            // there is part of the value rather than its end.
            if opened == '"' && escaped {
                escaped = false;
                run.push(c);
            } else if opened == '"' && c == '\\' {
                escaped = true;
            } else if c == opened {
                if opened == '"' || scalars.contains(&run) {
                    out.push_str(Self::REDACTED);
                } else {
                    out.push_str(&run);
                }
                out.push(c);
                delimiter = None;
            } else {
                run.push(c);
            }
        }

        // A run serde never closed is a value of unknown extent. Drop it.
        if delimiter.is_some() {
            out.push_str(Self::REDACTED);
        }

        out
    }

    /// The body's top-level object keys, sorted and bounded by
    /// [`Self::PARSE_ERROR_KEY_BUDGET`]. `None` when there are none to report:
    /// an empty object, an array, or a scalar.
    fn top_level_keys(body: &Value) -> Option<String> {
        let mut keys: Vec<&str> = body.as_object()?.keys().map(String::as_str).collect();
        // Deterministic regardless of how `serde_json::Map` is ordered.
        keys.sort_unstable();

        let mut listed = String::new();
        let mut omitted = 0usize;
        for key in keys {
            if listed.len() + key.len() > Self::PARSE_ERROR_KEY_BUDGET {
                omitted += 1;
                continue;
            }
            if !listed.is_empty() {
                listed.push_str(", ");
            }
            listed.push_str(key);
        }

        if listed.is_empty() {
            return None;
        }
        if omitted > 0 {
            listed.push_str(&format!(" (+{omitted} more)"));
        }

        Some(listed)
    }

    /// Make a POST request. Returns the Response
    async fn post_response(
        &self,
        end_point: &str,
        data: impl Serialize,
        swap_auth: Option<&str>,
    ) -> Result<MakerResponse, Error> {
        let url = format!("{}/{}", self.base_url, end_point);
        self.request_response(Method::POST, url, data, swap_auth)
            .await
    }

    /// Make a PATCH request. Returns the Response
    async fn patch(&self, end_point: &str, data: impl Serialize) -> Result<Value, Error> {
        let url = format!("{}/{}", self.base_url, end_point);

        self.request(Method::PATCH, url, data).await
    }

    async fn request(
        &self,
        method: Method,
        url: String,
        data: impl Serialize,
    ) -> Result<Value, Error> {
        let response = self
            .request_response(method.clone(), url, data, None)
            .await?;
        Self::parse_json_response(response)
    }

    async fn request_response(
        &self,
        method: Method,
        url: String,
        data: impl Serialize,
        swap_auth: Option<&str>,
    ) -> Result<MakerResponse, Error> {
        let method_str = method.to_string();
        let creates = self.is_swap_creation(&method, &url);
        let req_builder = self.http_client.request(method, &url).json(&data);
        let req_builder = req_builder.timeout(self.timeout);
        let req_builder = Self::maybe_add_swap_auth(req_builder, swap_auth)?;
        let req_builder = self.maybe_add_api_key(req_builder, &url)?;
        match self.send(req_builder).await {
            Ok(response) => {
                self.reject_credential_leaking_redirect(
                    &response,
                    self.credentials_sent(swap_auth),
                )?;
                self.record_attribution(&response, creates);
                Ok(response)
            }
            Err(e) => {
                log::error!("{method_str} error: {e:#?}");
                Err(e)
            }
        }
    }

    /// Attach the partner key — and only to the exact origin
    /// it was configured for.
    ///
    /// The key names an organization to the KaleidoSwap maker and to nobody
    /// else. Esplora, the Platform API, a merchant webhook and a second maker
    /// are all hosts that would learn a permanent credential they have no use
    /// for, and any one of them could then attribute its own swaps to that
    /// organization. Every URL this client builds is `base_url` plus a path, so
    /// the comparison holds structurally; it is written out anyway, because
    /// "the code currently only builds URLs one way" is not a property the type
    /// system is checking, and a mismatch here means the key was about to go
    /// somewhere it was never meant to.
    fn maybe_add_api_key(
        &self,
        req_builder: RequestBuilder,
        url: &str,
    ) -> Result<RequestBuilder, Error> {
        let Some(api_key) = self.api_key() else {
            return Ok(req_builder);
        };
        let target = reqwest::Url::parse(url)?;
        if !same_origin(&self.parsed_base_url, &target) {
            return Err(Error::Protocol(format!(
                "refusing to send partner key {} to {} — it is bound to {}",
                api_key.redacted(),
                target.host_str().unwrap_or(url),
                self.parsed_base_url.host_str().unwrap_or(&self.base_url),
            )));
        }
        Ok(req_builder.header(API_KEY_HEADER, api_key.bearer_header_value()?))
    }

    /// Whether `method url` is one of the exact swap-creation requests this
    /// client builds.
    fn is_swap_creation(&self, method: &Method, url: &str) -> bool {
        *method == Method::POST
            && (SWAP_CREATION_ENDPOINTS
                .iter()
                .any(|end_point| url == format!("{}/{end_point}", self.base_url))
                || self
                    .corridor_root()
                    .is_ok_and(|root| url == format!("{root}/v1/swap")))
    }

    /// Attach the per-swap taker credential, rejecting a value that cannot be
    /// a header before it reaches the wire.
    ///
    /// `reqwest` would otherwise swallow the malformed value and surface it as
    /// a generic send failure at the end of the request, which reads like the
    /// maker refused the swap rather than like a bad credential — the one
    /// distinction a caller debugging a stored `swapAuth` needs. An empty
    /// string is rejected too: it is a well-formed header the maker can only
    /// answer `401`, so failing here says what actually went wrong.
    fn maybe_add_swap_auth(
        req_builder: RequestBuilder,
        swap_auth: Option<&str>,
    ) -> Result<RequestBuilder, Error> {
        let Some(swap_auth) = swap_auth else {
            return Ok(req_builder);
        };
        if swap_auth.is_empty() {
            return Err(Error::Protocol(format!(
                "swap auth credential is empty — pass no credential at all for a \
                 maker that issues none, rather than an empty {SWAP_AUTH_HEADER}"
            )));
        }
        let mut value = HeaderValue::from_str(swap_auth).map_err(|_| {
            Error::Protocol(format!(
                "swap auth credential is not a valid {SWAP_AUTH_HEADER} value"
            ))
        })?;
        // Keeps the credential out of hyper's header dumps and, over HTTP/2,
        // out of the HPACK dynamic table that a connection-level observer or a
        // later request on the same connection could otherwise index it into.
        value.set_sensitive(true);
        Ok(req_builder.header(SWAP_AUTH_HEADER, value))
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

    /// Fetch only the current submarine card's Liquid asset claim for a local
    /// trust cross-check. This internal create-time read is deliberately not
    /// retained as a card the caller accepted.
    pub async fn get_submarine_pair_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let pairs: GetSubmarinePairsResponse = self.get_json("swap/submarine").await?;
        pairs.expected_liquid_asset_context(from, to)
    }

    /// See [`Self::get_submarine_pair_asset_context`].
    pub async fn get_reverse_pair_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let pairs: GetReversePairsResponse = self.get_json("swap/reverse").await?;
        pairs.expected_liquid_asset_context(from, to)
    }

    /// See [`Self::get_submarine_pair_asset_context`].
    pub async fn get_chain_pair_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let pairs: GetChainPairsResponse = self.get_json("swap/chain").await?;
        pairs.expected_liquid_asset_context(from, to)
    }

    /// The submarine card this client previously returned for the route and
    /// hash, with the limits and miner fees of its latest read. A pinned create
    /// must resolve here before any maker I/O.
    pub fn retained_submarine_pair(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<SubmarinePair>, Error> {
        let retained = self
            .retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        RetainedPairCards::accepted(&retained.submarine, from, to, pair_hash, "submarine")
    }

    /// See [`Self::retained_submarine_pair`].
    pub fn retained_reverse_pair(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<ReversePair>, Error> {
        let retained = self
            .retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        RetainedPairCards::accepted(&retained.reverse, from, to, pair_hash, "reverse")
    }

    /// See [`Self::retained_submarine_pair`].
    pub fn retained_chain_pair(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<ChainPair>, Error> {
        let retained = self
            .retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        RetainedPairCards::accepted(&retained.chain, from, to, pair_hash, "chain")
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

    /// Price one amount on the KaleidoSwap maker's `POST /v2/quote`, either
    /// side fixed, and check the answer with [`MakerQuoteResponse::validate`].
    pub async fn post_quote(
        &self,
        request: &MakerQuoteRequest,
    ) -> Result<MakerQuoteResponse, Error> {
        request.fixed_amount()?;
        let response: MakerQuoteResponse = self.post_json("quote", request).await?;
        response.validate(request)?;
        Ok(response)
    }

    pub async fn post_chain_req(
        &self,
        req: CreateChainRequest,
    ) -> Result<CreateChainResponse, Error> {
        self.post_json("swap/chain", req).await
    }

    // ---- Arkade Intents corridor (`/v1`) -----------------------------------
    //
    // A sibling of the `/v2` routes above, not a child: `POST /v1/swap` and
    // `GET /v1/rfq/{id}` hang off the maker's origin. Everything a `/v2`
    // request carries rides along — the partner key (the maker
    // attributes `/v1/swap` exactly like `/v2/swap/*`), the timeout, the
    // redirect guard — because the origin is the same one the key is bound to.

    /// The origin the corridor hangs off, derived from this client's `/v2`
    /// base. See [`corridor::corridor_root_from_maker_url`].
    pub fn corridor_root(&self) -> Result<String, Error> {
        corridor::corridor_root_from_maker_url(&self.base_url)
    }

    /// Fetch the signed discovery card from the sibling `GET /v1/card` route.
    /// `None` means the maker has no live card (HTTP 404). Other HTTP, transport
    /// and decoding failures remain errors. This does not verify the signature.
    pub async fn corridor_card(&self) -> Result<Option<corridor::CorridorCard>, Error> {
        self.corridor_card_raw()
            .await?
            .map(|body| serde_json::from_str(&body).map_err(|e| Error::Protocol(e.to_string())))
            .transpose()
    }

    /// Fetch the unverified v0 card as exact response text, preserving unknown
    /// fields and order for signature verification. 404 means no live card.
    /// The signing preimage is SHA256 of compact ordered JSON without `sig`,
    /// using the maker's serialization (not the entire response or a typed DTO).
    /// A verifier must preserve all fields, numeric precision and member order.
    pub async fn corridor_card_raw(&self) -> Result<Option<String>, Error> {
        let response = self
            .get_response_at(format!("{}/v1/card", self.corridor_root()?), None)
            .await?;
        let status = response.status();
        let body = response.into_text();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let card: corridor::CorridorCard = Self::json_from_body(status, body.clone())?;
        if card.version != corridor::CORRIDOR_CARD_VERSION {
            return Err(Error::Protocol(format!(
                "unsupported corridor card version: {}",
                card.version
            )));
        }
        Ok(Some(body))
    }

    /// `POST /v1/swap` — ask the maker for a binding quote.
    ///
    /// A refusal is a `200` carrying `rfq_refusal`, so it comes back as
    /// [`corridor::RfqAnswer::Refusal`] rather than an error: the maker
    /// decided, and the reason is the whole answer. Only a transport failure
    /// or a body that is neither a quote nor a refusal is an [`Error`]. Before
    /// returning, the answer is verified against the request id, version and
    /// pair; Lightning-send quotes are also bound to the requested invoice and
    /// required covenant fields.
    ///
    /// Prefer [`Self::quote_lightning_send`] / [`Self::quote_lightning_receive`],
    /// which build the envelope; this takes one already built.
    pub async fn request_rfq(
        &self,
        request: &corridor::RfqRequest,
    ) -> Result<corridor::RfqAnswer, Error> {
        let url = format!("{}/v1/swap", self.corridor_root()?);
        let response = self
            .request_response(Method::POST, url, request, None)
            .await?;
        let answer: corridor::RfqAnswer = Self::parse_json_response(response)?;
        answer.verify_against_request(request)?;
        Ok(answer)
    }

    /// Quote `arkade:BTC->lightning:BTC`: the trader will fund an Arkade
    /// lockup for the maker to pay its invoice from.
    ///
    /// The returned answer has already been checked against the request,
    /// including the invoice's payment hash and exact amount. Run
    /// [`corridor::RfqQuote::assert_fundable`] immediately before funding, and
    /// derive the covenant from the quote's binding fields to compare against
    /// `profile.lockup_address` — funding is the acceptance, and a wrong
    /// address is money behind a tree the maker will never claim.
    pub async fn quote_lightning_send(
        &self,
        request: &corridor::LightningSendRequest,
    ) -> Result<corridor::RfqAnswer, Error> {
        self.request_rfq(&corridor::RfqRequest::from(request)).await
    }

    /// Quote `lightning:BTC->arkade:BTC`: the maker will mint a hold invoice
    /// and lock on Arkade once it is paid, for the trader to claim.
    ///
    /// Before handing `profile.invoice` to a payer, run
    /// [`corridor::RfqQuote::verify_receive_invoice`] against the trader's
    /// own payment hash and then [`corridor::RfqQuote::assert_receivable`]
    /// — the invoice is the maker's, and nothing else checks it.
    pub async fn quote_lightning_receive(
        &self,
        request: &corridor::LightningReceiveRequest,
    ) -> Result<corridor::RfqAnswer, Error> {
        self.request_rfq(&corridor::RfqRequest::from(request)).await
    }

    /// `GET /v1/rfq/{rfq_id}` — where a quoted swap stands.
    ///
    /// `Ok(None)` for an id the maker never issued (a `404`), which is an
    /// answer and not a fault: a status client polls with the id it holds,
    /// and "no such rfq" is what it needs to hear about a stale one. Poll
    /// until [`corridor::RfqState::is_terminal`].
    pub async fn rfq_status(&self, rfq_id: &str) -> Result<Option<corridor::RfqStatus>, Error> {
        let url = format!("{}/v1/rfq/{rfq_id}", self.corridor_root()?);
        let response = self.get_response_at(url, None).await?;
        match Self::parse_json_response::<corridor::RfqStatus>(response) {
            Ok(status) => Ok(Some(status)),
            Err(Error::HTTPStatusNotSuccess(status, _))
                if status == reqwest::StatusCode::NOT_FOUND =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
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

    /// Authenticated, proof-carrying RGB request to the submarine refund endpoint.
    pub async fn get_rgb_refund_partial_sig(
        &self,
        id: &str,
        request: &super::rgb::RgbCooperativeRefundRequest,
        swap_auth: &str,
    ) -> Result<super::rgb::RgbCooperativeRefundResponse, Error> {
        if swap_auth.is_empty() {
            return Err(Error::Protocol(
                "RGB cooperative refund requires swapAuth".into(),
            ));
        }
        self.post_json_with_swap_auth(
            &format!("swap/submarine/{id}/refund"),
            serde_json::to_value(request)?,
            Some(swap_auth),
        )
        .await
    }

    /// Hand the maker a submarine's RGB lock consignment:
    /// `POST /v2/swap/submarine/{id}/rgb-lock`.
    ///
    /// The taker's rgb-lib `send` locks with no transport endpoint, so the
    /// consignment reaches no proxy; this is how the maker gets it. The maker
    /// accepts it once the lock has `minConfirmations`. Posting again replaces
    /// an earlier consignment while the lock is unverified, so a taker whose
    /// consignment rgb-lib refused can post another until the pay deadline. A
    /// `409 rgb_lock_closed` means the lock is already verified, or refused for
    /// good.
    pub async fn post_submarine_rgb_lock(
        &self,
        id: &str,
        lock: &super::rgb::RgbLockConsignment,
        swap_auth: &str,
    ) -> Result<(), Error> {
        if swap_auth.is_empty() {
            return Err(Error::Protocol(
                "RGB lock hand-over requires swapAuth".into(),
            ));
        }
        let response = self
            .post_response(
                &format!("swap/submarine/{id}/rgb-lock"),
                serde_json::to_value(lock)?,
                Some(swap_auth),
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::HTTPStatusNotSuccess(
                status,
                Self::parse_value(response.into_text()),
            ));
        }
        Ok(())
    }

    /// The maker's RGB lock consignment of a reverse swap:
    /// `GET /v2/swap/reverse/{id}/rgb-lock`.
    ///
    /// Available once the maker has sent its lock; a `404 rgb_lock_not_found`
    /// before that. Check `txid` and `vout` against the lock output, then
    /// accept the consignment with rgb-lib's `accept_htlc_consignment`.
    pub async fn get_reverse_rgb_lock(
        &self,
        id: &str,
        swap_auth: &str,
    ) -> Result<super::rgb::RgbLockConsignment, Error> {
        if swap_auth.is_empty() {
            return Err(Error::Protocol(
                "RGB lock hand-over requires swapAuth".into(),
            ));
        }
        let response = self
            .get_response_at(
                format!("{}/swap/reverse/{id}/rgb-lock", self.base_url),
                Some(swap_auth),
            )
            .await?;
        Self::parse_json_response(response)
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

    /// Request a cooperative refund signature with the per-swap taker credential.
    pub async fn get_submarine_partial_sig_with_swap_auth(
        &self,
        id: &String,
        input_index: usize,
        pub_nonce: &musig::PublicNonce,
        refund_tx_hex: &String,
        swap_auth: Option<&str>,
    ) -> Result<PartialSig, Error> {
        let data = json!(
            {
                "pubNonce": pub_nonce.serialize().to_lower_hex_string(),
                "transaction": refund_tx_hex,
                "index": input_index
            }
        );

        let endpoint = format!("swap/submarine/{id}/refund");
        self.post_json_with_swap_auth(&endpoint, data, swap_auth)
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

    /// Request a cooperative refund signature with the per-swap taker credential.
    pub async fn get_chain_partial_sig_with_swap_auth(
        &self,
        id: &String,
        input_index: usize,
        pub_nonce: &musig::PublicNonce,
        refund_tx_hex: &String,
        swap_auth: Option<&str>,
    ) -> Result<PartialSig, Error> {
        let data = json!(
            {
                "pubNonce": pub_nonce.serialize().to_lower_hex_string(),
                "transaction": refund_tx_hex,
                "index": input_index
            }
        );

        let endpoint = format!("swap/chain/{id}/refund");
        self.post_json_with_swap_auth(&endpoint, data, swap_auth)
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

    /// Recover the existing credential after restoring a swap from the wallet seed.
    /// `keys` must be a taker refund key (submarine/chain) or claim key (reverse/chain).
    /// This signs a domain-separated recovery challenge, never an arbitrary digest.
    ///
    /// Makers limit how often credentials are recovered. A `429` is waited out
    /// and the same request sent again, for up to a minute in total, so several
    /// recoveries in a row take a while; past that the `429` is returned.
    pub async fn recover_swap_auth(
        &self,
        swap_id: &str,
        keys: &secp256k1::Keypair,
    ) -> Result<String, Error> {
        validate_recovery_swap_id(swap_id)?;
        let mut wait_budget = RECOVERY_WAIT_BUDGET;
        let challenge: SwapAuthRecoveryChallenge = self
            .post_recovery(
                &format!("swap/{swap_id}/auth/challenge"),
                &json!({}),
                &mut wait_budget,
            )
            .await?;
        let signature = sign_auth_recovery_challenge(&self.base_url, swap_id, &challenge, keys)?;
        let response: SwapAuthRecoveryResponse = self
            .post_recovery(
                &format!("swap/{swap_id}/auth/recover"),
                &json!({ "challenge": challenge.challenge, "signature": signature }),
                &mut wait_budget,
            )
            .await?;
        Ok(response.swap_auth)
    }

    /// POST a recovery request, sending the same body again after a `429`: a
    /// rate-limited proof is still unused, and a new challenge would spend the
    /// allowance the proof needs.
    async fn post_recovery<T: DeserializeOwned>(
        &self,
        end_point: &str,
        body: &Value,
        wait_budget: &mut Duration,
    ) -> Result<T, Error> {
        loop {
            let response = self.post_response(end_point, body, None).await?;
            if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Self::parse_json_response(response);
            }
            let wait = recovery_retry_after(response.headers());
            let Some(left) = wait_budget.checked_sub(wait) else {
                return Self::parse_json_response(response);
            };
            *wait_budget = left;
            crate::util::sleep(wait).await;
        }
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

const AUTH_RECOVERY_DOMAIN: &[u8] = b"kaleidoswap/swap-auth-recovery/v2\0";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwapAuthRecoveryChallenge {
    challenge: String,
    expires_at: i64,
}

/// The longest one credential recovery waits on rate limits, well inside the
/// lifetime of a challenge.
const RECOVERY_WAIT_BUDGET: Duration = Duration::from_secs(60);

/// How long a `429` asks to wait. A browser may hide the header.
fn recovery_retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    let secs = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()?.trim().parse::<u64>().ok())
        .unwrap_or(10);
    Duration::from_secs(secs.max(1))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwapAuthRecoveryResponse {
    swap_auth: String,
}

fn validate_recovery_swap_id(id: &str) -> Result<(), Error> {
    if id.len() != 26
        || !id
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
        || id.as_bytes()[0] > b'7'
    {
        return Err(Error::Protocol(
            "Recovery requires a canonical uppercase ULID swap ID".into(),
        ));
    }
    Ok(())
}

/// Canonical public API identity, derived solely from trusted configuration.
pub(crate) fn recovery_identity(base: &str) -> Option<String> {
    BoltzApiClientV2::validate_maker_url(base.to_owned())
        .ok()
        .map(|(base, _)| base)
}

fn sign_auth_recovery_challenge(
    base: &str,
    id: &str,
    challenge: &SwapAuthRecoveryChallenge,
    keys: &secp256k1::Keypair,
) -> Result<String, Error> {
    use bitcoin::hashes::{Hash, HashEngine};
    validate_recovery_swap_id(id)?;
    let invalid = || Error::Protocol("Invalid swap-auth recovery challenge".into());
    if challenge.challenge.len() != 144 {
        return Err(invalid());
    }
    let mut bytes = [0u8; 72];
    hex::decode_to_slice(&challenge.challenge, &mut bytes).map_err(|_| invalid())?;
    let expiry = i64::from_be_bytes(bytes[..8].try_into().map_err(|_| invalid())?);
    if expiry != challenge.expires_at || expiry <= 0 {
        return Err(invalid());
    }
    let mut engine = sha256::Hash::engine();
    let identity = recovery_identity(base).ok_or_else(invalid)?;
    engine.input(AUTH_RECOVERY_DOMAIN);
    engine.input(identity.as_bytes());
    engine.input(&[0]);
    engine.input(id.as_bytes());
    engine.input(&bytes);
    let message =
        secp256k1::Message::from_digest(sha256::Hash::from_engine(engine).to_byte_array());
    Ok(secp256k1::Secp256k1::new()
        .sign_schnorr_no_aux_rand(&message, keys)
        .to_string())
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

/// Renders a `swap_auth` field for `Debug` without printing it.
///
/// The credential is the taker's full capability over a swap, so a caller that
/// logs a whole create response — `log::debug!("{resp:?}")` — must not thereby
/// log the credential. Whether the maker issued one is still worth seeing, so
/// only the value is withheld.
///
/// The same wrapper covers a Liquid `blinding_key`: it is the private key
/// that unblinds the swap's confidential outputs, so a log line carrying it
/// gives the reader the amounts and assets behind every output it blinds.
/// [`crate::swaps::liquid::LiquidSwapScript`] already withholds it from
/// `Debug`, and the DTOs it is parsed from must not print what the script
/// hides.
struct RedactedSecret<'a>(&'a Option<String>);

impl std::fmt::Debug for RedactedSecret<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(_) => f.write_str("Some(<redacted>)"),
            None => f.write_str("None"),
        }
    }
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
/// Hand-written only to redact `swap_auth` and `blinding_key`; every other
/// field prints as the derive would. The exhaustive `let Self { .. }` is
/// load-bearing — a field added to the struct later fails to compile here
/// rather than silently going missing from the output.
impl std::fmt::Debug for CreateSubmarineResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            internal_hop,
            accept_zero_conf,
            address,
            bip21,
            claim_public_key,
            expected_amount,
            id,
            referral_id,
            swap_tree,
            timeout_block_height,
            blinding_key,
            asset_id,
            fee_asset_id,
            swap_auth,
            rgb,
        } = self;
        f.debug_struct("CreateSubmarineResponse")
            .field("internal_hop", internal_hop)
            .field("accept_zero_conf", accept_zero_conf)
            .field("address", address)
            .field("bip21", bip21)
            .field("claim_public_key", claim_public_key)
            .field("expected_amount", expected_amount)
            .field("id", id)
            .field("referral_id", referral_id)
            .field("swap_tree", swap_tree)
            .field("timeout_block_height", timeout_block_height)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("asset_id", asset_id)
            .field("fee_asset_id", fee_asset_id)
            .field("swap_auth", &RedactedSecret(swap_auth))
            .field("rgb", rgb)
            .finish()
    }
}
/// A create response's script must commit to our preimage hash.
fn ensure_hashlock(actual: &hash160::Hash, expected: &hash160::Hash) -> Result<(), Error> {
    if actual != expected {
        return Err(Error::Protocol(format!(
            "Hash160 mismatch: {actual},{expected}"
        )));
    }
    Ok(())
}

/// The plain Bitcoin validators take BTC only. A USDT-RGB swap needs the
/// contract id the caller expects, which only `validate_rgb` takes, and a BTC
/// swap must not come back carrying an RGB lock: its HTLC could then only be
/// spent through the colored flow.
fn ensure_plain_btc_response(currency: Currency, rgb: Option<&RgbLock>) -> Result<(), Error> {
    match (currency, rgb) {
        (Currency::Btc, None) => Ok(()),
        (Currency::Btc, Some(_)) => Err(Error::Protocol(
            "BTC swap response carries an RGB lock".to_string(),
        )),
        (Currency::UsdtRgb, _) => Err(Error::Protocol(
            "USDT-RGB swaps are validated with validate_rgb, which pins the contract id"
                .to_string(),
        )),
        (currency, _) => Err(Error::Protocol(format!(
            "Currency {currency} is not valid for chain BTC"
        ))),
    }
}

/// The payment URI a create response carries for the user's lockup must ask for
/// exactly what the validated response does. An empty one is absent.
fn ensure_bip21(
    swap: &str,
    bip21: &str,
    lockup_address: &str,
    expected_amount: u64,
    asset_id: Option<&str>,
) -> Result<(), Error> {
    if bip21.is_empty() {
        return Ok(());
    }
    let mismatch = |what: &str| {
        Error::Protocol(format!(
            "{swap} swap bip21 {what} disagrees with the validated response"
        ))
    };
    let (scheme, rest) = bip21.split_once(':').ok_or_else(|| mismatch("scheme"))?;
    let liquid_scheme = match scheme.to_ascii_lowercase().as_str() {
        "bitcoin" => false,
        "liquidnetwork" | "liquidtestnet" => true,
        _ => return Err(mismatch("scheme")),
    };
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    if address != lockup_address {
        return Err(mismatch("address"));
    }
    let mut amount_seen = false;
    let mut asset_seen = false;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').ok_or_else(|| mismatch("parameter"))?;
        // A wallet may percent-decode what this check reads literally, so
        // an encoded key or a value it interprets is refused outright.
        if key.contains('%') {
            return Err(mismatch("parameter"));
        }
        match key.to_ascii_lowercase().as_str() {
            "amount" => {
                let parsed = bitcoin::Amount::from_str_in(value, bitcoin::Denomination::Bitcoin)
                    .map_err(|_| mismatch("amount"))?;
                if amount_seen || parsed.to_sat() != expected_amount {
                    return Err(mismatch("amount"));
                }
                amount_seen = true;
            }
            "assetid" | "asset" => {
                // A response without an assetId funds L-BTC, whose asset id
                // the maker still names on Liquid; it has to be the policy
                // asset of one of the Liquid networks.
                let matches = !value.contains('%')
                    && match asset_id {
                        Some(asset_id) => value.eq_ignore_ascii_case(asset_id),
                        None => {
                            liquid_scheme
                                && [
                                    LiquidChain::Liquid,
                                    LiquidChain::LiquidTestnet,
                                    LiquidChain::LiquidRegtest,
                                ]
                                .iter()
                                .any(|chain| {
                                    value.eq_ignore_ascii_case(&chain.bitcoin().to_string())
                                })
                        }
                    };
                if asset_seen || !matches {
                    return Err(mismatch("asset"));
                }
                asset_seen = true;
            }
            "label" | "message" => {}
            _ => return Err(mismatch("parameter")),
        }
    }
    if !amount_seen {
        return Err(mismatch("amount"));
    }
    if asset_id.is_some() && !asset_seen {
        return Err(mismatch("asset"));
    }
    Ok(())
}

/// The Lightning network a swap on `chain` settles on: the Bitcoin network of
/// the chain itself, or the Bitcoin network a Liquid network is pegged to.
fn expected_invoice_network(chain: Chain) -> bitcoin::Network {
    match Network::from(chain) {
        Network::Mainnet => bitcoin::Network::Bitcoin,
        Network::Testnet => bitcoin::Network::Testnet,
        Network::Signet => bitcoin::Network::Signet,
        Network::Regtest => bitcoin::Network::Regtest,
    }
}

/// A maker-issued invoice must be for the network the swap was created on.
fn ensure_invoice_network(invoice: &Bolt11Invoice, chain: Chain) -> Result<(), Error> {
    let expected = expected_invoice_network(chain);
    let actual = invoice.network();
    if actual != expected {
        return Err(Error::Protocol(format!(
            "Invoice is for network {actual}, swap is on {expected}"
        )));
    }
    Ok(())
}

/// The least the maker can pay for `amount` of the input asset.
///
/// A card's fees are denominated in the payout's units, the same as
/// [`maximum_funding`]. `total_fees` is the card's fee function, charged on
/// the converted notional `floor(amount × rate)`, not on the lock amount.
/// At rate 1 this is `amount − total_fees(amount)`. It still over-deducts
/// (the card's total includes fees the caller pays itself, such as its own
/// claim), so a legitimate response clears the floor with room.
fn minimum_payout(amount: u64, rate: f64, total_fees: impl Fn(u64) -> u64) -> Result<u64, Error> {
    let converted = convert_at_rate(amount, rate)?;
    let fees = total_fees(converted);
    if fees >= converted {
        // A floor of zero would accept any claim: a card whose fees take the
        // whole payout (a percentage of 100 or more, or fees that saturate)
        // prices nothing the caller can check.
        return Err(Error::Protocol(
            "Pair fees do not leave a payout".to_string(),
        ));
    }
    Ok(converted - fees)
}

/// The most a caller can be asked to lock for a `payout` under a rate card.
///
/// A card's fees are denominated in the payout's units, so they are added to
/// the payout before converting back at `rate`. `total_fees` is the card's
/// fee for an amount: it is charged on the gross amount (payout plus fees),
/// the smallest one that still covers its own fee, which also bounds a maker
/// that charges the percentage on the payout alone. A pair with a rate other
/// than 1 gets one unit of slack for rounding the rate.
fn maximum_funding(payout: u64, rate: f64, total_fees: impl Fn(u64) -> u64) -> Result<u64, Error> {
    if !(rate.is_finite() && rate > 0.0) {
        return Err(Error::Protocol(format!("Pair rate {rate} is not usable")));
    }
    let mut gross = payout.saturating_add(total_fees(payout));
    let mut settled = false;
    for _ in 0..64 {
        let next = payout.saturating_add(total_fees(gross));
        if next == u64::MAX {
            break;
        }
        if next <= gross {
            settled = true;
            break;
        }
        gross = next;
    }
    if !settled || gross == u64::MAX {
        return Err(Error::Protocol(
            "Pair fees do not leave a payout".to_string(),
        ));
    }
    let converted = ((gross as f64) / rate).ceil();
    if !converted.is_finite() || converted >= u64::MAX as f64 {
        return Err(Error::Protocol(
            "Pair rate conversion overflows".to_string(),
        ));
    }
    let slack = u64::from(rate != 1.0);
    (converted as u64)
        .checked_add(slack)
        .ok_or_else(|| Error::Protocol("Pair rate conversion overflows".to_string()))
}

fn convert_at_rate(amount: u64, rate: f64) -> Result<u64, Error> {
    if !(rate.is_finite() && rate > 0.0) {
        return Err(Error::Protocol(format!("Pair rate {rate} is not usable")));
    }
    let converted = ((amount as f64) * rate).floor();
    if !converted.is_finite() || converted > u64::MAX as f64 {
        return Err(Error::Protocol(
            "Pair rate conversion overflows".to_string(),
        ));
    }
    Ok(converted as u64)
}

/// Nominal block interval, for comparing timeouts that live on different
/// chains. Rough is fine: the cross-leg rule below is a sanity check on the
/// maker's choice of windows, not a consensus computation.
fn nominal_block_interval_secs(chain: Chain) -> u64 {
    match chain {
        Chain::Bitcoin(_) => 600,
        Chain::Liquid(_) => 60,
    }
}

/// A create response whose timeout is already mature, or within
/// `min_headroom_blocks` of a trusted `current_height`, is not one to pay or
/// fund: on the legs the maker refunds, its refund would be valid before or
/// soon after our claim, and a claim then reveals the preimage for nothing.
/// `current_height` must come from the chain client, not from the maker.
fn ensure_timeout_headroom(
    what: &str,
    timeout_block_height: u32,
    current_height: u32,
    min_headroom_blocks: u32,
) -> Result<(), Error> {
    if timeout_block_height == 0 {
        return Err(Error::Protocol(format!(
            "{what} timeout block height must be positive"
        )));
    }
    let earliest_acceptable = current_height.saturating_add(min_headroom_blocks);
    if timeout_block_height <= earliest_acceptable {
        return Err(Error::Protocol(format!(
            "{what} timeout {timeout_block_height} leaves no headroom: current height {current_height} plus the required {min_headroom_blocks} blocks reaches it"
        )));
    }
    Ok(())
}

/// Chain-swap timing from the claimer's side: our claim leg (the server's
/// lock, which the server refunds at its timeout) needs headroom, and our own
/// lock must stay refundable only *after* the server's window has closed. If
/// the server's lock outlives ours, the maker can wait for our refund path
/// to open, see which way we go, and still claim or refund at leisure; it is
/// also simply not the protocol's shape, so the response is refused.
fn ensure_chain_swap_timing(
    lockup_timeout: u32,
    lockup_chain: Chain,
    lockup_height: u32,
    claim_timeout: u32,
    claim_chain: Chain,
    claim_height: u32,
    min_claim_headroom_blocks: u32,
) -> Result<(), Error> {
    ensure_timeout_headroom(
        "Chain swap claim leg",
        claim_timeout,
        claim_height,
        min_claim_headroom_blocks,
    )?;
    // Our own refund path must not already be open; that is not a theft
    // risk for us, but a response shaped like that is not a live swap.
    ensure_timeout_headroom("Chain swap lockup leg", lockup_timeout, lockup_height, 0)?;
    // Nor may it open too late: a lockup the maker never matches is ours
    // again only at this timeout.
    timeout::validate_user_lockup_timeout(lockup_chain, lockup_timeout, lockup_height)?;
    let remaining = |timeout: u32, height: u32, chain: Chain| {
        u64::from(timeout - height) * nominal_block_interval_secs(chain)
    };
    let lockup_remaining = remaining(lockup_timeout, lockup_height, lockup_chain);
    let claim_remaining = remaining(claim_timeout, claim_height, claim_chain);
    if lockup_remaining <= claim_remaining {
        return Err(Error::Protocol(format!(
            "Chain swap lockup timeout (about {lockup_remaining}s away) does not outlast the claim leg timeout (about {claim_remaining}s away)"
        )));
    }
    Ok(())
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
/// Hand-written only to redact `blinding_key`; every other field prints as
/// the derive would. The exhaustive `let Self { .. }` is load-bearing — a
/// field added to the struct later fails to compile here rather than silently
/// going missing from the output.
impl std::fmt::Debug for ClaimDetails {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            detail_type,
            tree,
            amount,
            key_index,
            transaction,
            lockup_address,
            server_public_key,
            timeout_block_height,
            blinding_key,
            preimage_hash,
        } = self;
        f.debug_struct("ClaimDetails")
            .field("detail_type", detail_type)
            .field("tree", tree)
            .field("amount", amount)
            .field("key_index", key_index)
            .field("transaction", transaction)
            .field("lockup_address", lockup_address)
            .field("server_public_key", server_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("preimage_hash", preimage_hash)
            .finish()
    }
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
/// Hand-written only to redact `blinding_key`; see [`ClaimDetails`].
impl std::fmt::Debug for RefundDetails {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            detail_type,
            tree,
            amount,
            key_index,
            transaction,
            lockup_address,
            server_public_key,
            timeout_block_height,
            blinding_key,
        } = self;
        f.debug_struct("RefundDetails")
            .field("detail_type", detail_type)
            .field("tree", tree)
            .field("amount", amount)
            .field("key_index", key_index)
            .field("transaction", transaction)
            .field("lockup_address", lockup_address)
            .field("server_public_key", server_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .finish()
    }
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

/// The swap family a [`MakerQuoteRequest`] prices, as the KaleidoSwap
/// maker's `POST /v2/quote` names it.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum QuoteSwapType {
    Submarine,
    Reverse,
    Chain,
}

/// Body of the KaleidoSwap maker's `POST /v2/quote`: price one amount on a
/// pair. Exactly one of `from_amount` (what the taker sends) and `to_amount`
/// (what it receives) is set; build it with [`Self::from_amount`] or
/// [`Self::to_amount`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
pub struct MakerQuoteRequest {
    pub swap_type: QuoteSwapType,
    /// The pair key, e.g. `"BTC@LN/BTC@L1"`.
    pub pair_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_amount: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_amount: Option<u64>,
}

impl MakerQuoteRequest {
    /// Price sending `amount`, in the input asset's smallest units.
    pub fn from_amount(swap_type: QuoteSwapType, pair_id: impl Into<String>, amount: u64) -> Self {
        Self {
            swap_type,
            pair_id: pair_id.into(),
            from_amount: Some(amount),
            to_amount: None,
        }
    }

    /// Price receiving exactly `amount`, in the output asset's smallest
    /// units: the maker answers the smallest input that pays it out.
    pub fn to_amount(swap_type: QuoteSwapType, pair_id: impl Into<String>, amount: u64) -> Self {
        Self {
            swap_type,
            pair_id: pair_id.into(),
            from_amount: None,
            to_amount: Some(amount),
        }
    }

    fn fixed_amount(&self) -> Result<u64, Error> {
        match (self.from_amount, self.to_amount) {
            (Some(amount), None) | (None, Some(amount)) if amount > 0 => Ok(amount),
            (Some(_), None) | (None, Some(_)) => {
                Err(Error::Protocol("Quote amount must be positive".to_string()))
            }
            _ => Err(Error::Protocol(
                "Quote request must set exactly one of fromAmount and toAmount".to_string(),
            )),
        }
    }
}

/// The fee breakdown of a [`MakerQuoteResponse`], in the output asset's
/// smallest units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct MakerQuoteFees {
    pub protocol: u64,
    pub network: u64,
    /// The maker's service fee.
    pub swap: u64,
    /// The markup of the partner whose key the request carried; `0` without
    /// one.
    #[serde(default)]
    pub partner: u64,
    /// `protocol + network + swap + partner`.
    pub total: u64,
}

/// The KaleidoSwap maker's answer to a [`MakerQuoteRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct MakerQuoteResponse {
    pub pair_id: String,
    /// What the taker sends, in the input asset's smallest units.
    pub from_amount: u64,
    /// What the taker receives after fees, in the output asset's smallest
    /// units. Exactly the request's `to_amount` when it set one.
    pub to_amount: u64,
    /// `to_amount + fees.total`.
    pub gross_output: u64,
    pub fees: MakerQuoteFees,
    /// Output units per input unit, for display.
    pub rate: f64,
    /// The pair hash to pass back on the create as `pairHash`.
    pub hash: String,
    /// Unix seconds past which the quote is stale.
    pub valid_until: i64,
}

impl MakerQuoteResponse {
    /// Check the answer against `request`: same pair, the fixed amount came
    /// back unchanged, and the breakdown adds up.
    pub fn validate(&self, request: &MakerQuoteRequest) -> Result<(), Error> {
        request.fixed_amount()?;
        if self.pair_id != request.pair_id {
            return Err(Error::Protocol(format!(
                "Quote is for pair {}, requested {}",
                self.pair_id, request.pair_id
            )));
        }
        let (side, requested, quoted) = match (request.from_amount, request.to_amount) {
            (Some(from), _) => ("fromAmount", from, self.from_amount),
            (_, Some(to)) => ("toAmount", to, self.to_amount),
            (None, None) => unreachable!("checked by fixed_amount"),
        };
        if requested != quoted {
            return Err(Error::Protocol(format!(
                "Quote {side} mismatch: quoted {quoted}, requested {requested}"
            )));
        }
        let fees = &self.fees;
        let parts = [fees.protocol, fees.network, fees.swap, fees.partner]
            .into_iter()
            .try_fold(0u64, u64::checked_add);
        if parts != Some(fees.total) {
            return Err(Error::Protocol(format!(
                "Quote fees do not add up to their total {}",
                fees.total
            )));
        }
        if self.to_amount.checked_add(fees.total) != Some(self.gross_output) {
            return Err(Error::Protocol(format!(
                "Quote grossOutput {} is not toAmount {} plus fees {}",
                self.gross_output, self.to_amount, fees.total
            )));
        }
        if self.from_amount == 0 || self.to_amount == 0 {
            return Err(Error::Protocol("Quote prices a zero amount".to_string()));
        }
        Ok(())
    }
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
/// Hand-written only to redact `swap_auth` and `blinding_key`; every other
/// field prints as the derive would. The exhaustive `let Self { .. }` is
/// load-bearing — a field added to the struct later fails to compile here
/// rather than silently going missing from the output.
impl std::fmt::Debug for CreateReverseResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            id,
            invoice,
            swap_tree,
            lockup_address,
            refund_public_key,
            timeout_block_height,
            onchain_amount,
            blinding_key,
            asset_id,
            fee_asset_id,
            swap_auth,
            rgb,
            claim_fee_output,
        } = self;
        f.debug_struct("CreateReverseResponse")
            .field("id", id)
            .field("invoice", invoice)
            .field("swap_tree", swap_tree)
            .field("lockup_address", lockup_address)
            .field("refund_public_key", refund_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("onchain_amount", onchain_amount)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("asset_id", asset_id)
            .field("fee_asset_id", fee_asset_id)
            .field("swap_auth", &RedactedSecret(swap_auth))
            .field("rgb", rgb)
            .field("claim_fee_output", claim_fee_output)
            .finish()
    }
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
/// Hand-written only to redact `blinding_key`; every other field prints as
/// the derive would. The exhaustive `let Self { .. }` is load-bearing — a
/// field added to the struct later fails to compile here rather than silently
/// going missing from the output. `CreateChainResponse`'s own `Debug` goes
/// through this one for both legs.
impl std::fmt::Debug for ChainSwapDetails {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            swap_tree,
            lockup_address,
            server_public_key,
            timeout_block_height,
            amount,
            blinding_key,
            refund_address,
            claim_address,
            bip21,
            asset_id,
            fee_asset_id,
            claim_fee_output,
        } = self;
        f.debug_struct("ChainSwapDetails")
            .field("swap_tree", swap_tree)
            .field("lockup_address", lockup_address)
            .field("server_public_key", server_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("amount", amount)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("refund_address", refund_address)
            .field("claim_address", claim_address)
            .field("bip21", bip21)
            .field("asset_id", asset_id)
            .field("fee_asset_id", fee_asset_id)
            .field("claim_fee_output", claim_fee_output)
            .finish()
    }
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
/// Hand-written only to redact `swap_auth`; every other field prints as the
/// derive would. The exhaustive `let Self { .. }` is load-bearing — a field
/// added to the struct later fails to compile here rather than silently going
/// missing from the output.
impl std::fmt::Debug for CreateChainResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            id,
            claim_details,
            lockup_details,
            swap_auth,
        } = self;
        f.debug_struct("CreateChainResponse")
            .field("id", id)
            .field("claim_details", claim_details)
            .field("lockup_details", lockup_details)
            .field("swap_auth", &RedactedSecret(swap_auth))
            .finish()
    }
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

impl std::fmt::Debug for Cooperative<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cooperative")
            .field("swap_id", &self.swap_id)
            .field("signature", &self.signature)
            .field("swap_auth", &RedactedSecret(&self.swap_auth))
            .finish()
    }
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
    use bitcoin::hashes::Hash as _;

    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

    #[macros::test_all]
    fn websocket_url_changes_only_the_parsed_scheme() {
        let cases = [
            ("http://localhost:9001/v2", "ws://localhost:9001/v2/ws"),
            (
                "https://http-maker.example:8443/v2/http/",
                "wss://http-maker.example:8443/v2/http/ws",
            ),
        ];

        for (base_url, expected) in cases {
            assert_eq!(
                BoltzApiClientV2::new(base_url.to_string(), None)
                    .unwrap()
                    .get_ws_url(),
                expected,
            );
        }
    }

    /// A mature or nearly mature timeout must be refused before anything is
    /// paid: the maker refunds at that height, and a claim then only leaks
    /// the preimage.
    #[macros::test_all]
    fn timeout_headroom_refuses_mature_and_tight_timeouts() {
        assert!(ensure_timeout_headroom("x", 0, 10, 0).is_err());
        // Already mature.
        assert!(ensure_timeout_headroom("x", 100, 100, 0).is_err());
        assert!(ensure_timeout_headroom("x", 100, 150, 0).is_err());
        // Exactly at the margin is still too tight; one block past it is fine.
        assert!(ensure_timeout_headroom("x", 112, 100, 12).is_err());
        assert!(ensure_timeout_headroom("x", 113, 100, 12).is_ok());
        assert!(ensure_timeout_headroom("x", 101, 100, 0).is_ok());
        // Saturating: an absurd margin cannot wrap into acceptance.
        assert!(ensure_timeout_headroom("x", u32::MAX, 10, u32::MAX).is_err());
    }

    /// Chain swaps: the claim leg needs headroom, our own lock must not be
    /// refundable yet, and it must outlast the server's lock in wall-clock
    /// terms even when the two legs sit on chains with different intervals.
    #[macros::test_all]
    fn chain_swap_timing_requires_our_lock_to_outlast_the_claim_leg() {
        let btc = Chain::Bitcoin(BitcoinChain::BitcoinRegtest);
        let lbtc = Chain::Liquid(crate::network::LiquidChain::LiquidRegtest);
        // BTC -> L-BTC: our lock 288 BTC blocks out (~48h), claim leg 1440
        // Liquid blocks out (~24h).
        assert!(ensure_chain_swap_timing(100 + 288, btc, 100, 5000 + 1440, lbtc, 5000, 60).is_ok());
        // Claim leg too close.
        assert!(ensure_chain_swap_timing(100 + 288, btc, 100, 5000 + 60, lbtc, 5000, 60).is_err());
        // Claim leg mature.
        assert!(ensure_chain_swap_timing(100 + 288, btc, 100, 4999, lbtc, 5000, 60).is_err());
        // Our lock already refundable.
        assert!(ensure_chain_swap_timing(100, btc, 100, 5000 + 1440, lbtc, 5000, 60).is_err());
        // Our BTC lock (~5h) does not outlast the Liquid claim leg (~24h).
        assert!(ensure_chain_swap_timing(100 + 30, btc, 100, 5000 + 1440, lbtc, 5000, 60).is_err());
        // L-BTC -> BTC: our Liquid lock 2880 blocks (~48h), claim leg 144 BTC blocks (~24h).
        assert!(ensure_chain_swap_timing(5000 + 2880, lbtc, 5000, 100 + 144, btc, 100, 6).is_ok());
        assert!(ensure_chain_swap_timing(5000 + 1440, lbtc, 5000, 100 + 144, btc, 100, 6).is_err());
        // On mainnet our lockup may not wait more than fourteen days.
        let main = Chain::Bitcoin(BitcoinChain::Bitcoin);
        let lmain = Chain::Liquid(LiquidChain::Liquid);
        assert!(
            ensure_chain_swap_timing(100 + 2016, main, 100, 5000 + 1440, lmain, 5000, 60).is_ok()
        );
        assert!(
            ensure_chain_swap_timing(100 + 2017, main, 100, 5000 + 1440, lmain, 5000, 60).is_err()
        );
    }

    /// A currency the SDK has no named accessor for must still survive
    /// deserialization and stay reachable.
    ///
    /// The pair maps used to be one struct field per currency, so serde
    /// dropped every unknown key without a word — an `ARKD` submarine route
    /// the server published simply never reached the caller, and the map came
    /// back one entry shorter with nothing to indicate why. Both directions
    /// are asserted: `to`-side currencies were always fine (they live inside
    /// the inner map), and pinning that here keeps a future refactor from
    /// re-introducing a struct on either level.
    #[test]
    fn pair_maps_keep_currencies_without_a_named_accessor() {
        let sub_pair = |hash: &str, rate: f64| {
            serde_json::json!({
                "hash": hash,
                "rate": rate,
                "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
                "fees": { "percentage": 0.5, "minerFees": 1_000 },
            })
        };
        let raw = serde_json::json!({
            "ARKD":   { "BTC": sub_pair("h1", 1.0) },
            "L-USDT": { "BTC": sub_pair("h2", 0.000012) },
        });
        let parsed: GetSubmarinePairsResponse = serde_json::from_value(raw).unwrap();

        assert!(
            parsed.get("ARKD", "BTC").is_some(),
            "ARKD -> BTC was dropped: {:?}",
            parsed.pairs.keys().collect::<Vec<_>>()
        );
        // The named accessor for a known currency still resolves.
        assert!(parsed.get_lusdt_to_btc_pair().is_some());
        // Serializing puts every currency back at the top level, so a response
        // that is parsed and re-emitted keeps its routes. (Field-level shape is
        // covered elsewhere; this asserts the currency keys specifically.)
        let round_tripped = serde_json::to_value(&parsed).unwrap();
        let mut keys: Vec<_> = round_tripped.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["ARKD".to_string(), "L-USDT".to_string()]);

        // Chain: the source side is where the drop happened (`L-USDT` and
        // `ARKD` both lacked a field), so assert a non-BTC source survives.
        let chain: GetChainPairsResponse = serde_json::from_value(serde_json::json!({
            "L-USDT": { "L-BTC": {
                "hash": "h3",
                "rate": 1.0,
                "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
                "fees": {
                    "percentage": 0.5,
                    "minerFees": { "server": 1_000, "user": { "lockup": 500, "claim": 500 } },
                },
            } },
        }))
        .unwrap();
        assert!(chain.get("L-USDT", "L-BTC").is_some());

        // Reverse: unknown `to` currencies were never dropped — keep it that way.
        let reverse: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
            "BTC": { "ARKD": {
                "hash": "h4",
                "rate": 1.0,
                "limits": { "maximal": 25_000_000, "minimal": 10_000 },
                "fees": { "percentage": 0.5, "minerFees": { "lockup": 500, "claim": 500 } },
            } },
        }))
        .unwrap();
        assert!(reverse.get("BTC", "ARKD").is_some());
    }

    /// Every endpoint `default()` hands out must be a KaleidoSwap maker, and it
    /// must be on the same chain as that network's default chain access — see
    /// `signet_resolves_to_signet_not_testnet3`. Networks we run no maker on
    /// error out; a third-party fallback would hand the caller a counterparty
    /// they never chose.
    /// A swap status must carry the history and failure detail the maker
    /// sends, not just `status`.
    ///
    /// The unmodelled fields were dropped by serde, so callers saw
    /// `{"status": ...}` alone — no `events` to tell what a swap had done, and
    /// no `failureReason` to say why it stopped.
    #[test]
    fn swap_status_keeps_the_maker_history_and_failure_fields() {
        // Exactly what the maker serves for a created reverse swap.
        let body = serde_json::json!({
            "events": [{"kind": "invoice_issued", "ts": 1_786_704_659_i64}],
            "failureDetails": null,
            "failureReason": null,
            "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
            "paymentStatus": "pending",
            "status": "swap.created",
            "type": "reverse",
        });

        let parsed: GetSwapResponse = serde_json::from_value(body).unwrap();
        assert_eq!(parsed.status, "swap.created");
        assert_eq!(parsed.id.as_deref(), Some("01KZZYB138E7C3HZX7Q1YBGAQG"));
        assert_eq!(parsed.swap_type.as_deref(), Some("reverse"));
        assert_eq!(parsed.payment_status.as_deref(), Some("pending"));
        assert_eq!(
            parsed.events.as_deref(),
            Some(
                [SwapEvent {
                    kind: "invoice_issued".to_owned(),
                    ts: 1_786_704_659,
                    data: None,
                }]
                .as_slice()
            ),
        );

        // Round-trips back out under the wire names the maker uses.
        let out = serde_json::to_value(&parsed).unwrap();
        assert_eq!(out["type"], "reverse");
        assert_eq!(out["paymentStatus"], "pending");
        assert_eq!(out["events"][0]["kind"], "invoice_issued");

        // A Boltz maker sends none of them; that must still parse, and must
        // not invent keys on the way back out.
        let boltz: GetSwapResponse =
            serde_json::from_value(serde_json::json!({ "status": "invoice.set" })).unwrap();
        assert_eq!(boltz.status, "invoice.set");
        assert!(boltz.events.is_none());
        let out = serde_json::to_value(&boltz).unwrap();
        assert!(out.get("events").is_none());
        assert!(out.get("type").is_none());
    }

    /// `failureDetails` must never fail a whole swap status. Boltz sends an
    /// object for an amount mismatch, the KaleidoSwap maker a string or
    /// `null`; each is kept as text, so `status` stays readable.
    #[test]
    fn swap_status_keeps_failure_details_sent_as_text_or_object() {
        let parse = |details: Value| -> GetSwapResponse {
            serde_json::from_value(json!({
                "status": "transaction.lockupFailed",
                "failureReason": "invalid amount",
                "failureDetails": details,
            }))
            .unwrap()
        };

        let object = parse(json!({"actual": 50_200, "expected": 50_201}));
        assert_eq!(object.status, "transaction.lockupFailed");
        let text = object.failure_details.as_deref().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            json!({"actual": 50_200, "expected": 50_201}),
        );

        assert_eq!(
            parse(json!("payment timed out")).failure_details.as_deref(),
            Some("payment timed out"),
        );
        assert_eq!(parse(Value::Null).failure_details, None);
        assert_eq!(
            parse(json!(["a", 1])).failure_details.as_deref(),
            Some(r#"["a",1]"#)
        );

        // Absent entirely, as from a server that never sends it.
        let absent: GetSwapResponse =
            serde_json::from_value(json!({"status": "transaction.lockupFailed"})).unwrap();
        assert_eq!(absent.failure_details, None);
        assert!(serde_json::to_value(&absent)
            .unwrap()
            .get("failureDetails")
            .is_none());
    }

    /// The same, through `get_swap` and the response checks every maker
    /// request goes through.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn get_swap_reads_a_status_with_object_failure_details() {
        let body = json!({
            "status": "transaction.lockupFailed",
            "failureReason": "invalid amount",
            "failureDetails": {"actual": 50_200, "expected": 50_201},
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes();
        let (url, maker) = capture_one_request_answering(response);

        let swap = BoltzApiClientV2::new(url, None)
            .unwrap()
            .get_swap("01KZZYB138E7C3HZX7Q1YBGAQG")
            .await
            .unwrap();

        assert!(maker
            .join()
            .unwrap()
            .starts_with("GET /v2/swap/01KZZYB138E7C3HZX7Q1YBGAQG "));
        assert_eq!(swap.status, "transaction.lockupFailed");
        assert!(swap.failure_details.unwrap().contains("50201"));
    }

    /// All three create requests must put the caller's rate lock on the wire.
    ///
    /// `pair_hash` was absent from `CreateReverseRequest` while submarine and
    /// chain both carried it, so the maker had nothing to check a reverse swap
    /// against and created it at whatever the rate happened to be — silently,
    /// on exactly one of the three routes.
    #[test]
    fn every_create_request_serialises_pair_hash() {
        let hash = "20461469e74be40d9faa21ff9d1f654ab30387fbacb9a6e1c9473fab4d7e5f3c";
        let key: PublicKey = "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2"
            .parse()
            .unwrap();

        let reverse = serde_json::to_value(CreateReverseRequest {
            from: "BTC".to_owned(),
            to: "L-BTC".to_owned(),
            claim_public_key: key,
            invoice: None,
            invoice_amount: Some(100_000),
            onchain_amount: None,
            preimage_hash: None,
            pair_hash: Some(hash.to_owned()),
            description: None,
            description_hash: None,
            address: None,
            address_signature: None,
            referral_id: None,
            webhook: None,
            claim_fee_output: None,
        })
        .unwrap();
        assert_eq!(
            reverse["pairHash"], hash,
            "reverse must send the rate lock: {reverse}"
        );

        let submarine = serde_json::to_value(CreateSubmarineRequest {
            from: "L-USDT".to_owned(),
            to: "BTC".to_owned(),
            invoice: "lnbcrt1".to_owned(),
            refund_public_key: key,
            pair_hash: Some(hash.to_owned()),
            referral_id: None,
            webhook: None,
        })
        .unwrap();
        assert_eq!(submarine["pairHash"], hash);

        // Omitted stays omitted — the field is optional, not defaulted.
        let without = serde_json::to_value(CreateReverseRequest {
            from: "BTC".to_owned(),
            to: "L-BTC".to_owned(),
            claim_public_key: key,
            invoice: None,
            invoice_amount: Some(100_000),
            onchain_amount: None,
            preimage_hash: None,
            pair_hash: None,
            description: None,
            description_hash: None,
            address: None,
            address_signature: None,
            referral_id: None,
            webhook: None,
            claim_fee_output: None,
        })
        .unwrap();
        assert!(without.get("pairHash").is_none());
    }

    /// A chain create response as the KaleidoSwap maker sends it, with or
    /// without the credential.
    fn chain_create_response_json(swap_auth: Option<&str>) -> serde_json::Value {
        let mut value = serde_json::json!({
            "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
            "claimDetails": {
                "swapTree": {
                    "claimLeaf": {"output": "00", "version": 196},
                    "refundLeaf": {"output": "01", "version": 196},
                },
                "lockupAddress": "bcrt1qclaim",
                "serverPublicKey":
                    "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
                "timeoutBlockHeight": 200,
                "amount": 100_000,
            },
            "lockupDetails": {
                "swapTree": {
                    "claimLeaf": {"output": "02", "version": 196},
                    "refundLeaf": {"output": "03", "version": 196},
                },
                "lockupAddress": "bcrt1qlockup",
                "serverPublicKey":
                    "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
                "timeoutBlockHeight": 300,
                "amount": 100_000,
            },
        });
        if let Some(swap_auth) = swap_auth {
            value["swapAuth"] = serde_json::json!(swap_auth);
        }
        value
    }

    /// A BOLT11 invoice on `network` for `amount_msat`, signed with a fixed
    /// test key, committing to `payment_hash`.
    fn signed_invoice(
        network: lightning_invoice::Currency,
        amount_msat: Option<u64>,
        payment_hash: sha256::Hash,
    ) -> String {
        use lightning_invoice::{InvoiceBuilder, PaymentSecret};
        let secp = secp256k1::Secp256k1::new();
        let key = secp256k1::SecretKey::from_slice(&[41u8; 32]).unwrap();
        let builder = InvoiceBuilder::new(network)
            .description("reverse swap".to_string())
            .payment_hash(payment_hash)
            .payment_secret(PaymentSecret([7u8; 32]))
            .duration_since_epoch(std::time::Duration::from_secs(1_726_000_000))
            .min_final_cltv_expiry_delta(144);
        let builder = match amount_msat {
            Some(amount_msat) => builder.amount_milli_satoshis(amount_msat),
            None => builder,
        };
        builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string()
    }

    fn reverse_create_response(
        invoice: Option<String>,
        onchain_amount: u64,
    ) -> CreateReverseResponse {
        serde_json::from_value(serde_json::json!({
            "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
            "invoice": invoice,
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "lockupAddress": "bcrt1qlockup",
            "refundPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "timeoutBlockHeight": 200,
            "onchainAmount": onchain_amount,
        }))
        .unwrap()
    }

    #[macros::test_all]
    fn claim_fee_output_is_sent_only_when_asked_and_checked_against_the_fee_asset() {
        let mut request = reverse_create_request(Some(10_000));
        assert!(serde_json::to_value(&request)
            .unwrap()
            .get("claimFeeOutput")
            .is_none());
        request.claim_fee_output = Some(true);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["claimFeeOutput"],
            serde_json::json!(true)
        );

        let output: ClaimFeeOutput =
            serde_json::from_value(serde_json::json!({ "assetId": "aa", "amount": 250 })).unwrap();
        assert_eq!(output.validated_amount(Some("aa")).unwrap(), 250);
        assert!(output.validated_amount(Some("bb")).is_err());
        assert!(output.validated_amount(None).is_err());
        let zero = ClaimFeeOutput {
            amount: 0,
            ..output
        };
        assert!(zero.validated_amount(Some("aa")).is_err());
    }

    fn reverse_create_request(invoice_amount: Option<u64>) -> CreateReverseRequest {
        CreateReverseRequest {
            from: "BTC".to_string(),
            to: "BTC".to_string(),
            claim_public_key: PublicKey::from_str(
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            )
            .unwrap(),
            invoice: None,
            invoice_amount,
            onchain_amount: None,
            preimage_hash: None,
            description: None,
            description_hash: None,
            address: None,
            address_signature: None,
            referral_id: None,
            webhook: None,
            pair_hash: None,
            claim_fee_output: None,
        }
    }

    fn chain_create_request(
        user_lock_amount: Option<u64>,
        server_lock_amount: Option<u64>,
    ) -> CreateChainRequest {
        CreateChainRequest {
            from: "BTC".to_string(),
            to: "L-BTC".to_string(),
            preimage_hash: sha256::Hash::hash(&[1u8; 32]),
            claim_public_key: None,
            refund_public_key: None,
            user_lock_amount,
            server_lock_amount,
            pair_hash: None,
            referral_id: None,
            webhook: None,
            claim_fee_output: None,
        }
    }

    fn chain_create_response(lockup_amount: u64, claim_amount: u64) -> CreateChainResponse {
        let mut value = chain_create_response_json(None);
        value["lockupDetails"]["amount"] = serde_json::json!(lockup_amount);
        value["claimDetails"]["amount"] = serde_json::json!(claim_amount);
        serde_json::from_value(value).unwrap()
    }

    /// The maker generates the invoice, so its amount has to be the one the
    /// caller asked for: an automated payer pays whatever the invoice says.
    #[test]
    fn reverse_invoice_amount_must_match_the_request() {
        use lightning_invoice::Currency as LnCurrency;
        let hash = sha256::Hash::hash(&[9u8; 32]);
        let invoice_for = |sat: Option<u64>| {
            Some(signed_invoice(
                LnCurrency::Regtest,
                sat.map(|sat| sat * 1_000),
                hash,
            ))
        };

        reverse_create_response(invoice_for(Some(100_000)), 99_000)
            .validate_amounts(&reverse_create_request(Some(100_000)), None)
            .unwrap();

        // A tenfold invoice with the right payment hash.
        let err = reverse_create_response(invoice_for(Some(1_000_000)), 99_000)
            .validate_amounts(&reverse_create_request(Some(100_000)), None)
            .unwrap_err();
        assert!(err.to_string().contains("amount mismatch"), "{err}");

        // An amountless invoice lets the payer pick, which is the maker's
        // choice again once it is in a "pay this" instruction.
        let err = reverse_create_response(invoice_for(None), 99_000)
            .validate_amounts(&reverse_create_request(Some(100_000)), None)
            .unwrap_err();
        assert!(err.to_string().contains("no amount"), "{err}");

        // No invoice at all for a request the maker should have invoiced.
        let err = reverse_create_response(None, 99_000)
            .validate_amounts(&reverse_create_request(Some(100_000)), None)
            .unwrap_err();
        assert!(err.to_string().contains("no invoice"), "{err}");

        // Checked arithmetic: a request amount that does not fit in msat.
        assert!(reverse_create_response(invoice_for(Some(100_000)), 99_000)
            .validate_amounts(&reverse_create_request(Some(u64::MAX)), None)
            .is_err());
        assert!(reverse_create_response(invoice_for(Some(100_000)), 99_000)
            .validate_amounts(&reverse_create_request(Some(0)), None)
            .is_err());

        // A request that brought its own invoice has nothing to bind here.
        reverse_create_response(invoice_for(Some(1_000_000)), 99_000)
            .validate_amounts(&reverse_create_request(None), None)
            .unwrap();
    }

    /// With the accepted rate card, the payout must clear the floor the card
    /// implies — a floor, so a cheaper maker passes.
    #[test]
    fn reverse_payout_is_bounded_by_the_accepted_pair_card() {
        use lightning_invoice::Currency as LnCurrency;
        let hash = sha256::Hash::hash(&[9u8; 32]);
        let invoice = Some(signed_invoice(LnCurrency::Regtest, Some(100_000_000), hash));
        let pair: ReversePair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
        }))
        .unwrap();
        // 100_000 - 500 (0.5%) - 300 - 200 = 99_000.
        let request = reverse_create_request(Some(100_000));
        reverse_create_response(invoice.clone(), 99_000)
            .validate_amounts(&request, Some(&pair))
            .unwrap();
        reverse_create_response(invoice.clone(), 99_500)
            .validate_amounts(&request, Some(&pair))
            .unwrap();
        let err = reverse_create_response(invoice, 98_999)
            .validate_amounts(&request, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("below"), "{err}");
    }

    /// With `onchainAmount` the maker picks the invoice: the payout has to be
    /// exactly what was asked, and the card bounds what it may invoice.
    #[test]
    fn reverse_onchain_amount_is_locked_exactly_and_bounds_the_invoice() {
        use lightning_invoice::Currency as LnCurrency;
        let hash = sha256::Hash::hash(&[9u8; 32]);
        let invoice_for =
            |sat: u64| Some(signed_invoice(LnCurrency::Regtest, Some(sat * 1_000), hash));
        let pair: ReversePair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
        }))
        .unwrap();
        let request = CreateReverseRequest {
            onchain_amount: Some(99_000),
            ..reverse_create_request(None)
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap()["onchainAmount"],
            99_000
        );

        // 99_000 + 0.5% of 100_000 + 500 = 100_000 is the most it costs.
        for invoice in [99_990, 100_000] {
            reverse_create_response(invoice_for(invoice), 99_000)
                .validate_amounts(&request, Some(&pair))
                .unwrap();
        }
        let err = reverse_create_response(invoice_for(100_001), 99_000)
            .validate_amounts(&request, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("above"), "{err}");

        // Without the accepted card nothing bounds the invoice.
        let err = reverse_create_response(invoice_for(100_000), 99_000)
            .validate_amounts(&request, None)
            .unwrap_err();
        assert!(err.to_string().contains("pair card"), "{err}");

        // Exactly the amount asked, not more and not less.
        for payout in [98_999, 99_001] {
            let err = reverse_create_response(invoice_for(100_000), payout)
                .validate_amounts(&request, Some(&pair))
                .unwrap_err();
            assert!(err.to_string().contains("mismatch"), "{err}");
        }

        // The payer still needs an invoice with an amount to pay.
        let err = reverse_create_response(None, 99_000)
            .validate_amounts(&request, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("no invoice"), "{err}");
        let err = reverse_create_response(
            Some(signed_invoice(LnCurrency::Regtest, None, hash)),
            99_000,
        )
        .validate_amounts(&request, Some(&pair))
        .unwrap_err();
        assert!(err.to_string().contains("no amount"), "{err}");

        // One amount, never both, never zero.
        let both = CreateReverseRequest {
            invoice_amount: Some(100_000),
            ..request.clone()
        };
        assert!(reverse_create_response(invoice_for(100_000), 99_000)
            .validate_amounts(&both, Some(&pair))
            .is_err());
        let zero = CreateReverseRequest {
            onchain_amount: Some(0),
            ..reverse_create_request(None)
        };
        assert!(reverse_create_response(invoice_for(100_000), 0)
            .validate_amounts(&zero, Some(&pair))
            .is_err());
    }

    fn maker_quote_response(from: u64, to: u64) -> MakerQuoteResponse {
        serde_json::from_value(serde_json::json!({
            "pairId": "BTC@LN/BTC@L1",
            "fromAmount": from,
            "toAmount": to,
            "grossOutput": to + 683,
            "fees": { "protocol": 0, "network": 180, "swap": 503, "total": 683 },
            "rate": 1.0,
            "hash": "h",
            "validUntil": 1_800_000_000,
        }))
        .unwrap()
    }

    #[test]
    fn maker_quote_request_sends_exactly_one_amount() {
        let to = MakerQuoteRequest::to_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 100_000);
        assert_eq!(
            serde_json::to_value(&to).unwrap(),
            serde_json::json!({
                "swapType": "reverse",
                "pairId": "BTC@LN/BTC@L1",
                "toAmount": 100_000,
            })
        );
        let from = MakerQuoteRequest::from_amount(QuoteSwapType::Submarine, "BTC@L1/BTC@LN", 5_000);
        assert_eq!(
            serde_json::to_value(&from).unwrap(),
            serde_json::json!({
                "swapType": "submarine",
                "pairId": "BTC@L1/BTC@LN",
                "fromAmount": 5_000,
            })
        );
        for bad in [
            MakerQuoteRequest {
                from_amount: Some(1),
                ..to.clone()
            },
            MakerQuoteRequest {
                to_amount: None,
                ..to.clone()
            },
            MakerQuoteRequest::to_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 0),
        ] {
            assert!(bad.fixed_amount().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn maker_quote_answer_must_keep_the_fixed_amount_and_add_up() {
        let to = MakerQuoteRequest::to_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 100_000);
        maker_quote_response(100_683, 100_000)
            .validate(&to)
            .unwrap();
        let err = maker_quote_response(100_683, 99_999)
            .validate(&to)
            .unwrap_err();
        assert!(err.to_string().contains("toAmount mismatch"), "{err}");

        let from = MakerQuoteRequest::from_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 100_683);
        maker_quote_response(100_683, 100_000)
            .validate(&from)
            .unwrap();
        let err = maker_quote_response(100_684, 100_000)
            .validate(&from)
            .unwrap_err();
        assert!(err.to_string().contains("fromAmount mismatch"), "{err}");

        let mut other_pair = maker_quote_response(100_683, 100_000);
        other_pair.pair_id = "BTC@LN/L-BTC@LIQUID".into();
        assert!(other_pair.validate(&to).is_err());

        let mut short_total = maker_quote_response(100_683, 100_000);
        short_total.fees.total = 600;
        assert!(short_total.validate(&to).is_err());

        let mut inflated_gross = maker_quote_response(100_683, 100_000);
        inflated_gross.gross_output += 1;
        assert!(inflated_gross.validate(&to).is_err());
    }

    #[test]
    fn accepted_pair_requires_the_pinned_hash() {
        let pairs: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
            "BTC": { "BTC": {
                "hash": "h1",
                "rate": 1.0,
                "limits": { "maximal": 25_000_000, "minimal": 10_000 },
                "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
            }},
        }))
        .unwrap();
        assert!(pairs.accepted("BTC", "BTC", None).unwrap().is_none());
        assert_eq!(
            pairs
                .accepted("BTC", "BTC", Some("h1"))
                .unwrap()
                .unwrap()
                .hash,
            "h1"
        );
        assert!(pairs.accepted("BTC", "BTC", Some("h2")).is_err());
        assert!(pairs.accepted("BTC", "L-BTC", Some("h1")).is_err());
    }

    #[test]
    fn retained_pair_card_keeps_its_terms_for_its_hash() {
        let first: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
            "BTC": { "BTC": {
                "hash": "h1",
                "rate": 1.0,
                "limits": { "maximal": 25_000_000, "minimal": 10_000 },
                "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
            }},
        }))
        .unwrap();
        let mut retained = RetainedPairCards::default();
        retained.remember_reverse(&first).unwrap();
        retained.remember_reverse(&first).unwrap();
        assert!(RetainedPairCards::accepted(
            &retained.reverse,
            "BTC",
            "BTC",
            Some("unknown"),
            "reverse",
        )
        .is_err());
        assert_eq!(
            RetainedPairCards::accepted(&retained.reverse, "BTC", "BTC", Some("h1"), "reverse")
                .unwrap()
                .unwrap()
                .rate,
            1.0
        );

        let changed: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
            "BTC": { "BTC": {
                "hash": "h1",
                "rate": 0.5,
                "limits": { "maximal": 25_000_000, "minimal": 10_000 },
                "fees": { "percentage": 2.0, "minerFees": { "lockup": 300, "claim": 200 } },
            }},
        }))
        .unwrap();
        retained.remember_reverse(&changed).unwrap();
        let err =
            RetainedPairCards::accepted(&retained.reverse, "BTC", "BTC", Some("h1"), "reverse")
                .unwrap_err();
        assert!(err.to_string().contains("different reverse pair cards"));
        assert!(
            RetainedPairCards::accepted(&retained.reverse, "BTC", "BTC", None, "reverse")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_retained_pair_card_follows_live_limits_and_miner_fees() {
        let limits =
            serde_json::json!({ "maximal": 9_000, "minimal": 1_000, "maximalZeroConf": 0 });
        let moved = serde_json::json!({ "maximal": 8_000, "minimal": 2_000, "maximalZeroConf": 5 });
        let user = serde_json::json!({ "lockup": 3, "claim": 4 });
        let submarine = |limits: &serde_json::Value, miner: u64, percentage: f64| {
            serde_json::from_value::<GetSubmarinePairsResponse>(serde_json::json!({
                "BTC": { "BTC": { "hash": "h", "rate": 1.0, "limits": limits,
                    "fees": { "percentage": percentage, "minerFees": miner } } },
            }))
            .unwrap()
        };
        let reverse = |limits: &serde_json::Value, miner: u64, percentage: f64| {
            serde_json::from_value::<GetReversePairsResponse>(serde_json::json!({
                "BTC": { "BTC": { "hash": "h", "rate": 1.0, "limits": limits,
                    "fees": { "percentage": percentage,
                        "minerFees": { "lockup": miner, "claim": 4 } } } },
            }))
            .unwrap()
        };
        let chain = |limits: &serde_json::Value, miner: u64, percentage: f64| {
            serde_json::from_value::<GetChainPairsResponse>(serde_json::json!({
                "BTC": { "BTC": { "hash": "h", "rate": 1.0, "limits": limits,
                    "fees": { "percentage": percentage,
                        "minerFees": { "server": miner, "user": user } } } },
            }))
            .unwrap()
        };
        let mut retained = RetainedPairCards::default();
        macro_rules! check {
            ($cards:ident, $remember:ident, $miner:expr) => {{
                let get = |retained: &RetainedPairCards| {
                    RetainedPairCards::accepted(&retained.$cards, "BTC", "BTC", Some("h"), "k")
                };
                retained.$remember(&$cards(&limits, 100, 0.5)).unwrap();
                retained.$remember(&$cards(&moved, 250, 0.5)).unwrap();
                let card = get(&retained).unwrap().unwrap();
                assert_eq!(card.limits.maximal, 8_000);
                assert_eq!(card.limits.minimal, 2_000);
                assert_eq!($miner(&card.fees.miner_fees), 250);
                // Other terms under the hash stay refused, also once the
                // first ones are back.
                retained.$remember(&$cards(&moved, 250, 0.6)).unwrap();
                assert!(get(&retained).is_err());
                retained.$remember(&$cards(&limits, 100, 0.5)).unwrap();
                assert!(get(&retained).is_err());
            }};
        }
        check!(submarine, remember_submarine, |fee: &u64| *fee);
        check!(reverse, remember_reverse, |fee: &PairMinerFees| fee.lockup);
        check!(chain, remember_chain, |fee: &ChainMinerFees| fee.server);
    }

    #[test]
    fn retained_pair_cards_drop_the_ones_not_served_for_longest() {
        let card = |hash: String| {
            serde_json::json!({
                "hash": hash,
                "rate": 1.0,
                "limits": { "maximal": 9_000, "minimal": 1_000 },
                "fees": { "percentage": 0.5, "minerFees": { "lockup": 1, "claim": 1 } },
            })
        };
        let parse = |pairs| serde_json::from_value::<GetReversePairsResponse>(pairs).unwrap();
        let mut retained = RetainedPairCards::default();
        // One route's price moves on every read, the other's never does.
        let reads = 3 * MAX_RETAINED_CARDS_PER_ROUTE;
        for n in 0..reads {
            let pairs = serde_json::json!({
                "BTC": { "L-USDT": card(format!("h{n}")), "BTC": card("still".into()) },
            });
            retained.remember_reverse(&parse(pairs)).unwrap();
        }
        assert_eq!(retained.reverse.len(), MAX_RETAINED_CARDS_PER_ROUTE + 1);
        let get = |to: &str, hash: &str| {
            RetainedPairCards::accepted(&retained.reverse, "BTC", to, Some(hash), "reverse")
        };
        assert!(get("BTC", "still").is_ok());
        assert!(get("L-USDT", &format!("h{}", reads - 1)).is_ok());
        assert!(get(
            "L-USDT",
            &format!("h{}", reads - MAX_RETAINED_CARDS_PER_ROUTE)
        )
        .is_ok());
        assert!(get("L-USDT", "h0").is_err());

        // Invented routes are refused and push no card out.
        let flood: serde_json::Map<_, _> = (0..MAX_RETAINED_ROUTES)
            .map(|n| (format!("T{n}"), card(format!("f{n}"))))
            .collect();
        let flood = parse(serde_json::json!({ "BTC": flood }));
        assert!(retained.remember_reverse(&flood).is_err());
        assert_eq!(retained.reverse.len(), MAX_RETAINED_CARDS_PER_ROUTE + 1);
    }

    #[test]
    fn reverse_supplied_invoice_is_bounded_by_the_accepted_pair_card() {
        use lightning_invoice::Currency as LnCurrency;
        let hash = sha256::Hash::hash(&[9u8; 32]);
        let invoice = signed_invoice(LnCurrency::Regtest, Some(100_000_000), hash);
        let pair: ReversePair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
        }))
        .unwrap();
        let mut request = reverse_create_request(None);
        request.invoice = Some(invoice.clone());
        reverse_create_response(Some(invoice.clone()), 99_000)
            .validate_amounts(&request, Some(&pair))
            .unwrap();
        let err = reverse_create_response(Some(invoice.clone()), 1)
            .validate_amounts(&request, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("below"), "{err}");
        // Without an accepted pair the response is a fresh quote.
        reverse_create_response(Some(invoice), 1)
            .validate_amounts(&request, None)
            .unwrap();
    }

    fn submarine_response(expected_amount: u64, bip21: &str) -> CreateSubmarineResponse {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/lusdt-v1/wire-contract.json"
        ))
        .unwrap();
        let mut wire = fixture["create"]["submarine"]["response"].clone();
        wire["expectedAmount"] = serde_json::json!(expected_amount);
        wire["bip21"] = serde_json::json!(bip21);
        serde_json::from_value(wire).unwrap()
    }

    #[test]
    fn submarine_amount_is_bounded_by_the_invoice_and_accepted_pair() {
        use lightning_invoice::Currency as LnCurrency;
        let invoice = signed_invoice(
            LnCurrency::Regtest,
            Some(100_000_000),
            sha256::Hash::hash(&[3u8; 32]),
        );
        let pair: SubmarinePair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 1_000, "maximalZeroConf": 0 },
            "fees": { "percentage": 0.1, "minerFees": 500 },
        }))
        .unwrap();
        // 100_000 + 101 (0.1% of the gross 100_601) + 500.
        let address = submarine_response(0, "").address;
        submarine_response(100_600, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap();
        submarine_response(100_601, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap();
        let err = submarine_response(100_602, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("above"), "{err}");
        assert!(submarine_response(0, "")
            .validate_amounts(&invoice, None)
            .is_err());
        // The same inflated amount is a fresh quote without an accepted pair.
        submarine_response(100_602, "")
            .validate_amounts(&invoice, None)
            .unwrap();

        let asset_id = submarine_response(0, "")
            .asset_id
            .expect("the fixture swaps a Liquid asset");
        let agreeing = format!("bitcoin:{address}?amount=0.001006&assetid={asset_id}");
        submarine_response(100_600, &agreeing)
            .validate_amounts(&invoice, Some(&pair))
            .unwrap();
        // A plain L-BTC response carries no assetId, and the maker's bip21
        // names the network's L-BTC asset.
        let mut lbtc = submarine_response(100_600, "");
        lbtc.asset_id = None;
        let lbtc_asset = LiquidChain::LiquidRegtest.bitcoin().to_string();
        lbtc.bip21 = format!("liquidnetwork:{address}?amount=0.001006&assetid={lbtc_asset}");
        lbtc.validate_amounts(&invoice, Some(&pair)).unwrap();
        lbtc.bip21 = format!("liquidnetwork:{address}?amount=0.001006");
        lbtc.validate_amounts(&invoice, Some(&pair)).unwrap();
        for bad in [
            format!(
                "liquidnetwork:{address}?amount=0.001006&assetid={}",
                "ab".repeat(32)
            ),
            format!("bitcoin:{address}?amount=0.001006&assetid={lbtc_asset}"),
        ] {
            lbtc.bip21 = bad.clone();
            assert!(
                lbtc.validate_amounts(&invoice, Some(&pair)).is_err(),
                "{bad}"
            );
        }
        for bad in [
            format!("bitcoin:{address}?amount=0.002"),
            "bitcoin:bcrt1qother?amount=0.001006".to_string(),
            format!("https:{address}?amount=0.001006"),
            format!("bitcoin:{address}?amount=0.001006&amount=0.001006"),
            format!(
                "bitcoin:{address}?amount=0.001006&assetid={}",
                "ab".repeat(32)
            ),
            format!("bitcoin:{address}?amount=0.001006&req-extra=1"),
            format!("bitcoin:{address}?amount=0.001006&req%2Dextra=1"),
            format!("bitcoin:{address}?amount=0.001006&lightning=lnbcrt1"),
            format!("bitcoin:{address}?amoun%74=0.002&amount=0.001006"),
            format!("bitcoin:{address}"),
        ] {
            let err = submarine_response(100_600, &bad)
                .validate_amounts(&invoice, Some(&pair))
                .unwrap_err();
            assert!(err.to_string().contains("bip21"), "{err}");
        }
    }

    /// A maker-issued invoice for another network is refused before anything
    /// is paid, on Bitcoin and on the Liquid network pegged to it alike.
    #[test]
    fn maker_invoice_must_be_for_the_swap_network() {
        use lightning_invoice::Currency as LnCurrency;
        let preimage = Preimage::from_vec(vec![5u8; 32]).unwrap();
        let regtest = reverse_create_response(
            Some(signed_invoice(
                LnCurrency::Regtest,
                Some(1_000),
                preimage.sha256,
            )),
            1,
        );
        let mainnet = reverse_create_response(
            Some(signed_invoice(
                LnCurrency::Bitcoin,
                Some(1_000),
                preimage.sha256,
            )),
            1,
        );
        let bitcoin_regtest = Chain::Bitcoin(BitcoinChain::BitcoinRegtest);
        let liquid_regtest = Chain::Liquid(crate::network::LiquidChain::LiquidRegtest);

        regtest
            .validate_invoice(&preimage, bitcoin_regtest)
            .unwrap();
        regtest.validate_invoice(&preimage, liquid_regtest).unwrap();
        let err = mainnet
            .validate_invoice(&preimage, bitcoin_regtest)
            .unwrap_err();
        assert!(err.to_string().contains("network"), "{err}");
        assert!(mainnet.validate_invoice(&preimage, liquid_regtest).is_err());
        mainnet
            .validate_invoice(&preimage, Chain::Bitcoin(BitcoinChain::Bitcoin))
            .unwrap();
        // The hash check still comes first.
        let other = Preimage::from_vec(vec![6u8; 32]).unwrap();
        assert!(regtest.validate_invoice(&other, bitcoin_regtest).is_err());
    }

    #[test]
    fn submarine_internal_hop_is_optional_and_round_trips() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/lusdt-v1/wire-contract.json"
        ))
        .unwrap();
        let mut wire = fixture["create"]["submarine"]["response"].clone();
        let legacy: CreateSubmarineResponse = serde_json::from_value(wire.clone()).unwrap();
        assert!(legacy.internal_hop.is_none());
        assert!(serde_json::to_value(legacy)
            .unwrap()
            .get("internalHop")
            .is_none());
        wire["internalHop"] = serde_json::json!({"payeeId": "recipient-123"});
        let current: CreateSubmarineResponse = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            current.internal_hop.as_ref().unwrap().payee_id,
            "recipient-123"
        );
        assert_eq!(
            serde_json::to_value(current).unwrap()["internalHop"],
            wire["internalHop"]
        );
    }

    #[test]
    fn reverse_invoice_uses_source_network_for_liquid_testnet() {
        use crate::network::LiquidChain;
        use lightning_invoice::Currency as LnCurrency;
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/lusdt-v1/wire-contract.json"
        ))
        .unwrap();
        let request = &fixture["create"]["reverse"]["request"];
        let preimage =
            Preimage::from_sha256_str(request["preimageHash"].as_str().unwrap()).unwrap();
        let key = PublicKey::from_str(request["claimPublicKey"].as_str().unwrap()).unwrap();
        let mut response: CreateReverseResponse =
            serde_json::from_value(fixture["create"]["reverse"]["response"].clone()).unwrap();
        let liquid = LiquidChain::LiquidTestnet;
        response.fee_asset_id = Some(liquid.bitcoin().to_string());
        let script = LiquidSwapScript::reverse_from_swap_resp(&response, key).unwrap();
        response.lockup_address = script.to_address(liquid).unwrap().to_string();
        let assets = LiquidAssetContext::from_asset_ids(
            response.asset_id.as_deref(),
            response.fee_asset_id.as_deref(),
        )
        .unwrap();
        let source = Chain::Bitcoin(BitcoinChain::BitcoinSignet);
        let destination = Chain::Liquid(liquid);
        response.invoice = Some(signed_invoice(
            LnCurrency::Signet,
            Some(1_000),
            preimage.sha256,
        ));
        response
            .validate_with_source_and_asset_context(
                &preimage,
                &key,
                source,
                destination,
                Some(Currency::LUsdt),
                assets,
            )
            .unwrap();
        response.invoice = Some(signed_invoice(
            LnCurrency::BitcoinTestnet,
            Some(1_000),
            preimage.sha256,
        ));
        let error = response
            .validate_with_source_and_asset_context(
                &preimage,
                &key,
                source,
                destination,
                Some(Currency::LUsdt),
                assets,
            )
            .unwrap_err();
        assert!(error.message().contains("network"), "{error}");
    }

    /// Whichever leg the request fixed must come back exactly as requested;
    /// the later lockup checks only enforce what the response says.
    #[test]
    fn chain_amounts_must_match_the_request() {
        chain_create_response(60_000, 59_000)
            .validate_amounts(&chain_create_request(Some(60_000), None), None)
            .unwrap();
        // The response asks the caller to lock ten times the request.
        let err = chain_create_response(600_000, 59_000)
            .validate_amounts(&chain_create_request(Some(60_000), None), None)
            .unwrap_err();
        assert!(err.to_string().contains("lockup amount mismatch"), "{err}");

        chain_create_response(61_000, 60_000)
            .validate_amounts(&chain_create_request(None, Some(60_000)), None)
            .unwrap();
        // The response promises a fraction of the requested payout.
        let err = chain_create_response(61_000, 6_000)
            .validate_amounts(&chain_create_request(None, Some(60_000)), None)
            .unwrap_err();
        assert!(err.to_string().contains("claim amount mismatch"), "{err}");

        // Both fixed, both must hold.
        chain_create_response(61_000, 60_000)
            .validate_amounts(&chain_create_request(Some(61_000), Some(60_000)), None)
            .unwrap();
        assert!(chain_create_response(61_000, 60_000)
            .validate_amounts(&chain_create_request(Some(61_000), Some(60_001)), None)
            .is_err());

        // Neither fixed: no binding, but never a zero leg.
        chain_create_response(61_000, 60_000)
            .validate_amounts(&chain_create_request(None, None), None)
            .unwrap();
        assert!(chain_create_response(0, 60_000)
            .validate_amounts(&chain_create_request(None, None), None)
            .is_err());
        assert!(chain_create_response(61_000, 0)
            .validate_amounts(&chain_create_request(None, Some(0)), None)
            .is_err());
    }

    #[test]
    fn a_chain_lockup_bip21_must_agree_with_the_lockup_leg() {
        let request = chain_create_request(Some(60_000), None);
        let mut response = chain_create_response(60_000, 59_000);
        let address = response.lockup_details.lockup_address.clone();
        let mut check = |bip21: String| {
            response.lockup_details.bip21 = Some(bip21);
            response.validate_amounts(&request, None)
        };
        check(format!("bitcoin:{address}?amount=0.0006&label=swap")).unwrap();
        for bad in [
            format!("bitcoin:{address}?amount=0.006"),
            "bitcoin:bcrt1qother?amount=0.0006".to_string(),
            format!("bitcoin:{address}"),
        ] {
            let err = check(bad).unwrap_err();
            assert!(err.to_string().contains("Chain swap bip21"), "{err}");
        }
    }

    /// The leg the maker computes is bounded by the accepted rate card.
    #[test]
    fn chain_computed_leg_is_bounded_by_the_accepted_pair_card() {
        let pair: ChainPair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
            "fees": {
                "percentage": 0.1,
                "minerFees": { "server": 100, "user": { "lockup": 200, "claim": 300 } },
            },
        }))
        .unwrap();
        // total(100_000) = 100 (0.1%) + 300 + 200 + 100 = 700.
        let user_fixed = chain_create_request(Some(100_000), None);
        chain_create_response(100_000, 99_300)
            .validate_amounts(&user_fixed, Some(&pair))
            .unwrap();
        chain_create_response(100_000, 99_800)
            .validate_amounts(&user_fixed, Some(&pair))
            .unwrap();
        let err = chain_create_response(100_000, 99_299)
            .validate_amounts(&user_fixed, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("below"), "{err}");

        // 100_000 + 101 (0.1% of the gross 100_701) + 600.
        let server_fixed = chain_create_request(None, Some(100_000));
        chain_create_response(100_701, 100_000)
            .validate_amounts(&server_fixed, Some(&pair))
            .unwrap();
        chain_create_response(100_200, 100_000)
            .validate_amounts(&server_fixed, Some(&pair))
            .unwrap();
        let err = chain_create_response(100_702, 100_000)
            .validate_amounts(&server_fixed, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("above"), "{err}");

        // An unusable rate is an error, not a pass.
        let mut broken = pair.clone();
        broken.rate = 0.0;
        assert!(chain_create_response(100_000, 99_300)
            .validate_amounts(&user_fixed, Some(&broken))
            .is_err());
    }

    /// Fees are in the payout's units, so on an asset pair they are added to
    /// the payout before converting back at the rate.
    #[test]
    fn maximum_funding_converts_the_fees_with_the_payout() {
        // USDT-RGB@L1/BTC@LN: 0.65% + 1000 sat on a 27_455 sat invoice. The
        // maker asks for 21_004_201 units of the asset for a gross 28_641 sat.
        let fees = |amount: u64| ((0.65 / 100.0) * amount as f64).ceil() as u64 + 1_000;
        let maximum = maximum_funding(27_455, 0.001_363_584_3, fees).unwrap();
        assert_eq!(maximum, 21_004_937);
        assert!(maximum >= 21_004_201);

        // Rate 1.0 keeps the payout's own units: 100_000 + 101 + 500.
        let fees = |amount: u64| ((0.1 / 100.0) * amount as f64).ceil() as u64 + 500;
        assert_eq!(maximum_funding(100_000, 1.0, fees).unwrap(), 100_601);
        // No fees, no slack.
        assert_eq!(maximum_funding(100_000, 1.0, |_| 0).unwrap(), 100_000);

        // Fees that never leave a payout are an error, not a bound.
        assert!(maximum_funding(100_000, 1.0, |amount| amount).is_err());
        assert!(maximum_funding(100_000, 1.0, |_| u64::MAX).is_err());
        assert!(maximum_funding(u64::MAX, 1.0, |_| 0).is_err());
        assert!(maximum_funding(u64::MAX / 2, 1e-9, |_| 0).is_err());
        assert!(maximum_funding(100_000, 0.0, |_| 0).is_err());
    }

    #[test]
    fn minimum_payout_refuses_fees_that_take_the_whole_payout() {
        // BTC → L-USDT at 37_245.5 units per sat and the inverse direction:
        // the card's fees come off the converted payout either way.
        let fees = |amount: u64| ((0.5 / 100.0) * amount as f64).ceil() as u64 + 1_000;
        assert_eq!(
            minimum_payout(100_000, 37_245.5, fees).unwrap(),
            3_705_926_250
        );
        assert_eq!(
            minimum_payout(3_724_550_000, 1.0 / 37_245.5, fees).unwrap(),
            98_500
        );

        // A percentage of 100 or more would floor the payout at zero and
        // accept any claim amount; so would fees that saturate.
        let card = |percentage: f64| ReverseFees {
            percentage,
            miner_fees: PairMinerFees {
                lockup: 0,
                claim: 0,
            },
            partner_percentage: None,
        };
        for percentage in [100.0, 150.0, f64::INFINITY] {
            let fees = card(percentage);
            assert!(minimum_payout(100_000, 1.0, |a| fees.total(a)).is_err());
        }
        let saturating = ReverseFees {
            percentage: 1.0,
            miner_fees: PairMinerFees {
                lockup: u64::MAX,
                claim: u64::MAX,
            },
            partner_percentage: None,
        };
        assert_eq!(saturating.total(100_000), u64::MAX);
        assert!(minimum_payout(100_000, 1.0, |a| saturating.total(a)).is_err());
        assert!(minimum_payout(100_000, 1.0, |amount| amount).is_err());
    }

    #[test]
    fn submarine_asset_amount_is_bounded_in_the_asset_units() {
        use lightning_invoice::Currency as LnCurrency;
        let invoice = signed_invoice(
            LnCurrency::Regtest,
            Some(27_455_000),
            sha256::Hash::hash(&[4u8; 32]),
        );
        let pair: SubmarinePair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 0.001_363_584_3,
            "limits": { "maximal": 869_811_463, "minimal": 10_000_000, "maximalZeroConf": 0 },
            "fees": { "percentage": 0.65, "minerFees": 1_000 },
        }))
        .unwrap();
        submarine_response(21_004_201, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap();
        submarine_response(21_004_937, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap();
        let err = submarine_response(21_004_938, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("above"), "{err}");

        // L-USDT@LIQUID/BTC@LN: 0.45% + 500 sat. The maker asks for
        // 2_061_500_108 units for a gross 28_081 sat.
        let pair: SubmarinePair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 1.362_163_402_254_021_9e-5,
            "limits": { "maximal": 86_713_972_645_u64, "minimal": 1_000_000_000, "maximalZeroConf": 0 },
            "fees": { "percentage": 0.45, "minerFees": 500 },
        }))
        .unwrap();
        submarine_response(2_061_500_108, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap();
        let err = submarine_response(2_061_573_522, "")
            .validate_amounts(&invoice, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("above"), "{err}");
    }

    #[test]
    fn chain_asset_lockup_is_bounded_in_the_lockup_units() {
        // BTC@L1/L-USDT@LIQUID: the server fee is in L-USDT units.
        let pair: ChainPair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 73_090.236_45,
            "limits": { "maximal": 34_353_757, "minimal": 50_000, "maximalZeroConf": 0 },
            "fees": {
                "percentage": 0.5,
                "minerFees": { "server": 91_362_796, "user": { "lockup": 200, "claim": 100 } },
            },
        }))
        .unwrap();
        let server_fixed = chain_create_request(None, Some(2_000_000_000));
        // The maker asks for 28_758 sat.
        chain_create_response(28_758, 2_000_000_000)
            .validate_amounts(&server_fixed, Some(&pair))
            .unwrap();
        let err = chain_create_response(28_760, 2_000_000_000)
            .validate_amounts(&server_fixed, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("above"), "{err}");
    }

    /// The claim floor charges the card's fee on the converted payout. A
    /// percentage of the lock amount, subtracted in claim units, rejects a
    /// payout the card allows. Rate 1 is covered by the pair-card test above.
    #[test]
    fn chain_cross_asset_claim_uses_the_payout_fee() {
        let pair: ChainPair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 74_491.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
            "fees": {
                "percentage": 0.5,
                "minerFees": { "server": 93_055_417, "user": { "lockup": 0, "claim": 0 } },
            },
        }))
        .unwrap();
        // floor(50_000 × 74_491) − total(that payout)
        // = 3_724_550_000 − (18_622_750 + 93_055_417) = 3_612_871_833.
        // Charging total(50_000) instead leaves the floor at 3_631_494_333.
        let request = chain_create_request(Some(50_000), None);
        let claim = 3_612_871_833;
        chain_create_response(50_000, claim)
            .validate_amounts(&request, Some(&pair))
            .unwrap();
        chain_create_response(50_000, claim + 1)
            .validate_amounts(&request, Some(&pair))
            .unwrap();
        let err = chain_create_response(50_000, claim - 1)
            .validate_amounts(&request, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("below"), "{err}");
        assert!(err.to_string().contains(&claim.to_string()), "{err}");
    }

    /// LN → L-USDT uses the same payout floor: the percentage is of the
    /// converted on-chain amount, and the miner fees are already in it.
    #[test]
    fn reverse_cross_asset_payout_uses_the_payout_fee() {
        use lightning_invoice::Currency as LnCurrency;
        let hash = sha256::Hash::hash(&[9u8; 32]);
        let invoice = Some(signed_invoice(LnCurrency::Regtest, Some(100_000_000), hash));
        let pair: ReversePair = serde_json::from_value(serde_json::json!({
            "hash": "h",
            "rate": 100_000.0,
            "limits": { "maximal": 25_000_000_000u64, "minimal": 1 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 1_000, "claim": 200 } },
        }))
        .unwrap();
        // floor(100_000 × 100_000) − ceil(0.5% × 10_000_000_000) − 1_200
        // = 9_949_998_800.
        let request = reverse_create_request(Some(100_000));
        let payout = 9_949_998_800;
        reverse_create_response(invoice.clone(), payout)
            .validate_amounts(&request, Some(&pair))
            .unwrap();
        let err = reverse_create_response(invoice, payout - 1)
            .validate_amounts(&request, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("below"), "{err}");
    }

    /// The maker emits `transaction.refunded` and `transaction.refunded.confirmed`
    /// when it reclaims its own lockup. `.mempool` is not emitted and still parses.
    /// A status string the enums do not know stays a string on the swap response.
    #[test]
    fn maker_reclaim_states_parse_and_unknown_status_strings_still_do() {
        for wire in [
            "transaction.refunded",
            "transaction.refunded.confirmed",
            "transaction.refunded.mempool",
        ] {
            assert_eq!(ChainSwapStates::from_str(wire).unwrap().to_string(), wire);
            assert_eq!(RevSwapStates::from_str(wire).unwrap().to_string(), wire);
            let quoted = format!("\"{wire}\"");
            assert_eq!(
                serde_json::from_str::<ChainSwapStates>(&quoted)
                    .unwrap()
                    .to_string(),
                wire
            );
            assert_eq!(
                serde_json::from_str::<RevSwapStates>(&quoted)
                    .unwrap()
                    .to_string(),
                wire
            );
        }
        assert!(ChainSwapStates::from_str("transaction.refunded.elsewhere").is_err());
        assert!(RevSwapStates::from_str("transaction.refunded.elsewhere").is_err());
        let known: GetSwapResponse =
            serde_json::from_str(r#"{"status":"transaction.refunded.confirmed"}"#).unwrap();
        assert_eq!(known.status, "transaction.refunded.confirmed");
        let unknown: GetSwapResponse =
            serde_json::from_str(r#"{"status":"transaction.refunded.elsewhere"}"#).unwrap();
        assert_eq!(unknown.status, "transaction.refunded.elsewhere");
    }

    /// Every create response must keep the maker's per-swap taker credential.
    ///
    /// The three response structs did not model `swapAuth`, so serde dropped
    /// it. It is issued exactly once, nothing re-issues it, and it is the only
    /// thing that can accept a chain re-quote — so dropping it left the swap
    /// with no path but its refund.
    #[test]
    fn create_responses_keep_the_swap_auth_credential() {
        let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

        let chain: CreateChainResponse =
            serde_json::from_value(chain_create_response_json(Some(auth))).unwrap();
        assert_eq!(chain.swap_auth.as_deref(), Some(auth));
        // Round-trips out under the wire name, so a caller that persists the
        // response as JSON keeps the credential.
        assert_eq!(serde_json::to_value(&chain).unwrap()["swapAuth"], auth);

        let reverse: CreateReverseResponse = serde_json::from_value(serde_json::json!({
            "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
            "invoice": "lnbcrt1",
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "lockupAddress": "bcrt1qlockup",
            "refundPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "timeoutBlockHeight": 200,
            "onchainAmount": 100_000,
            "swapAuth": auth,
        }))
        .unwrap();
        assert_eq!(reverse.swap_auth.as_deref(), Some(auth));

        let submarine: CreateSubmarineResponse = serde_json::from_value(serde_json::json!({
            "acceptZeroConf": false,
            "address": "bcrt1qlockup",
            "bip21": "bitcoin:bcrt1qlockup?amount=0.001",
            "claimPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "expectedAmount": 100_000,
            "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "timeoutBlockHeight": 200,
            "swapAuth": auth,
        }))
        .unwrap();
        assert_eq!(submarine.swap_auth.as_deref(), Some(auth));

        // A maker that issues none — upstream Boltz declares no auth on the
        // accept route — must still parse, and must not gain a null key on the
        // way back out.
        let boltz: CreateReverseResponse = serde_json::from_value(serde_json::json!({
            "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
            "invoice": "lnbcrt1",
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "lockupAddress": "bcrt1qlockup",
            "refundPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "timeoutBlockHeight": 200,
            "onchainAmount": 100_000,
        }))
        .unwrap();
        assert!(boltz.swap_auth.is_none());
        assert!(serde_json::to_value(&boltz)
            .unwrap()
            .get("swapAuth")
            .is_none());
    }

    /// The credential must reach the maker in the header it reads, and only
    /// when the caller has one.
    ///
    /// A request that silently went out without it would come back
    /// `401 invalid_swap_auth`, which is indistinguishable from a wrong
    /// credential.
    #[test]
    fn swap_auth_travels_in_the_header_the_maker_reads() {
        let client = BoltzApiClientV2::new(BOLTZ_REGTEST.to_string(), None).unwrap();
        let url = format!("{BOLTZ_REGTEST}/swap/chain/some-id/quote");
        let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

        // Pinned to the literal the maker matches on, not to the constant the
        // code writes with: reading the name back out of `SWAP_AUTH_HEADER`
        // would pass under any rename, and a renamed header is exactly the
        // `401` this whole change exists to avoid.
        assert_eq!(SWAP_AUTH_HEADER, "X-Swap-Auth");

        let with_auth =
            BoltzApiClientV2::maybe_add_swap_auth(client.http_client.post(&url), Some(auth))
                .unwrap()
                .build()
                .unwrap();
        assert_eq!(
            with_auth.headers().get("X-Swap-Auth").unwrap(),
            auth,
            "the credential must go out in X-Swap-Auth",
        );

        // No credential means no header at all, not an empty one: an empty
        // value is a *wrong* credential to the maker, not an absent one.
        let without = BoltzApiClientV2::maybe_add_swap_auth(client.http_client.post(&url), None)
            .unwrap()
            .build()
            .unwrap();
        assert!(without.headers().get("X-Swap-Auth").is_none());

        // A value that cannot be a header fails here, naming the credential,
        // rather than as a bare send failure that reads like the maker refused
        // the swap.
        let err = BoltzApiClientV2::maybe_add_swap_auth(
            client.http_client.post(&url),
            Some("bad\nvalue"),
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains(SWAP_AUTH_HEADER)),
            "expected a named credential error, got {err:?}",
        );

        // An empty credential is a well-formed header the maker can only
        // answer `401`, which reads as "wrong credential" — so it fails here
        // instead, saying it is empty.
        let err = BoltzApiClientV2::maybe_add_swap_auth(client.http_client.post(&url), Some(""))
            .unwrap_err();
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains("empty")),
            "expected an empty-credential error, got {err:?}",
        );
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn cooperative_refund_routes_forward_swap_auth_and_preserve_boltz_compatibility() {
        let point = "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2";
        let nonce = musig::PublicNonce::from_str(&format!("{point}{point}")).unwrap();
        let auth = "a1".repeat(32);
        let id = "01KZZYB138E7C3HZX7Q1YBGAQG".to_string();
        for chain in [false, true] {
            for credential in [Some(auth.as_str()), None] {
                let body = serde_json::to_string(
                    &json!({"pubNonce": nonce.to_string(), "partialSignature": "00".repeat(32)}),
                )
                .unwrap();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).into_bytes();
                let (url, maker) = capture_one_request_answering(response);
                let client = BoltzApiClientV2::new(url, None).unwrap();
                if chain {
                    client
                        .get_chain_partial_sig_with_swap_auth(
                            &id,
                            2,
                            &nonce,
                            &"deadbeef".into(),
                            credential,
                        )
                        .await
                        .unwrap();
                } else {
                    client
                        .get_submarine_partial_sig_with_swap_auth(
                            &id,
                            2,
                            &nonce,
                            &"deadbeef".into(),
                            credential,
                        )
                        .await
                        .unwrap();
                }
                let request = maker.join().unwrap();
                let lower = request.to_lowercase();
                let kind = if chain { "chain" } else { "submarine" };
                assert!(lower.starts_with(&format!(
                    "post /v2/swap/{kind}/{}/refund ",
                    id.to_lowercase()
                )));
                assert_eq!(lower.contains("x-swap-auth:"), credential.is_some());
                if credential.is_some() {
                    assert!(lower.contains(&format!("x-swap-auth: {auth}")));
                }
                let body: Value =
                    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                assert_eq!(body["index"], 2);
                assert_eq!(body["transaction"], "deadbeef");
                assert!(body.get("swapAuth").is_none());
            }
        }
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn rgb_lock_hand_over_routes_carry_swap_auth() {
        use crate::swaps::rgb::RgbLockConsignment;
        let auth = "b2".repeat(32);
        let id = "01KZZYB138E7C3HZX7Q1YBGAQG";
        let lock = RgbLockConsignment {
            consignment: "Y29uc2lnbm1lbnQ=".into(),
            txid: "11".repeat(32),
            vout: 1,
        };

        // Submarine: the maker answers 202 with no body.
        let (url, maker) = capture_one_request_answering(
            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_vec(),
        );
        BoltzApiClientV2::new(url, None)
            .unwrap()
            .post_submarine_rgb_lock(id, &lock, &auth)
            .await
            .unwrap();
        let request = maker.join().unwrap();
        let lower = request.to_lowercase();
        assert!(lower.starts_with(&format!(
            "post /v2/swap/submarine/{}/rgb-lock ",
            id.to_lowercase()
        )));
        assert!(lower.contains(&format!("x-swap-auth: {auth}")));
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body, serde_json::to_value(&lock).unwrap());

        // A closed lock is the maker's 409, kept as a status error.
        let reply = r#"{"error":"rgb_lock_closed"}"#;
        let (url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            )
            .into_bytes(),
        );
        let err = BoltzApiClientV2::new(url, None)
            .unwrap()
            .post_submarine_rgb_lock(id, &lock, &auth)
            .await
            .unwrap_err();
        maker.join().unwrap();
        assert!(
            matches!(&err, Error::HTTPStatusNotSuccess(status, body)
                if status.as_u16() == 409 && body["error"] == "rgb_lock_closed"),
            "expected the maker's 409, got {err:?}",
        );

        // Reverse: an authenticated GET returning the consignment.
        let reply = serde_json::to_string(&lock).unwrap();
        let (url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            )
            .into_bytes(),
        );
        let fetched = BoltzApiClientV2::new(url, None)
            .unwrap()
            .get_reverse_rgb_lock(id, &auth)
            .await
            .unwrap();
        assert_eq!(fetched, lock);
        let lower = maker.join().unwrap().to_lowercase();
        assert!(lower.starts_with(&format!(
            "get /v2/swap/reverse/{}/rgb-lock ",
            id.to_lowercase()
        )));
        assert!(lower.contains(&format!("x-swap-auth: {auth}")));

        // Neither route goes out without the credential.
        let client = BoltzApiClientV2::new(BOLTZ_REGTEST.to_string(), None).unwrap();
        assert!(client.post_submarine_rgb_lock(id, &lock, "").await.is_err());
        assert!(client.get_reverse_rgb_lock(id, "").await.is_err());
    }

    #[test]
    fn recovery_signs_the_protocol_message_and_rejects_arbitrary_challenges() {
        use bitcoin::hashes::{Hash, HashEngine};
        let secp = secp256k1::Secp256k1::new();
        let keys = secp256k1::Keypair::from_secret_key(
            &secp,
            &secp256k1::SecretKey::from_slice(&[21; 32]).unwrap(),
        );
        let id = "01KZZYB138E7C3HZX7Q1YBGAQG";
        let mut bytes = [42u8; 72];
        bytes[..8].copy_from_slice(&1_800_000_300i64.to_be_bytes());
        let mut challenge = SwapAuthRecoveryChallenge {
            challenge: hex::encode(bytes),
            expires_at: 1_800_000_300,
        };
        let signature =
            sign_auth_recovery_challenge("https://Maker.Example:443/v2/", id, &challenge, &keys)
                .unwrap();
        let mut engine = sha256::Hash::engine();
        engine.input(b"kaleidoswap/swap-auth-recovery/v2\0https://maker.example/v2\0");
        engine.input(id.as_bytes());
        engine.input(&bytes);
        let message =
            secp256k1::Message::from_digest(sha256::Hash::from_engine(engine).to_byte_array());
        secp.verify_schnorr(
            &secp256k1::schnorr::Signature::from_str(&signature).unwrap(),
            &message,
            &keys.x_only_public_key().0,
        )
        .unwrap();
        assert_eq!(
            hex::encode(message.as_ref()),
            "0b7ccebd9a20f830c738dd75a7e877c989d15e187463c8cd93c7c0563002849f"
        );
        let other = sign_auth_recovery_challenge("https://other.example/v2", id, &challenge, &keys)
            .unwrap();
        assert_ne!(other, signature);
        assert!(recovery_identity("http://maker.example/v2").is_none());
        assert!(recovery_identity("https://user@maker.example/v2").is_none());
        challenge.expires_at += 1;
        assert!(sign_auth_recovery_challenge(
            "https://Maker.Example:443/v2/",
            id,
            &challenge,
            &keys
        )
        .is_err());
        challenge.challenge = "00".repeat(32);
        assert!(sign_auth_recovery_challenge(
            "https://Maker.Example:443/v2/",
            id,
            &challenge,
            &keys
        )
        .is_err());
        assert!(validate_recovery_swap_id("../admin").is_err());
        assert!(validate_recovery_swap_id(&id.to_lowercase()).is_err());
    }

    /// A single-request stand-in for the maker: binds an ephemeral port, hands
    /// back the base URL to point a client at, and yields the raw request it
    /// received.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    fn capture_one_request() -> (String, std::thread::JoinHandle<String>) {
        capture_one_request_answering(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec(),
        )
    }

    /// [`capture_one_request`] with a response of the test's choosing.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    fn capture_one_request_answering(
        response: Vec<u8>,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v2", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let read = stream.read(&mut buf).unwrap();
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..read]);
                let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                // Drain the body as well before answering. Closing the socket
                // under bytes the client is still writing reaches `reqwest` as
                // a connection reset rather than as the 200 below.
                let body_len: usize = String::from_utf8_lossy(&raw[..head_end])
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                if raw.len() >= head_end + 4 + body_len {
                    break;
                }
            }
            stream.write_all(&response).unwrap();
            stream.flush().unwrap();
            String::from_utf8_lossy(&raw).into_owned()
        });
        (base_url, handle)
    }

    /// Answers one request per response, each on its own connection, and
    /// returns what was sent.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    fn answer_in_turn(
        responses: Vec<(&'static str, &'static str, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v2", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            responses
                .into_iter()
                .map(|(status, headers, body)| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        let read = stream.read(&mut buf).unwrap();
                        raw.extend_from_slice(&buf[..read]);
                        let text = String::from_utf8_lossy(&raw).to_lowercase();
                        let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                            assert!(read > 0, "the request ended early");
                            continue;
                        };
                        let length: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                            .unwrap_or(0);
                        if read == 0 || sent.len() >= length {
                            break;
                        }
                    }
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\
                         Content-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    String::from_utf8_lossy(&raw).into_owned()
                })
                .collect()
        });
        (base_url, handle)
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    fn recovery_fixture() -> (&'static str, secp256k1::Keypair, String) {
        let mut bytes = [0x11u8; 72];
        let expires_at = 1_800_000_300i64;
        bytes[..8].copy_from_slice(&expires_at.to_be_bytes());
        let challenge = json!({ "challenge": hex::encode(bytes), "expiresAt": expires_at });
        let keys =
            secp256k1::Keypair::from_seckey_slice(&secp256k1::Secp256k1::new(), &[7; 32]).unwrap();
        ("01ARZ3NDEKTSV4RRFFQ69G5FAV", keys, challenge.to_string())
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn a_rate_limited_recovery_sends_the_same_proof_again() {
        let (id, keys, challenge) = recovery_fixture();
        let limited = || {
            (
                "429 Too Many Requests",
                "Retry-After: 1\r\n",
                "{}".to_string(),
            )
        };
        let (base_url, maker) = answer_in_turn(vec![
            limited(),
            ("200 OK", "", challenge),
            limited(),
            ("200 OK", "", json!({ "swapAuth": "c0ffee" }).to_string()),
        ]);
        let client = BoltzApiClientV2::new(base_url, None).unwrap();
        assert_eq!(client.recover_swap_auth(id, &keys).await.unwrap(), "c0ffee");

        let sent = maker.join().unwrap();
        let body = |i: usize| sent[i].split_once("\r\n\r\n").unwrap().1.to_string();
        assert!(sent[0].contains("/auth/challenge") && sent[1].contains("/auth/challenge"));
        assert!(sent[2].contains("/auth/recover") && sent[3].contains("/auth/recover"));
        assert_eq!(body(2), body(3));
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn a_recovery_does_not_wait_past_its_budget_or_retry_a_refusal() {
        let (id, keys, challenge) = recovery_fixture();
        for (status, headers, code) in [
            ("429 Too Many Requests", "Retry-After: 61\r\n", 429),
            ("401 Unauthorized", "", 401),
        ] {
            let (base_url, maker) = answer_in_turn(vec![
                ("200 OK", "", challenge.clone()),
                (status, headers, "{}".to_string()),
            ]);
            let client = BoltzApiClientV2::new(base_url, None).unwrap();
            let error = client.recover_swap_auth(id, &keys).await.unwrap_err();
            assert!(
                matches!(&error, Error::HTTPStatusNotSuccess(s, _) if s.as_u16() == code),
                "{error:?}"
            );
            assert_eq!(maker.join().unwrap().len(), 2);
        }
    }

    #[test]
    fn a_429_without_a_readable_wait_is_ten_seconds() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let wait = |value: Option<&'static str>| {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(RETRY_AFTER, HeaderValue::from_static(value));
            }
            recovery_retry_after(&headers).as_secs()
        };
        assert_eq!(wait(None), 10);
        assert_eq!(wait(Some("Wed, 21 Oct 2026 07:28:00 GMT")), 10);
        assert_eq!(wait(Some("4")), 4);
        assert_eq!(wait(Some("0")), 1);
    }

    /// The credential must survive the trip from `accept_quote` to the wire.
    ///
    /// `swap_auth_travels_in_the_header_the_maker_reads` pins the header helper
    /// in isolation, which leaves the threading between them untested: route
    /// `accept_quote` back through `post_json`, or drop the argument in a
    /// refactor, and the credential silently stops being sent while both other
    /// tests stay green. Every accept then comes back `401 invalid_swap_auth`
    /// and the swap runs out to its refund path.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn accept_quote_sends_the_credential_to_the_maker() {
        let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";
        let header = SWAP_AUTH_HEADER.to_lowercase();

        let (base_url, maker) = capture_one_request();
        BoltzApiClientV2::new(base_url, None)
            .unwrap()
            .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, Some(auth))
            .await
            .unwrap();
        let request = maker.join().unwrap().to_lowercase();

        assert!(
            request.starts_with("post /v2/swap/chain/01kzzyb138e7c3hzx7q1ybgaqg/quote "),
            "wrong route, got:\n{request}",
        );
        assert!(
            request.contains(&format!("{header}: {auth}")),
            "accept_quote must put the credential on the wire, got:\n{request}",
        );

        // ...and must send no header at all for a maker that issues none, which
        // is a different thing to the maker than an empty one.
        let (base_url, maker) = capture_one_request();
        BoltzApiClientV2::new(base_url, None)
            .unwrap()
            .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, None)
            .await
            .unwrap();
        let request = maker.join().unwrap().to_lowercase();

        assert!(
            !request.contains(&header),
            "no credential means no header, got:\n{request}",
        );
    }

    /// A redirect that carried the credential elsewhere must be reported.
    ///
    /// `reqwest` drops only `Authorization`, `Cookie` and `Proxy-Authorization`
    /// when a redirect crosses origins, so a custom header follows a `302` to
    /// whatever host the `Location` names — this test pins that behaviour as
    /// much as it pins the reaction to it. Clients from
    /// [`BoltzApiClientV2::default_http_client`] follow no redirects and so
    /// never get here; a caller-supplied client, or the browser, can. Nothing
    /// can call the credential back at that point, so the requirement is that
    /// the caller be told rather than handed a parsed response from a host they
    /// never addressed.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn a_redirect_that_carried_the_credential_is_reported() {
        let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

        let (elsewhere_url, elsewhere) = capture_one_request();
        let elsewhere_host = elsewhere_url
            .strip_prefix("http://")
            .and_then(|url| url.strip_suffix("/v2"))
            .unwrap()
            .to_string();
        let (base_url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere_host}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
            )
            .into_bytes(),
        );

        // A caller-supplied client on reqwest's default policy, which follows.
        let follows_redirects = reqwest::Client::builder().build().unwrap();
        let err = BoltzApiClientV2::with_client(base_url, follows_redirects, None)
            .unwrap()
            .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, Some(auth))
            .await
            .unwrap_err();

        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains(SWAP_AUTH_HEADER)),
            "expected the disclosure to be named, got {err:?}",
        );

        maker.join().unwrap();
        let forwarded = elsewhere.join().unwrap().to_lowercase();
        assert!(
            forwarded.contains(&format!("{}: {auth}", SWAP_AUTH_HEADER.to_lowercase())),
            "reqwest forwards the credential across the hop \u{2014} that is what the \
             error is reporting, and what default_http_client exists to prevent. \
             Got:\n{forwarded}",
        );
    }

    /// The browser request for a maker call refuses redirects *at the
    /// browser*, which is the only thing standing between [`SWAP_AUTH_HEADER`]
    /// and whatever host a `302` names: `fetch` strips `Authorization` across
    /// an origin hop, never a custom header. Everything reqwest assembled —
    /// method, URL, the credential, the JSON content type and the body — must
    /// still be on the request, or the policy would have been bought with a
    /// broken client.
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn browser_requests_refuse_redirects_and_keep_the_credential() {
        let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";
        let client = BoltzApiClientV2::new(
            "https://maker.example/v2".to_string(),
            Some(Duration::from_secs(5)),
        )
        .unwrap();
        let url = format!("{}/swap/reverse/quote", client.base_url);
        let req_builder = client
            .http_client
            .post(&url)
            .json(&serde_json::json!({ "quote": true }));
        let req_builder = client.maybe_add_timeout(req_builder);
        let req_builder = BoltzApiClientV2::maybe_add_swap_auth(req_builder, Some(auth)).unwrap();
        let request = req_builder.build().unwrap();

        let (js_request, _abort) = browser_fetch_request(&request).unwrap();

        assert_eq!(js_request.redirect(), web_sys::RequestRedirect::Error);
        assert_eq!(js_request.method(), "POST");
        assert_eq!(js_request.url(), url);
        let headers = js_request.headers();
        assert_eq!(
            headers.get(SWAP_AUTH_HEADER).unwrap().as_deref(),
            Some(auth)
        );
        assert_eq!(
            headers.get("content-type").unwrap().as_deref(),
            Some("application/json")
        );
        assert!(!js_request.signal().aborted());
    }

    /// A keyed client sends its key on the rate-card read, not only on the
    /// create: the keyed card carries the partner fee in `percentage` and its
    /// own `pairHash`, so amounts priced from an anonymous card would not
    /// match the keyed create. It also keeps what the maker answered in
    /// `X-Kaleido-Attribution`, and reads the partner fee line off the card.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn a_keyed_client_sends_its_key_on_pair_reads_and_keeps_the_answer() {
        let card = br#"{"BTC":{"BTC":{"hash":"keyed","rate":1,"limits":{"minimal":1000,"maximal":100000,"maximalZeroConf":0},"fees":{"percentage":0.6,"partnerPercentage":0.1,"minerFees":150}}}}"#;
        let mut answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             X-Kaleido-Attribution: api_key\r\nContent-Length: {}\r\n\r\n",
            card.len()
        )
        .into_bytes();
        answer.extend_from_slice(card);
        let (base_url, maker) = capture_one_request_answering(answer);
        let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t";
        let client =
            crate::kaleido::KaleidoMakerClient::new(crate::kaleido::KaleidoMakerClientOptions {
                maker_url: base_url,
                api_key: key.parse().unwrap(),
                timeout: None,
            })
            .unwrap();
        assert_eq!(client.last_attribution(), None);

        let pairs = client.get_submarine_pairs().await.unwrap();
        let request = maker.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /v2/swap/submarine "), "{request}");
        assert!(
            request.contains(&format!(
                "authorization: bearer {}",
                key.to_ascii_lowercase()
            )),
            "{request}",
        );
        assert_eq!(client.last_attribution(), Some(MakerAttribution::ApiKey));

        let fees = &pairs.get("BTC", "BTC").unwrap().fees;
        assert_eq!(fees.partner_percentage, Some(0.1));
        // 0.6 % of 50 000 is the whole service fee; 0.1 % of it is the partner's.
        assert_eq!(fees.boltz(50_000), 300);
        assert_eq!(fees.partner(50_000), 50);
    }

    /// A key the maker does not recognise is not an error: the maker answers
    /// with the public price and `X-Kaleido-Attribution: none`, the create
    /// succeeds, and the client keeps the answer for the app to read.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn an_unrecognised_key_is_reported_as_data_not_an_error() {
        let (base_url, maker) = capture_one_request_answering(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
              X-Kaleido-Attribution: none\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec(),
        );
        let client = BoltzApiClientV2::new(base_url, None).unwrap().with_api_key(
            "kld_live_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                .parse::<crate::kaleido::ApiKey>()
                .unwrap(),
        );
        client
            .post_response("swap/reverse", serde_json::json!({}), None)
            .await
            .unwrap();
        maker.join().unwrap();
        assert_eq!(
            client.last_attribution(),
            Some(MakerAttribution::Unattributed)
        );
        // A clone is the same client, and sees the same answer.
        assert_eq!(
            client.clone().last_attribution(),
            Some(MakerAttribution::Unattributed)
        );
    }

    /// The maker's partner-key refusals reach the caller as data it can act
    /// on: the status and the maker's error code, and in the high-level layer
    /// `MakerRejected` rather than an unreachable maker. `pair_hash_mismatch`
    /// is a keyed create carrying an anonymous card's hash,
    /// `extra_fees_unsupported` a per-request fee the maker does not take,
    /// `partner_auth_invalid` a malformed `Authorization`.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn partner_key_refusals_surface_as_typed_maker_rejections() {
        use crate::kaleidoswap::{SwapError, SwapErrorCode};

        for (status, code) in [
            ("400 Bad Request", "pair_hash_mismatch"),
            ("400 Bad Request", "extra_fees_unsupported"),
            ("401 Unauthorized", "partner_auth_invalid"),
        ] {
            let body = format!(r#"{{"error":"{code}","details":"refused"}}"#);
            let (base_url, maker) = capture_one_request_answering(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes(),
            );
            let client = BoltzApiClientV2::new(base_url, None).unwrap().with_api_key(
                "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                    .parse::<crate::kaleido::ApiKey>()
                    .unwrap(),
            );
            let error = client
                .post_json::<Value>("swap/reverse", serde_json::json!({}))
                .await
                .unwrap_err();
            maker.join().unwrap();
            match &error {
                Error::HTTPStatusNotSuccess(got, value) => {
                    assert_eq!(got.as_str(), &status[..3], "{code}");
                    assert_eq!(value["error"], code, "{code}");
                }
                other => panic!("{code}: expected HTTPStatusNotSuccess, got {other:?}"),
            }
            let swap_error = SwapError::from_core(error, None);
            assert_eq!(swap_error.code, SwapErrorCode::MakerRejected, "{code}");
            assert!(swap_error.message.contains(code), "{}", swap_error.message);
            // A refused create sets no attribution: there was no answer to keep.
            assert_eq!(client.last_attribution(), None, "{code}");
        }
    }

    /// The partner line is the floor the maker charges, never more than the
    /// service fee it is part of, and nothing without a partner percentage.
    #[test]
    fn the_partner_fee_part_floors_and_stays_inside_the_total() {
        assert_eq!(partner_fee_part(300, 50_000, Some(0.1)), 50);
        // floor(12 345 × 0.1 %) = 12.
        assert_eq!(partner_fee_part(75, 12_345, Some(0.1)), 12);
        assert_eq!(partner_fee_part(10, 50_000, Some(0.1)), 10);
        for absent in [None, Some(0.0), Some(-1.0), Some(f64::NAN)] {
            assert_eq!(partner_fee_part(300, 50_000, absent), 0, "{absent:?}");
        }
        // An anonymous card has no `partnerPercentage`, and serializes back
        // without one.
        let fees: SubmarineFees =
            serde_json::from_str(r#"{"percentage":0.5,"minerFees":150}"#).unwrap();
        assert_eq!(fees.partner_percentage, None);
        assert_eq!(fees.hop_partner_percentage, None);
        assert_eq!(fees.partner(50_000), 0);
        assert_eq!(
            serde_json::to_value(&fees).unwrap(),
            serde_json::json!({"percentage": 0.5, "minerFees": 150})
        );
        // The rate of a swap that pays another swap survives the round trip,
        // zero included.
        let card = serde_json::json!({
            "percentage": 0.6,
            "minerFees": 150,
            "partnerPercentage": 0.1,
            "hopPartnerPercentage": 0.0,
        });
        let fees: SubmarineFees = serde_json::from_value(card.clone()).unwrap();
        assert_eq!(fees.hop_partner_percentage, Some(0.0));
        assert_eq!(serde_json::to_value(&fees).unwrap(), card);
    }

    #[test]
    fn a_maker_attribution_reads_every_value() {
        for (wire, parsed) in [
            ("none", MakerAttribution::Unattributed),
            ("api_key", MakerAttribution::ApiKey),
            ("future", MakerAttribution::Other("future".into())),
        ] {
            assert_eq!(MakerAttribution::parse(wire), parsed);
            assert_eq!(parsed.as_str(), wire);
        }
    }

    /// A client built for a partner organization must put the key in
    /// `Authorization: Bearer …`, and one built without must send no such header
    /// at all.
    ///
    /// The header name is pinned to the literal the maker reads rather than to
    /// the constant the code writes with — reading it back out of
    /// [`API_KEY_HEADER`] would pass under any rename, and a renamed header is a
    /// swap the maker records as anonymous while the partner waits for it to
    /// appear in their statistics.
    #[test]
    fn the_organization_key_travels_in_the_authorization_header() {
        assert_eq!(API_KEY_HEADER, "Authorization");

        let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t-Ab_Cd0123456789xyz";
        let base_url = "https://maker.signet.kaleidoswap.com/v2";
        let url = format!("{base_url}/swap/submarine");

        let authenticated = BoltzApiClientV2::new(base_url.to_string(), None)
            .unwrap()
            .with_api_key(key.parse::<crate::kaleido::ApiKey>().unwrap());
        let request = authenticated
            .maybe_add_api_key(authenticated.http_client.post(&url), &url)
            .unwrap()
            .build()
            .unwrap();
        let sent = request.headers().get("Authorization").unwrap();
        assert_eq!(sent.to_str().unwrap(), format!("Bearer {key}"));
        assert!(
            sent.is_sensitive(),
            "the key must be marked sensitive, or HTTP/2 indexes it into the HPACK \
             dynamic table",
        );

        // The generic client authenticates nothing — that is the whole contract
        // with a Boltz maker, which has no notion of an organization key.
        let generic = BoltzApiClientV2::new(base_url.to_string(), None).unwrap();
        let request = generic
            .maybe_add_api_key(generic.http_client.post(&url), &url)
            .unwrap()
            .build()
            .unwrap();
        assert!(request.headers().get("Authorization").is_none());
    }

    /// The key must never be attached to a request addressed anywhere but the
    /// maker it was configured for.
    ///
    /// It is a permanent organization credential. Esplora, the Platform API, a
    /// merchant webhook and a second maker would each learn a secret they have
    /// no use for, and any of them could then attribute their own swaps to that
    /// organization. Nothing in this client builds such a URL today; the check
    /// is what keeps that true when something does.
    #[test]
    fn the_organization_key_is_bound_to_the_configured_origin() {
        let base_url = "https://maker.signet.kaleidoswap.com/v2";
        let client = BoltzApiClientV2::new(base_url.to_string(), None)
            .unwrap()
            .with_api_key(
                "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                    .parse::<crate::kaleido::ApiKey>()
                    .unwrap(),
            );

        for elsewhere in [
            "https://blockstream.info/api/tx",
            "https://api.kaleidoswap.com/v1/whatever",
            "https://maker.signet.kaleidoswap.evil/v2/swap/submarine",
            // Same host, different port: a different server.
            "https://maker.signet.kaleidoswap.com:8443/v2/swap/submarine",
            // Same host, plain HTTP: the key would go out in clear.
            "http://maker.signet.kaleidoswap.com/v2/swap/submarine",
        ] {
            let err = client
                .maybe_add_api_key(client.http_client.post(elsewhere), elsewhere)
                .unwrap_err();
            assert!(
                matches!(&err, Error::Protocol(msg) if msg.contains("refusing to send")),
                "the key must not go to {elsewhere}, got {err:?}",
            );
            // ...and the message must not be the thing that leaks it.
            assert!(!format!("{err:?}").contains("s3cr3t"), "{err:?}");
        }

        // Any path under the configured origin is the maker.
        let same = format!("{base_url}/swap/chain/some-id/quote");
        assert!(client
            .maybe_add_api_key(client.http_client.post(&same), &same)
            .is_ok());
    }

    /// The key must reach the wire on every route, not only on create.
    ///
    /// Attribution is decided when the maker sees the request, and the SDK sends
    /// the key by carrying it on the client rather than by threading it through
    /// each call — so the test that matters is that a route nobody thought about
    /// still carries it.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn an_authenticated_client_sends_the_key_on_every_route() {
        let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t-Ab_Cd0123456789xyz";
        let expected = format!("authorization: bearer {}", key.to_lowercase());

        // A GET route: no request body, nothing swap-specific, still attributed.
        let (base_url, maker) = capture_one_request();
        let client = BoltzApiClientV2::new(base_url, None)
            .unwrap()
            .with_api_key(key.parse::<crate::kaleido::ApiKey>().unwrap());
        let _ = client.get_height().await;
        let request = maker.join().unwrap().to_lowercase();
        assert!(
            request.starts_with("get /v2/chain/heights "),
            "wrong route, got:\n{request}",
        );
        assert!(
            request.contains(&expected),
            "a GET must carry the organization key, got:\n{request}",
        );

        // A POST route, alongside the per-swap credential: the two are separate
        // headers answering separate questions, and both must go out.
        let (base_url, maker) = capture_one_request();
        let client = BoltzApiClientV2::new(base_url, None)
            .unwrap()
            .with_api_key(key.parse::<crate::kaleido::ApiKey>().unwrap());
        let swap_auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";
        client
            .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, Some(swap_auth))
            .await
            .unwrap();
        let request = maker.join().unwrap().to_lowercase();
        assert!(
            request.contains(&expected),
            "a POST must carry the organization key, got:\n{request}",
        );
        assert!(
            request.contains(&format!("{}: {swap_auth}", SWAP_AUTH_HEADER.to_lowercase())),
            "the per-swap credential must still go out beside it, got:\n{request}",
        );

        // And an unauthenticated client sends neither.
        let (base_url, maker) = capture_one_request();
        let _ = BoltzApiClientV2::new(base_url, None)
            .unwrap()
            .get_height()
            .await;
        let request = maker.join().unwrap().to_lowercase();
        assert!(
            !request.contains("authorization:"),
            "the generic client must authenticate nothing, got:\n{request}",
        );
    }

    /// A response that came back from a host the client never addressed must
    /// fail, even though the key itself did not travel there.
    ///
    /// `reqwest` and `fetch` both drop `Authorization` across an origin hop, so
    /// the key is not disclosed — but the swap this would otherwise parse came
    /// from whoever answered, not from the maker, and the error has to say which
    /// of those two things happened so the caller knows whether to revoke
    /// anything.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn a_redirect_away_from_the_maker_fails_an_authenticated_request() {
        let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t-Ab_Cd0123456789xyz";

        let (elsewhere_url, elsewhere) = capture_one_request();
        let elsewhere_host = elsewhere_url
            .strip_prefix("http://")
            .and_then(|url| url.strip_suffix("/v2"))
            .unwrap()
            .to_string();
        let (base_url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere_host}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
            )
            .into_bytes(),
        );

        // A caller-supplied client on reqwest's default policy, which follows.
        let follows_redirects = reqwest::Client::builder().build().unwrap();
        let err = BoltzApiClientV2::with_client(base_url, follows_redirects, None)
            .unwrap()
            .with_api_key(key.parse::<crate::kaleido::ApiKey>().unwrap())
            .get_height()
            .await
            .unwrap_err();

        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains(API_KEY_HEADER)),
            "expected the hop to be reported, got {err:?}",
        );
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains("did not travel")),
            "the error must say the key stayed put, or the caller revokes a key \
             that was never exposed: {err:?}",
        );
        // The port is part of naming where it went: both ends are 127.0.0.1
        // here, and "redirected to 127.0.0.1" would read like a bug in the SDK.
        let redirected_to = elsewhere_url.strip_suffix("/v2").unwrap();
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains(redirected_to)),
            "the error must name the origin including its port, got {err:?}",
        );

        maker.join().unwrap();
        let forwarded = elsewhere.join().unwrap().to_lowercase();
        assert!(
            !forwarded.contains("authorization:"),
            "reqwest must drop the key across the hop \u{2014} that is what the error \
             reports. Got:\n{forwarded}",
        );
    }

    /// A client built through `with_client_builder` must not follow a redirect,
    /// whatever the caller configured.
    ///
    /// This is the guarantee that makes the after-the-fact check unnecessary on
    /// native rather than load-bearing, and it cannot be recovered later: a
    /// `reqwest::Client` does not report its redirect policy, and a
    /// `reqwest::Response` carries only the URL the chain ended at — so a chain
    /// that detoured through another host and came back looks exactly like no
    /// redirect at all, while `X-Swap-Auth` rode along to the detour. Taking the
    /// builder instead of the built client is what closes that.
    ///
    /// `Location` points at a port nothing listens on, so following it could
    /// only fail as a connection error. Coming back as the `302` itself is the
    /// proof it was declined.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn a_client_from_a_caller_supplied_builder_declines_redirects() {
        use crate::kaleido::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions};

        let dead_port = {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap().port()
        };
        let (base_url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{dead_port}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
            )
            .into_bytes(),
        );

        // `reqwest::Client::builder()` defaults to following up to 10 redirects.
        // The point is that the caller does not get to keep that here.
        let client = KaleidoMakerClient::with_client_builder(
            KaleidoMakerClientOptions {
                maker_url: base_url,
                api_key: "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                    .parse::<ApiKey>()
                    .unwrap(),
                timeout: None,
            },
            reqwest::Client::builder(),
        )
        .expect("a loopback http maker is the regtest harness");

        let err = client.get_height().await.unwrap_err();
        assert!(
            matches!(&err, Error::HTTPStatusNotSuccess(status, _) if status.as_u16() == 302),
            "the 302 must surface as its own status, not be chased: {err:?}",
        );
        assert!(
            !matches!(&err, Error::Protocol(msg) if msg.contains("was redirected to")),
            "the hop must be declined outright, not reported after the fact: {err:?}",
        );

        maker.join().unwrap();
    }

    /// The same guarantee, on the constructor almost every caller uses.
    ///
    /// `KaleidoMakerClient::new` gets its policy indirectly, from
    /// `default_http_client`, which trunk never tested either. Without this,
    /// a regression there would silently remove the guarantee for the primary
    /// path while the caller-supplied-builder test above kept passing.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn the_default_maker_client_declines_redirects() {
        use crate::kaleido::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions};

        let dead_port = {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap().port()
        };
        let (base_url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{dead_port}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
            )
            .into_bytes(),
        );

        let client = KaleidoMakerClient::new(KaleidoMakerClientOptions {
            maker_url: base_url,
            api_key: "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                .parse::<ApiKey>()
                .unwrap(),
            timeout: None,
        })
        .expect("a loopback http maker is the regtest harness");

        let err = client.get_height().await.unwrap_err();
        assert!(
            matches!(&err, Error::HTTPStatusNotSuccess(status, _) if status.as_u16() == 302),
            "the 302 must surface as its own status, not be chased: {err:?}",
        );

        maker.join().unwrap();
    }

    /// A redirect that changes only the scheme must say **revoke the key**.
    ///
    /// This is the one hop where the SDK's notion of an origin and `reqwest`'s
    /// disagree, and the disagreement runs the dangerous way. `same_origin` is
    /// scheme-sensitive; `redirect::remove_sensitive_headers` compares host and
    /// effective port and never looks at the scheme, so `https://h` →
    /// `http://h:443` keeps `Authorization` and re-sends a permanent
    /// organization credential in cleartext. Choosing the advice from the
    /// SDK's own rule would tell the partner there was nothing to revoke at
    /// exactly the moment their key hit the wire in the clear.
    ///
    /// Pinned against a constructed pair of URLs rather than a live socket:
    /// standing up an HTTPS listener with a trusted certificate for this is a
    /// lot of machinery to pin one boolean, and the boolean is the whole bug.
    #[test]
    fn a_scheme_only_redirect_says_revoke_the_key() {
        let secure: reqwest::Url = "https://maker.signet.kaleidoswap.com/v2".parse().unwrap();

        // Explicit :443 is how reqwest sees it: same host, same effective port,
        // so it keeps the header. The SDK still calls it a different origin.
        let downgraded: reqwest::Url = "http://maker.signet.kaleidoswap.com:443/v2/x"
            .parse()
            .unwrap();
        assert!(
            !same_origin(&secure, &downgraded),
            "a scheme change is a different origin to the SDK",
        );
        assert!(
            !redirect_strips_api_key(&secure, &downgraded),
            "reqwest compares host and port only — if this ever changes, the \
             advice below can be relaxed",
        );
        let advice = api_key_redirect_advice(&secure, &downgraded);
        assert!(advice.contains("revoke it"), "{advice}");
        assert!(
            !advice.contains("did not travel"),
            "the key did travel, in the clear: {advice}",
        );

        // A host change is the ordinary case, and there the *direct* hop really
        // does drop the header — so the partner must not be sent to revoke a
        // live key.
        let elsewhere: reqwest::Url = "https://elsewhere.example.com/v2/x".parse().unwrap();
        assert!(redirect_strips_api_key(&secure, &elsewhere));
        let advice = api_key_redirect_advice(&secure, &elsewhere);
        assert!(advice.contains("did not travel"), "{advice}");
        assert!(!advice.contains("revoke it"), "{advice}");
        // ...but "direct" is all this function can see. `reqwest` applies its
        // rule to each hop against the one before it, while a `Response` carries
        // only the URL the chain ended at, so `https://maker` →
        // `http://maker:443` → `https://elsewhere` lands here having leaked the
        // key in the clear on the first hop. The reassurance has to name the
        // chain it cannot rule out, or that partner is told there is nothing to
        // revoke at exactly the wrong moment.
        assert!(
            advice.contains("chain of redirects"),
            "the advice must not promise more than the final URL can support: \
             {advice}",
        );

        // ...as is a port change on the same host.
        let other_port: reqwest::Url = "https://maker.signet.kaleidoswap.com:8443/v2/x"
            .parse()
            .unwrap();
        assert!(redirect_strips_api_key(&secure, &other_port));
        assert!(api_key_redirect_advice(&secure, &other_port).contains("did not travel"));
    }

    /// An unauthenticated client must keep following redirects and parsing what
    /// comes back.
    ///
    /// The redirect check is new on the GET path, and it guards a credential
    /// nobody without a key has. A caller pointed at a maker that answers `302`
    /// — a vanity host, a trailing-slash normalisation — worked before this
    /// change and has to keep working.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[tokio::test]
    async fn a_keyless_client_still_follows_a_redirect_off_its_base_url() {
        let body = r#"{"BTC":800000,"L-BTC":1}"#;
        let (elsewhere_url, elsewhere) = capture_one_request_answering(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\
                 \r\n\r\n{body}",
                body.len(),
            )
            .into_bytes(),
        );
        let elsewhere_host = elsewhere_url
            .strip_prefix("http://")
            .and_then(|url| url.strip_suffix("/v2"))
            .unwrap()
            .to_string();
        let (base_url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere_host}/v2/chain/heights\r\n\
                 Content-Length: 0\r\n\r\n"
            )
            .into_bytes(),
        );

        let follows_redirects = reqwest::Client::builder().build().unwrap();
        let heights = BoltzApiClientV2::with_client(base_url, follows_redirects, None)
            .unwrap()
            .get_height()
            .await
            .expect("a keyless client carries nothing a redirect could disclose");
        assert_eq!(heights.btc, 800_000);

        maker.join().unwrap();
        elsewhere.join().unwrap();
    }

    /// `{:?}` on a create response must not print the credential.
    ///
    /// It is the taker's full capability over the swap, and logging a whole
    /// response is the ordinary way to trace one — so the derive would put the
    /// credential wherever those logs go.
    #[test]
    fn debug_redacts_the_swap_auth_credential() {
        let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

        let chain: CreateChainResponse =
            serde_json::from_value(chain_create_response_json(Some(auth))).unwrap();
        let rendered = format!("{chain:?}");

        assert!(
            !rendered.contains(auth),
            "the credential must not reach a log line, got:\n{rendered}",
        );
        assert!(
            rendered.contains("swap_auth: Some(<redacted>)"),
            "{rendered}"
        );
        // Everything else still prints, so the redaction did not cost the
        // response its usefulness in a log.
        assert!(
            rendered.contains("01KZZYB138E7C3HZX7Q1YBGAQG"),
            "{rendered}"
        );
        assert!(rendered.contains("claim_details"), "{rendered}");

        let none: CreateChainResponse =
            serde_json::from_value(chain_create_response_json(None)).unwrap();
        assert!(
            format!("{none:?}").contains("swap_auth: None"),
            "whether the maker issued one is still worth seeing",
        );
    }

    /// `{:?}` on a create or restore DTO must not print a Liquid blinding key.
    ///
    /// It is the private key that unblinds the swap's confidential outputs,
    /// so a log line carrying it hands the reader every amount and asset
    /// behind them. `LiquidSwapScript` already withholds it from `Debug`; the
    /// DTOs it is parsed from printed it verbatim.
    #[test]
    fn debug_redacts_liquid_blinding_keys() {
        let key = "07e3b7a6c5d4f3a2b1908f7e6d5c4b3a2918f7e6d5c4b3a2918f7e6d5c4b3a29";
        let tree = serde_json::json!({
            "claimLeaf": {"output": "00", "version": 196},
            "refundLeaf": {"output": "01", "version": 196},
        });
        let server_key = "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2";

        let submarine: CreateSubmarineResponse = serde_json::from_value(serde_json::json!({
            "acceptZeroConf": false,
            "address": "el1qqlockup",
            "bip21": "liquidnetwork:el1qqlockup?amount=0.001",
            "claimPublicKey": server_key,
            "expectedAmount": 100_000,
            "id": "submarine-id",
            "swapTree": tree,
            "timeoutBlockHeight": 200,
            "blindingKey": key,
        }))
        .unwrap();
        let reverse: CreateReverseResponse = serde_json::from_value(serde_json::json!({
            "id": "reverse-id",
            "invoice": null,
            "swapTree": tree,
            "lockupAddress": "el1qqlockup",
            "refundPublicKey": server_key,
            "timeoutBlockHeight": 200,
            "onchainAmount": 100_000,
            "blindingKey": key,
        }))
        .unwrap();
        let mut chain_json = chain_create_response_json(None);
        chain_json["claimDetails"]["blindingKey"] = serde_json::json!(key);
        chain_json["lockupDetails"]["blindingKey"] = serde_json::json!(key);
        let chain: CreateChainResponse = serde_json::from_value(chain_json).unwrap();
        let details = serde_json::json!({
            "type": "utxo",
            "tree": tree,
            "amount": 100_000,
            "keyIndex": 7,
            "lockupAddress": "el1qqlockup",
            "serverPublicKey": server_key,
            "timeoutBlockHeight": 144,
            "blindingKey": key,
            "preimageHash": "ab".repeat(32),
        });
        let restore: SwapRestoreResponse = serde_json::from_value(serde_json::json!({
            "id": "restore-id",
            "type": "chain",
            "status": "swap.created",
            "createdAt": 1,
            "from": "BTC",
            "to": "L-BTC",
            "invoice": null,
            "claimDetails": details,
            "refundDetails": details,
        }))
        .unwrap();

        for (name, rendered, keep) in [
            ("submarine", format!("{submarine:?}"), "submarine-id"),
            ("reverse", format!("{reverse:?}"), "reverse-id"),
            ("chain", format!("{chain:?}"), "01KZZYB138E7C3HZX7Q1YBGAQG"),
            ("restore", format!("{restore:?}"), "restore-id"),
        ] {
            assert!(
                !rendered.contains(key),
                "{name}: the blinding key must not reach a log line, got:\n{rendered}",
            );
            assert!(
                rendered.contains("blinding_key: Some(<redacted>)"),
                "{name}: {rendered}"
            );
            // Everything else still prints, so the redaction did not cost the
            // DTO its usefulness in a log.
            assert!(rendered.contains(keep), "{name}: {rendered}");
        }
        // Both chain legs and both restore sides go through the redaction.
        assert_eq!(
            format!("{chain:?}")
                .matches("blinding_key: Some(<redacted>)")
                .count(),
            2
        );
        assert_eq!(
            format!("{restore:?}")
                .matches("blinding_key: Some(<redacted>)")
                .count(),
            2
        );

        // A swap without a blinding key (Bitcoin) still says so.
        let plain: CreateChainResponse =
            serde_json::from_value(chain_create_response_json(None)).unwrap();
        assert!(format!("{plain:?}").contains("blinding_key: None"));
    }

    /// A 2xx response the SDK cannot deserialize must not put the body in the
    /// error. Every create response carries `swapAuth`, the per-swap taker
    /// credential, so the body is secret material and this error is routinely
    /// logged. The guard does not rest on the struct: the maker sends the field
    /// whether or not the SDK models it, and the value redacted below is the
    /// one serde chose to echo, not the one the schema happened to name.
    #[test]
    fn an_unparseable_success_body_is_described_and_not_quoted() {
        // Field order is the maker's, so keep the body a literal: serde reports
        // the first field it cannot take, which here is `timeoutBlockHeight`.
        const UNMODELLED: &str = "sa_live_9f2c0b7d41e84a6f";
        const OFFENDING: &str = "sa_live_0f7ac2b19e6482d5";
        let body = format!(
            r#"{{"id":"01KZZYB138E7C3HZX7Q1YBGAQG",
                 "swapAuth":"{UNMODELLED}",
                 "timeoutBlockHeight":"{OFFENDING}"}}"#
        );

        let err = BoltzApiClientV2::json_from_body::<CreateReverseResponse>(
            reqwest::StatusCode::CREATED,
            body,
        )
        .expect_err("a u32 field given a string cannot deserialize");

        assert_eq!(err.name(), "HTTPResponseBodyInvalid");
        let message = err.message();

        // serde echoes only the value it choked on, so the credential in the
        // sibling field never reaches the message; the one it did choke on is
        // exactly what would have gone out verbatim.
        assert!(!message.contains(UNMODELLED), "leaked the body: {message}");
        assert!(
            !message.contains(OFFENDING),
            "leaked the offending value: {message}"
        );
        assert!(message.contains("<redacted>"), "{message}");

        // What is left is the diagnosis: the mismatch, and the field names the
        // maker sent — including the one the SDK does not model.
        assert!(message.contains("invalid type"), "{message}");
        assert!(message.contains("u32"), "{message}");
        assert!(
            message.contains("body keys: id, swapAuth, timeoutBlockHeight"),
            "{message}"
        );
    }

    /// The status decides which failure this is. A maker rejection keeps its
    /// body, because `invalid_swap_auth` or `pair_hash_mismatch` is the whole
    /// diagnosis and callers read it; a 2xx the SDK cannot parse is schema skew
    /// and reports as such, naming the field serde missed.
    #[test]
    fn a_maker_rejection_and_a_schema_mismatch_are_different_errors() {
        let rejected = BoltzApiClientV2::json_from_body::<CreateReverseResponse>(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":"invalid_swap_auth"}"#.to_owned(),
        )
        .expect_err("401 is not a success status");

        assert_eq!(rejected.name(), "HTTPStatusNotSuccess");
        assert!(
            rejected.message().contains("invalid_swap_auth"),
            "{}",
            rejected.message()
        );

        let skewed = BoltzApiClientV2::json_from_body::<CreateReverseResponse>(
            reqwest::StatusCode::CREATED,
            r#"{"id":"01KZZYB138E7C3HZX7Q1YBGAQG"}"#.to_owned(),
        )
        .expect_err("a create response missing every other field cannot deserialize");

        assert_eq!(skewed.name(), "HTTPResponseBodyInvalid");
        assert!(
            skewed.message().contains("missing field"),
            "{}",
            skewed.message()
        );
    }

    /// serde renders an unknown enum variant in *backticks* — the same way it
    /// renders a field or type name out of the schema — so a body value in an
    /// enum-typed field is not covered by redacting double-quoted runs alone.
    #[test]
    fn a_body_value_serde_reports_in_backticks_is_redacted_too() {
        const CREDENTIAL: &str = "sa_live_9f2c0b7d41e84a6f";
        let body = format!(
            r#"{{"id":"01KZZYB138E7C3HZX7Q1YBGAQG","type":"{CREDENTIAL}",
                 "status":"swap.created","createdAt":1,"from":"BTC","to":"BTC"}}"#
        );

        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum Kind {
            Reverse,
            Submarine,
            Chain,
        }
        #[derive(Debug, Deserialize)]
        struct Entry {
            #[serde(rename = "type")]
            _kind: Kind,
        }

        let err = BoltzApiClientV2::json_from_body::<Entry>(reqwest::StatusCode::OK, body)
            .expect_err("no variant of Kind matches");

        assert_eq!(err.name(), "HTTPResponseBodyInvalid");
        let message = err.message();

        assert!(
            !message.contains(CREDENTIAL),
            "leaked in backticks: {message}"
        );
        assert!(
            message.contains("unknown variant `<redacted>`"),
            "{message}"
        );
        // The variant names in the same message come from the schema, not the
        // body, and are the half of it worth reading.
        assert!(
            message.contains("expected one of `reverse`, `submarine`, `chain`"),
            "{message}"
        );
    }

    #[test]
    fn a_restore_lists_an_entry_of_an_unknown_type() {
        let entry = |kind: &str| {
            serde_json::json!({"id": "a", "type": kind, "status": "swap.created",
                "createdAt": 1, "from": "BTC", "to": "BTC"})
        };
        let restored: Vec<SwapRestoreResponse> =
            serde_json::from_value(serde_json::json!([entry("later"), entry("submarine")]))
                .unwrap();
        assert!(matches!(restored[0].swap_type, SwapRestoreType::Unknown));
        assert!(matches!(restored[1].swap_type, SwapRestoreType::Submarine));
    }

    #[test]
    fn maker_requests_have_a_deadline_by_default() {
        let url = || "http://127.0.0.1:1/v2".to_string();
        let default = BoltzApiClientV2::new(url(), None).unwrap();
        assert_eq!(default.timeout, DEFAULT_MAKER_TIMEOUT);
        let chosen = Duration::from_secs(5);
        let set = BoltzApiClientV2::new(url(), Some(chosen)).unwrap();
        assert_eq!(set.timeout, chosen);
    }

    /// The two kinds of delimited run, side by side. `{:?}` escapes a quote
    /// inside the string it echoes, so the redactor has to skip the escape
    /// rather than read it as the run's end; and a backticked run survives only
    /// when the body does not claim it as a value.
    #[test]
    fn redaction_spares_schema_names_and_covers_escaped_quotes() {
        let body = serde_json::json!({"type": "reverse", "nested": ["from-the-body"]});
        let mut scalars = HashSet::new();
        BoltzApiClientV2::collect_scalars(&body, &mut scalars);

        // A name the schema owns is kept; the same run is redacted once the body
        // claims that string — here `reverse`, which is both.
        assert_eq!(
            BoltzApiClientV2::redact_body_values(
                "missing field `swapTree` at line 1 column 35",
                &scalars
            ),
            "missing field `swapTree` at line 1 column 35",
        );
        assert_eq!(
            BoltzApiClientV2::redact_body_values(
                "unknown variant `reverse`, expected one of `submarine`, `chain`",
                &scalars
            ),
            "unknown variant `<redacted>`, expected one of `submarine`, `chain`",
        );
        // Nesting is no escape from the scalar sweep.
        assert_eq!(
            BoltzApiClientV2::redact_body_values("unknown variant `from-the-body`", &scalars),
            "unknown variant `<redacted>`",
        );
        // A quoted run goes regardless, escapes and all.
        assert_eq!(
            BoltzApiClientV2::redact_body_values(
                r#"invalid type: string "before\"after", expected u32 at line 1 column 9"#,
                &scalars
            ),
            r#"invalid type: string "<redacted>", expected u32 at line 1 column 9"#,
        );
    }

    #[test]
    fn maker_urls_share_one_transport_policy() {
        for (base_url, normalized) in [
            ("https://maker.example/v2/", "https://maker.example/v2"),
            ("http://localhost:9001/v2", "http://localhost:9001/v2"),
            ("http://127.0.0.1:9001/v2", "http://127.0.0.1:9001/v2"),
            ("http://[::1]:9001/v2", "http://[::1]:9001/v2"),
        ] {
            let client = BoltzApiClientV2::new(base_url.to_string(), None).unwrap();
            assert_eq!(client.base_url(), normalized);
        }

        for refused in [
            "http://maker.example/v2",
            "http://localhost.example/v2",
            "ftp://maker.example/v2",
            "https://user:password@maker.example/v2",
            "https://@maker.example/v2",
            "https://maker.example/v2?query",
            "https://maker.example/v2#fragment",
        ] {
            assert!(
                BoltzApiClientV2::new(refused.to_string(), None).is_err(),
                "{refused} must be refused"
            );
        }

        assert!(BoltzApiClientV2::with_client(
            "http://maker.example/v2".to_string(),
            reqwest::Client::new(),
            None,
        )
        .is_err());
    }

    #[test]
    fn default_maker_endpoints_match_their_network() {
        assert_eq!(
            BoltzApiClientV2::default(Network::Signet).unwrap().base_url,
            KALEIDOSWAP_SIGNET_URL_V2,
        );
        assert_eq!(
            BoltzApiClientV2::default(Network::Regtest)
                .unwrap()
                .base_url,
            BOLTZ_REGTEST,
        );
        // No mainnet maker is live, and we run no testnet3 maker at all —
        // signet is our testing network. Neither may fall back to Boltz.
        assert!(BoltzApiClientV2::default(Network::Mainnet).is_err());
        assert!(BoltzApiClientV2::default(Network::Testnet).is_err());
        // The Boltz endpoints stay reachable, but only when named explicitly.
        assert_eq!(
            BoltzApiClientV2::new(BOLTZ_TESTNET_URL_V2.to_string(), None)
                .unwrap()
                .base_url,
            BOLTZ_TESTNET_URL_V2,
        );
    }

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
